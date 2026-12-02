//! Lightweight Discontinuous Transmission (DTX) silence detector.
//!
//! When PC audio stays silent for `hangover_ms`, the sender emits a single `PAUSE`
//! packet and halts UDP transmission, allowing the Android receiver to pause its
//! audio hardware stream and sleep with ~0% CPU / Wi-Fi overhead.

/// State transition returned after feeding an audio chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DtxAction {
    /// Audio is active (or within hangover tail): transmit audio packet.
    SendAudio,
    /// Just transitioned from active -> silent: emit one `PAUSE` packet now.
    EmitPause,
    /// Already sleeping in silence: transmit nothing.
    Silent,
}

#[derive(Debug, Clone)]
pub struct SilenceDetector {
    /// Peak absolute `i16` amplitude below which a frame is considered silent.
    peak_threshold: i16,
    /// Consecutive silent frames required before entering sleep.
    hangover_frames: u64,
    /// Accumulated silent frames.
    silent_frames: u64,
    /// Whether currently sleeping.
    is_sleeping: bool,
}

impl SilenceDetector {
    /// Create a new detector.
    ///
    /// - `sample_rate`: e.g. `48_000`
    /// - `hangover_ms`: e.g. `2000` (2 seconds of continuous silence before sleeping)
    /// - `peak_threshold`: default ~`24` (~ -62 dBFS for 16-bit audio)
    pub const fn new(sample_rate: u32, hangover_ms: u32, peak_threshold: i16) -> Self {
        let hangover_frames = (sample_rate as u64 * hangover_ms as u64) / 1000;
        Self {
            peak_threshold,
            hangover_frames,
            silent_frames: 0,
            is_sleeping: true, // Start silent until real audio arrives
        }
    }

    #[inline]
    pub fn is_sleeping(&self) -> bool {
        self.is_sleeping
    }

    pub fn reset_active(&mut self) {
        self.silent_frames = 0;
        self.is_sleeping = false;
    }

    /// Analyze interleaved `i16` samples and return the transmission decision.
    pub fn process(&mut self, samples: &[i16], channels: usize) -> DtxAction {
        let frames = if channels > 0 {
            (samples.len() / channels) as u64
        } else {
            0
        };
        if frames == 0 {
            return if self.is_sleeping {
                DtxAction::Silent
            } else {
                DtxAction::SendAudio
            };
        }

        let mut peak: i32 = 0;
        for &s in samples {
            let v = (s as i32).abs();
            if v > peak {
                peak = v;
                if peak >= self.peak_threshold as i32 {
                    break;
                }
            }
        }

        if peak >= self.peak_threshold as i32 {
            self.silent_frames = 0;
            self.is_sleeping = false;
            DtxAction::SendAudio
        } else {
            if self.is_sleeping {
                return DtxAction::Silent;
            }
            self.silent_frames = self.silent_frames.saturating_add(frames);
            if self.silent_frames >= self.hangover_frames {
                self.is_sleeping = true;
                DtxAction::EmitPause
            } else {
                DtxAction::SendAudio
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_transitions_cleanly() {
        // 100ms hangover at 48kHz = 4800 frames
        let mut dtx = SilenceDetector::new(48_000, 100, 20);
        let silence = [0i16; 4800 * 2]; // 100ms stereo
        let loud = [1000i16; 960 * 2]; // 20ms stereo

        // Starts sleeping
        assert_eq!(dtx.process(&silence, 2), DtxAction::Silent);
        // Wakes immediately on audio
        assert_eq!(dtx.process(&loud, 2), DtxAction::SendAudio);
        // 50ms silence still in hangover
        assert_eq!(dtx.process(&silence[..2400 * 2], 2), DtxAction::SendAudio);
        // Next 50ms hits hangover -> emits single PAUSE
        assert_eq!(dtx.process(&silence[..2400 * 2], 2), DtxAction::EmitPause);
        // Further silence stays silent
        assert_eq!(dtx.process(&silence, 2), DtxAction::Silent);
    }
}
