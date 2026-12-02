//! Stateless-per-packet IMA-ADPCM codec (mono & stereo).
//!
//! Each packet carries its own initial predictor/step-index header (4 bytes per channel),
//! so a dropped UDP datagram never causes drift or loud artifacts in later packets.
//! Compression ratio is ~4:1 with purely integer arithmetic and zero heap allocations.

const INDEX_TABLE: [i8; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

const STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

#[derive(Debug, Clone, Copy, Default)]
struct ChannelState {
    predictor: i32,
    step_index: i32,
}

impl ChannelState {
    #[inline]
    fn encode_nibble(&mut self, sample: i16) -> u8 {
        let mut diff = sample as i32 - self.predictor;
        let mut nibble: u8 = 0;
        if diff < 0 {
            nibble = 8;
            diff = -diff;
        }
        let step = STEP_TABLE[self.step_index as usize];
        let mut delta = step >> 3;

        if diff >= step {
            nibble |= 4;
            diff -= step;
            delta += step;
        }
        if diff >= (step >> 1) {
            nibble |= 2;
            diff -= step >> 1;
            delta += step >> 1;
        }
        if diff >= (step >> 2) {
            nibble |= 1;
            delta += step >> 2;
        }

        if (nibble & 8) != 0 {
            self.predictor -= delta;
        } else {
            self.predictor += delta;
        }
        self.predictor = self.predictor.clamp(-32768, 32767);
        self.step_index = (self.step_index + INDEX_TABLE[nibble as usize] as i32).clamp(0, 88);
        nibble
    }

    #[inline]
    fn decode_nibble(&mut self, nibble: u8) -> i16 {
        let step = STEP_TABLE[self.step_index as usize];
        let mut delta = step >> 3;
        if (nibble & 4) != 0 {
            delta += step;
        }
        if (nibble & 2) != 0 {
            delta += step >> 1;
        }
        if (nibble & 1) != 0 {
            delta += step >> 2;
        }
        if (nibble & 8) != 0 {
            self.predictor -= delta;
        } else {
            self.predictor += delta;
        }
        self.predictor = self.predictor.clamp(-32768, 32767);
        self.step_index = (self.step_index + INDEX_TABLE[(nibble & 0x0F) as usize] as i32).clamp(0, 88);
        self.predictor as i16
    }
}

/// Encode interleaved `i16` samples into a self-contained IMA-ADPCM packet payload.
///
/// Format:
/// - For each channel (`0..channels`): 4-byte block header `[predictor_lo, predictor_hi, step_index, 0]`
///   where `predictor` is the first sample of that channel.
/// - Remaining samples packed as interleaved 4-bit nibbles (low nibble first, high nibble second).
///
/// Returns number of bytes written to `dst`.
pub fn encode_block(samples: &[i16], channels: usize, dst: &mut [u8]) -> usize {
    if channels == 0 || channels > 2 || samples.len() < channels {
        return 0;
    }
    let header_bytes = channels * 4;
    let remaining_samples = samples.len() - channels;
    let data_bytes = remaining_samples.div_ceil(2);
    if dst.len() < header_bytes + data_bytes {
        return 0;
    }

    let mut states = [ChannelState::default(); 2];
    for ch in 0..channels {
        let first = samples[ch];
        // Choose an initial step_index matching the first-sample slope so packet boundaries
        // never suffer slow step-size ramp-up (slew-rate limiting).
        let init_step_index = if samples.len() >= channels * 2 {
            let slope = (samples[channels + ch] as i32 - first as i32).abs();
            STEP_TABLE
                .iter()
                .position(|&s| s >= slope)
                .unwrap_or(88) as i32
        } else {
            0
        };
        states[ch].predictor = first as i32;
        states[ch].step_index = init_step_index;
        let p = first.to_le_bytes();
        dst[ch * 4] = p[0];
        dst[ch * 4 + 1] = p[1];
        dst[ch * 4 + 2] = init_step_index as u8;
        dst[ch * 4 + 3] = 0;
    }

    let mut out_idx = header_bytes;
    let mut pending_low: Option<u8> = None;

    for (i, &sample) in samples[channels..].iter().enumerate() {
        let ch = i % channels;
        let nibble = states[ch].encode_nibble(sample);
        if let Some(low) = pending_low.take() {
            dst[out_idx] = (nibble << 4) | (low & 0x0F);
            out_idx += 1;
        } else {
            pending_low = Some(nibble);
        }
    }
    if let Some(low) = pending_low {
        dst[out_idx] = low & 0x0F;
        out_idx += 1;
    }

    out_idx
}

/// Decode a self-contained IMA-ADPCM packet payload into interleaved `i16` samples.
///
/// Returns number of `i16` samples written to `dst`.
pub fn decode_block(src: &[u8], channels: usize, dst: &mut [i16]) -> usize {
    if channels == 0 || channels > 2 {
        return 0;
    }
    let header_bytes = channels * 4;
    if src.len() < header_bytes || dst.len() < channels {
        return 0;
    }

    let mut states = [ChannelState::default(); 2];
    for ch in 0..channels {
        let predictor = i16::from_le_bytes([src[ch * 4], src[ch * 4 + 1]]);
        let step_index = (src[ch * 4 + 2] as i32).clamp(0, 88);
        states[ch] = ChannelState {
            predictor: predictor as i32,
            step_index,
        };
        dst[ch] = predictor;
    }

    let mut sample_idx = channels;
    let mut ch = 0usize;
    for &byte in &src[header_bytes..] {
        if sample_idx >= dst.len() {
            break;
        }
        let low = byte & 0x0F;
        dst[sample_idx] = states[ch].decode_nibble(low);
        sample_idx += 1;
        ch = (ch + 1) % channels;

        if sample_idx >= dst.len() {
            break;
        }
        let high = (byte >> 4) & 0x0F;
        dst[sample_idx] = states[ch].decode_nibble(high);
        sample_idx += 1;
        ch = (ch + 1) % channels;
    }

    // Align down to complete frames across channels.
    sample_idx - (sample_idx % channels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adpcm_stereo_sine_roundtrip_quality() {
        let mut input = [0i16; 320]; // 160 stereo frames
        for frame in 0..160 {
            let phase = (frame as f32) * 2.0 * core::f32::consts::PI * 440.0 / 48_000.0;
            let l = (phase.sin() * 16000.0) as i16;
            let r = (phase.cos() * 12000.0) as i16;
            input[frame * 2] = l;
            input[frame * 2 + 1] = r;
        }

        let mut encoded = [0u8; 256];
        let enc_len = encode_block(&input, 2, &mut encoded);
        assert!(enc_len > 0 && enc_len <= 170); // ~4:1 vs 640 bytes raw PCM

        let mut decoded = [0i16; 320];
        let dec_samples = decode_block(&encoded[..enc_len], 2, &mut decoded);
        assert_eq!(dec_samples, 320);

        let max_err = input
            .iter()
            .zip(decoded.iter())
            .map(|(a, b)| (*a as i32 - *b as i32).abs())
            .max()
            .unwrap_or(0);
        // ADPCM quantization error on smooth 440Hz sine should stay very small
        assert!(max_err < 1200, "unexpectedly large ADPCM error: {max_err}");
    }
}
