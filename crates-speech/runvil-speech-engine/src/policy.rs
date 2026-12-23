//! Backend-neutral worker and audio policy.

use std::time::Duration;

use crate::TranscribeError;

const SILENCE_RMS: f64 = 0.001;
const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(120);

/// Checked capture, startup, and backend capability policy.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct EnginePolicy {
    window_samples: usize,
    interval: Duration,
    startup_timeout: Duration,
    gpu_available: bool,
}

impl Default for EnginePolicy {
    fn default() -> Self {
        Self {
            window_samples: 15 * Self::SAMPLE_RATE,
            interval: Duration::from_millis(500),
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
            gpu_available: false,
        }
    }
}

impl EnginePolicy {
    /// Records whether the loaded backend supports GPU computation.
    #[must_use]
    pub fn with_gpu_available(mut self, gpu_available: bool) -> Self {
        self.gpu_available = gpu_available;
        self
    }

    /// PCM sample rate the streaming wire format and decoders require.
    pub const SAMPLE_RATE: usize = 16_000;

    /// Minimum audio the interim loop bothers to transcribe.
    pub const MIN_WINDOW_SAMPLES: usize = Self::SAMPLE_RATE / 2;

    /// Samples a speech detector classifies at once: 32 ms at [`Self::SAMPLE_RATE`].
    pub const DETECTOR_CHUNK_SAMPLES: usize = 512;

    /// Validates capture policy and applies the bounded startup deadline.
    ///
    /// # Errors
    /// Returns [`TranscribeError::InvalidConfig`] for zero or overflowing
    /// capture policy values.
    pub fn new(
        window_seconds: u64,
        interval_ms: u64,
        gpu_available: bool,
    ) -> Result<Self, TranscribeError> {
        if window_seconds == 0 {
            return Err(TranscribeError::InvalidConfig(
                "stt.window_seconds must be at least 1".to_owned(),
            ));
        }
        if interval_ms == 0 {
            return Err(TranscribeError::InvalidConfig(
                "stt.interval_ms must be at least 1".to_owned(),
            ));
        }
        let seconds = usize::try_from(window_seconds).map_err(|_| {
            TranscribeError::InvalidConfig("stt.window_seconds is too large".to_owned())
        })?;
        let window_samples = seconds.checked_mul(Self::SAMPLE_RATE).ok_or_else(|| {
            TranscribeError::InvalidConfig("stt.window_seconds is too large".to_owned())
        })?;
        Ok(Self {
            window_samples,
            interval: Duration::from_millis(interval_ms),
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
            gpu_available,
        })
    }

    /// Overrides the construction deadline for deterministic callers and tests.
    #[must_use]
    pub fn with_startup_timeout(mut self, timeout: Duration) -> Self {
        self.startup_timeout = timeout;
        self
    }

    /// Samples in the sliding interim window.
    #[must_use]
    pub fn window_samples(self) -> usize {
        self.window_samples
    }

    /// Cadence of the interim loop.
    #[must_use]
    pub fn interval(self) -> Duration {
        self.interval
    }

    /// Maximum shared wait for all worker construction outcomes.
    #[must_use]
    pub fn startup_timeout(self) -> Duration {
        self.startup_timeout
    }

    /// Whether the backend reports hardware acceleration.
    #[must_use]
    pub fn gpu_available(self) -> bool {
        self.gpu_available
    }

    /// Returns true when the full buffer's RMS is below the silence threshold.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "audio buffers are far below 2^53 samples"
    )]
    pub fn is_silence(samples: &[f32]) -> bool {
        // Squared samples only add energy. Once even a silent remainder
        // cannot bring the RMS below the threshold, start decoding without
        // scanning the rest of a potentially multi-minute batch.
        let count = samples.len() as f64;
        let mut energy = 0.0;
        samples.chunks(1024).all(|chunk| {
            for &sample in chunk {
                let sample = f64::from(sample);
                energy += sample * sample;
            }
            (energy / count).sqrt() < SILENCE_RMS
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_uses_the_full_duration_regardless_of_where_sound_occurs() {
        assert!(EnginePolicy::is_silence(&[]));
        let mut samples = vec![0.0; 10_001];
        for index in [0, 1023, 1024, 10_000] {
            samples[index] = 0.09;
            assert!(EnginePolicy::is_silence(&samples));
            samples[index] = 0.11;
            assert!(!EnginePolicy::is_silence(&samples));
            samples[index] = 0.0;
        }
    }

    #[test]
    fn silence_gate_matches_full_rms_near_the_threshold() {
        for level in [0.000_999_99_f32, 0.001, 0.001_000_01] {
            let samples = vec![level; 4097];
            let energy: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
            assert_eq!(
                EnginePolicy::is_silence(&samples),
                (energy / 4097.0).sqrt() < SILENCE_RMS
            );
        }
    }

    #[test]
    fn silence_gate_separates_quiet_from_speech() {
        assert!(EnginePolicy::is_silence(&[0.0; 1600]));
        assert!(EnginePolicy::is_silence(&[0.0005; 1600]));
        assert!(!EnginePolicy::is_silence(&[0.05; 1600]));
    }
}
