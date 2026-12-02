//! Lightweight zero-allocation voice DSP for full-duplex phone microphone:
//! - 1st-order 80 Hz high-pass filter (removes handling rumble & wind pop)
//! - Reference-guided double-talk echo suppressor (attenuates speaker bleed when
//!   phone built-in speaker and microphone run simultaneously, while staying
//!   transparent when headphones are plugged in)

/// Simple 1st-order high-pass IIR filter (~80 Hz cutoff at 48 kHz) removing DC offset & rumble.
#[derive(Debug, Clone)]
pub struct HighPassFilter {
    alpha: f32,
    prev_in: f32,
    prev_out: f32,
}

impl HighPassFilter {
    pub fn new(sample_rate: u32, cutoff_hz: f32) -> Self {
        let rc = 1.0 / (2.0 * core::f32::consts::PI * cutoff_hz.max(20.0));
        let dt = 1.0 / (sample_rate.max(8000) as f32);
        let alpha = rc / (rc + dt);
        Self {
            alpha,
            prev_in: 0.0,
            prev_out: 0.0,
        }
    }

    #[inline]
    pub fn process_sample(&mut self, x: f32) -> f32 {
        let y = self.alpha * (self.prev_out + x - self.prev_in);
        self.prev_in = x;
        self.prev_out = y;
        y
    }
}

/// Reference-guided double-talk echo suppressor.
///
/// Tracks a smoothed envelope of the far-end (PC speaker) signal and smoothly
/// attenuates near-end mic bleed when far-end energy dominates, while letting
/// louder near-end human speech pass through cleanly.
#[derive(Debug, Clone)]
pub struct EchoSuppressor {
    far_env: f32,
    gain_smooth: f32,
}

impl EchoSuppressor {
    pub const fn new() -> Self {
        Self {
            far_env: 0.0,
            gain_smooth: 1.0,
        }
    }

    /// Process a mono `i16` mic buffer in-place given current PC speaker reference level (`0.0..=1.0`).
    pub fn process_block(&mut self, samples: &mut [i16], far_peak: f32) {
        if samples.is_empty() {
            return;
        }
        // Fast attack, slower decay (~150ms acoustic room reverberation tail)
        if far_peak > self.far_env {
            self.far_env = self.far_env * 0.35 + far_peak * 0.65;
        } else {
            self.far_env = self.far_env * 0.82 + far_peak * 0.18;
        }

        let mut near_peak: f32 = 0.0;
        for &s in samples.iter() {
            let v = (s as f32).abs() / 32768.0;
            if v > near_peak {
                near_peak = v;
            }
        }

        // If speaker is actively playing and near-end looks like acoustic bleed rather than speech,
        // smoothly duck down to -22 dB (~0.08); if near-end clearly exceeds bleed ratio, open up.
        let target_gain = if self.far_env < 0.015 {
            1.0
        } else {
            let bleed_threshold = self.far_env * 0.55;
            if near_peak < bleed_threshold {
                0.08
            } else if near_peak < bleed_threshold * 1.8 {
                let t = (near_peak - bleed_threshold) / (bleed_threshold * 0.8);
                0.08 + 0.92 * t.clamp(0.0, 1.0)
            } else {
                1.0
            }
        };

        let step = (target_gain - self.gain_smooth) / (samples.len() as f32);
        let mut g = self.gain_smooth;
        for s in samples.iter_mut() {
            g += step;
            *s = ((*s as f32) * g).clamp(-32767.0, 32767.0) as i16;
        }
        self.gain_smooth = target_gain;
    }
}

impl Default for EchoSuppressor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_pass_removes_dc_offset() {
        let mut hpf = HighPassFilter::new(48_000, 80.0);
        let mut last = 0.0;
        for _ in 0..4800 {
            last = hpf.process_sample(0.5);
        }
        assert!(last.abs() < 0.01, "DC offset not attenuated: {last}");
    }

    #[test]
    fn echo_suppressor_ducks_bleed_but_passes_speech() {
        let mut aec = EchoSuppressor::new();
        // Speaker loud (0.8), mic only picks up small bleed (~0.1 = 3200)
        let mut bleed = [3200i16; 480];
        for _ in 0..5 {
            bleed.fill(3200);
            aec.process_block(&mut bleed, 0.8);
        }
        assert!(bleed[479].abs() < 600, "bleed should be attenuated: {}", bleed[479]);

        // Now user speaks loudly (0.9 = 29000) -> should pass cleanly
        let mut speech = [29000i16; 480];
        aec.process_block(&mut speech, 0.8);
        assert!(speech[479] > 20000, "speech should pass through: {}", speech[479]);
    }
}
