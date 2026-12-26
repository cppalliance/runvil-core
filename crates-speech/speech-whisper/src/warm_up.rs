//! The discarded decode a new decoder runs before its first real one.

use speech_engine::EnginePolicy;

const WARM_UP_SAMPLES: usize = EnginePolicy::SAMPLE_RATE;
/// Peak amplitude of the warm-up noise. Its RMS, about 0.006, clears the
/// silence gate's 0.001, as every buffer a real decode hands whisper does.
const WARM_UP_PEAK: f32 = 0.01;
const WARM_UP_SCALE: f32 = WARM_UP_PEAK / 32_768.0;
const WARM_UP_SEED: u32 = 0x9E37_79B9;

/// One second of low-level xorshift noise, the same on every call.
pub(crate) fn warm_up_samples() -> Vec<f32> {
    let mut state = WARM_UP_SEED;
    (0..WARM_UP_SAMPLES)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let [high, low, ..] = state.to_be_bytes();
            f32::from(i16::from_be_bytes([high, low])) * WARM_UP_SCALE
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_warm_up_buffer_is_one_second_of_low_noise_that_clears_the_silence_gate() {
        let samples = warm_up_samples();
        assert_eq!(samples.len(), EnginePolicy::SAMPLE_RATE);
        assert!(samples.len() >= EnginePolicy::MIN_WINDOW_SAMPLES);
        assert!(
            !EnginePolicy::is_silence(&samples),
            "the backend's silence gate would skip a pass over the warm-up buffer"
        );
        assert!(samples.iter().all(|sample| sample.abs() <= WARM_UP_PEAK));
    }
}
