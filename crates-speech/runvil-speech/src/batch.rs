//! Complete recording normalization for the final pass.

use crate::Error;
use std::io::Cursor;

#[expect(
    clippy::cast_precision_loss,
    reason = "PCM normalization and sample amplitudes intentionally convert bounded audio counts to floating point"
)]
pub(crate) fn decode_wav(bytes: &[u8]) -> Result<Vec<f32>, Error> {
    const SAMPLE_RATE_U32: u32 = 16_000;
    const MAX_BYTES: usize = 25 * 1024 * 1024;
    if bytes.len() > MAX_BYTES {
        return Err(Error::InvalidAudio(hound::Error::FormatError(
            "WAV exceeds 25 MiB",
        )));
    }
    let mut reader = hound::WavReader::new(Cursor::new(bytes)).map_err(Error::InvalidAudio)?;
    let spec = reader.spec();
    if spec.channels != 1 || spec.sample_rate != SAMPLE_RATE_U32 {
        return Err(Error::UnsupportedAudio {
            sample_rate: spec.sample_rate,
            channels: spec.channels,
        });
    }
    let samples = match spec.sample_format {
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .collect::<Result<Vec<_>, _>>()
            .map_err(Error::InvalidAudio)?,
        hound::SampleFormat::Int => {
            let denominator = 2_f32.powi(i32::from(spec.bits_per_sample.saturating_sub(1)));
            reader
                .samples::<i32>()
                .map(|sample| {
                    sample
                        .map(|value| value as f32 / denominator)
                        .map_err(Error::InvalidAudio)
                })
                .collect::<Result<Vec<_>, _>>()?
        }
    };
    Ok(samples)
}
