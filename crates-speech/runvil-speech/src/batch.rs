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

#[cfg(test)]
mod tests {
    use super::decode_wav;
    use std::io::Cursor;

    fn raw_pcm8_wav(raw_samples: &[u8]) -> Vec<u8> {
        let data_len = u32::try_from(raw_samples.len()).expect("test WAV fits in u32");
        let riff_len = 36_u32 + data_len;
        let mut wav = Vec::with_capacity(44 + raw_samples.len());
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&riff_len.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&16_000_u32.to_le_bytes());
        wav.extend_from_slice(&16_000_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&8_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.extend_from_slice(raw_samples);
        wav
    }

    #[test]
    fn decodes_unsigned_8bit_pcm_wav_centered_at_zero() {
        // WAV 8-bit PCM stores unsigned samples (0x80 = silence, 0x00 = min, 0xFF = max);
        // hound converts these to signed -128..=127 before normalization.
        let raw_wav = raw_pcm8_wav(&[0x00, 0x80, 0xFF]);
        let decoded = decode_wav(&raw_wav).expect("valid 8-bit PCM WAV");
        assert_eq!(decoded, vec![-1.0_f32, 0.0_f32, 127.0_f32 / 128.0_f32]);

        let mut encoded = Cursor::new(Vec::new());
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 8,
            sample_format: hound::SampleFormat::Int,
        };
        {
            let mut writer = hound::WavWriter::new(&mut encoded, spec).expect("writer");
            writer.write_sample(-128_i8).expect("min sample");
            writer.write_sample(0_i8).expect("silence sample");
            writer.write_sample(127_i8).expect("max sample");
            writer.finalize().expect("finalize");
        }
        let decoded_hound = decode_wav(&encoded.into_inner()).expect("hound 8-bit WAV");
        assert_eq!(decoded_hound, decoded);
    }
}
