//! Versioned raw DEFLATE storage for endpoint and model role settings.

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

use crate::endpoints::StoredConfig;
use runvil_types::Error;

/// Windows Credential Manager's per-entry limit, including the version header.
pub(crate) const WINCRED_BLOB_CAP: usize = 2560;

const MAX_JSON_BYTES: usize = 256 * 1024;
const VERSION: [u8; 2] = [1, 0];

// Existing blobs refer to offsets in these exact bytes. A different dictionary
// needs a new version and a separate decode path.
const DICT_V1_0: &[u8] = br#"{"urls":{},"custom":[{"id":"","display_name":"","base_url":"https://","dialect":"openai"},{"dialect":"anthropic"},{"dialect":"gemini"}],"roles":{"default":"","strong":"","small":"","fast":"","creative":""}}"http://127.0.0.1:8888/v1""http://127.0.0.1:8189/v1""https://api.runpod.ai/v2/""/openai/v1""https://api.anthropic.com/v1""https://api.openai.com/v1""https://generativelanguage.googleapis.com/v1beta""https://openrouter.ai/api/v1""https://api.x.ai/v1""https://api.deepseek.com/v1""https://api.groq.com/openai/v1""https://api.mistral.ai/v1""https://dashscope-intl.aliyuncs.com/compatible-mode/v1""https://api.moonshot.ai/v1""anthropic/claude-opus-4-6""anthropic/claude-sonnet-4-6""anthropic/claude-haiku-4-5""openai/gpt-5""openai/o3""gemini/gemini-2.5-pro""gemini/gemini-2.5-flash""openrouter/anthropic/""openrouter/google/""openrouter/deepseek/""unsloth/""runpod/""groq/""deepseek/deepseek-""xai/grok-""qwen/qwen""moonshot/kimi-""#;

/// Encodes settings as a two-byte version followed by raw DEFLATE.
///
/// # Errors
/// Returns an error if serialization or compression fails or the JSON exceeds 256 KiB.
pub(crate) fn encode_config(config: &StoredConfig) -> Result<Vec<u8>, Error> {
    let json = serde_json::to_vec(config).map_err(|_| {
        Error::setup(
            "config_encode",
            "could not serialize endpoint and role settings",
        )
    })?;
    if json.len() > MAX_JSON_BYTES {
        return Err(edit_too_large());
    }
    compress_json(&json)
}

fn edit_too_large() -> Error {
    Error::setup(
        "edit_too_large",
        "settings edit exceeds 256 KiB of JSON; reduce the edit (existing settings were kept)",
    )
}

fn config_too_large() -> Error {
    Error::setup(
        "config_too_large",
        "stored endpoint and role settings exceed 256 KiB of JSON; clear and reapply fewer settings",
    )
}

fn compress_json(mut input: &[u8]) -> Result<Vec<u8>, Error> {
    let failed = || {
        Error::setup(
            "config_encode",
            "could not compress endpoint and role settings",
        )
    };
    let mut compressor = Compress::new(Compression::best(), false);
    compressor.set_dictionary(DICT_V1_0).map_err(|_| failed())?;
    let mut blob = VERSION.to_vec();
    loop {
        blob.reserve(1024);
        let before_in = compressor.total_in();
        let before_len = blob.len();
        let flush = if input.is_empty() {
            FlushCompress::Finish
        } else {
            FlushCompress::None
        };
        let status = compressor
            .compress_vec(input, &mut blob, flush)
            .map_err(|_| failed())?;
        if status == Status::StreamEnd {
            return Ok(blob);
        }
        let read = usize::try_from(compressor.total_in() - before_in).map_err(|_| failed())?;
        if read == 0 && blob.len() == before_len {
            return Err(failed());
        }
        input = &input[read..];
    }
}

/// Decodes one complete versioned settings blob.
///
/// # Errors
/// Returns an error for an unknown version, damaged data or JSON over 256 KiB.
pub(crate) fn decode_config(blob: &[u8]) -> Result<StoredConfig, Error> {
    let mut input = blob.strip_prefix(&VERSION).ok_or_else(|| {
        Error::setup(
            "config_version",
            "missing or unsupported settings version; expected 1.0",
        )
    })?;
    let damaged = || {
        Error::setup(
            "config_decode",
            "invalid compressed settings; clear and reapply endpoint and role settings",
        )
    };
    let mut decoder = Decompress::new(false);
    decoder.set_dictionary(DICT_V1_0).map_err(|_| damaged())?;
    let mut json = Vec::with_capacity(512);
    let mut chunk = [0_u8; 2048];
    loop {
        let before_in = decoder.total_in();
        let before_out = decoder.total_out();
        let flush = if input.is_empty() {
            FlushDecompress::Finish
        } else {
            FlushDecompress::None
        };
        let status = decoder
            .decompress(input, &mut chunk, flush)
            .map_err(|_| damaged())?;
        let read = usize::try_from(decoder.total_in() - before_in).map_err(|_| damaged())?;
        let written = usize::try_from(decoder.total_out() - before_out).map_err(|_| damaged())?;
        input = &input[read..];
        if json.len() + written > MAX_JSON_BYTES {
            return Err(config_too_large());
        }
        json.extend_from_slice(&chunk[..written]);
        if status == Status::StreamEnd {
            if !input.is_empty() {
                return Err(damaged());
            }
            break;
        }
        if read == 0 && written == 0 {
            return Err(damaged());
        }
    }

    // A serde error can quote values from the stored settings.
    serde_json::from_slice(&json).map_err(|_| {
        Error::setup(
            "config_json",
            "invalid settings JSON; clear and reapply endpoint and role settings",
        )
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use runvil_providers::Dialect;

    use super::{MAX_JSON_BYTES, WINCRED_BLOB_CAP, compress_json, decode_config, encode_config};
    use crate::endpoints::{CustomEndpoint, StoredConfig};

    #[test]
    fn preset_dictionary_packs_roles_and_many_endpoints_far_below_wincred_limit() {
        let roles = BTreeMap::from([
            ("default".into(), "anthropic/claude-sonnet-4-6".into()),
            ("strong".into(), "anthropic/claude-opus-4-6".into()),
            ("fast".into(), "gemini/gemini-2.5-flash".into()),
            ("small".into(), "unsloth/Qwen3-32B-GGUF".into()),
            (
                "creative".into(),
                "openrouter/anthropic/claude-opus-4-6".into(),
            ),
        ]);
        let custom = (0..15)
            .map(|idx| CustomEndpoint {
                id: format!("runpod-worker-{idx}"),
                display_name: format!("RunPod vLLM Worker {idx}"),
                base_url: format!("https://api.runpod.ai/v2/ep_worker_{idx}/openai/v1"),
                dialect: Dialect::OpenAi,
            })
            .collect();
        let config = StoredConfig {
            urls: BTreeMap::from([("unsloth".into(), "http://127.0.0.1:8888/v1".into())]),
            custom,
            roles,
            mcp_servers: BTreeMap::new(),
        };
        let blob = encode_config(&config).unwrap();
        assert_eq!(&blob[..2], &[1, 0]);
        assert!(blob.len() < serde_json::to_vec(&config).unwrap().len() / 2);
        assert!(blob.len() < WINCRED_BLOB_CAP);
        assert_eq!(decode_config(&blob).unwrap(), config);
    }

    #[test]
    fn blobs_larger_than_one_wincred_entry_round_trip_for_other_backends() {
        let config = StoredConfig {
            urls: (0..2000)
                .map(|i| (format!("provider-{i}"), format!("https://example.test/{i}")))
                .collect(),
            ..StoredConfig::default()
        };
        let blob = encode_config(&config).unwrap();
        assert!(blob.len() > WINCRED_BLOB_CAP);
        assert_eq!(decode_config(&blob).unwrap(), config);
    }

    #[test]
    fn json_limit_is_inclusive_on_both_write_and_read() {
        let mut config = StoredConfig::default();
        config.roles.insert("default".into(), String::new());
        let overhead = serde_json::to_vec(&config).unwrap().len();
        let padding = "x".repeat(MAX_JSON_BYTES - overhead);
        config.roles.insert("default".into(), padding);
        let blob = encode_config(&config).unwrap();
        assert_eq!(decode_config(&blob).unwrap(), config);

        config.roles.get_mut("default").unwrap().push('x');
        let encode_err = encode_config(&config).unwrap_err();
        assert_eq!(
            encode_err.facts[&runvil_types::ErrorFact::Reason],
            "edit_too_large"
        );
        let oversized = compress_json(&serde_json::to_vec(&config).unwrap()).unwrap();
        assert!(oversized.len() < WINCRED_BLOB_CAP);
        let decode_err = decode_config(&oversized).unwrap_err();
        assert_eq!(
            decode_err.facts[&runvil_types::ErrorFact::Reason],
            "config_too_large"
        );
    }

    #[test]
    fn rejects_unknown_versions_and_incomplete_or_damaged_streams() {
        let mut blob = encode_config(&StoredConfig::default()).unwrap();
        for end in 0..blob.len() {
            assert!(decode_config(&blob[..end]).is_err(), "prefix length {end}");
        }
        for version in [[99, 0], [1, 1]] {
            blob[..2].copy_from_slice(&version);
            assert!(decode_config(&blob).is_err());
        }
        blob[..2].copy_from_slice(&[1, 0]);
        blob.push(0);
        assert!(decode_config(&blob).is_err());
        // DEFLATE reserves block type 3.
        assert!(decode_config(&[1, 0, 0x07]).is_err());
    }

    #[test]
    fn rejects_invalid_settings_without_exposing_json_values() {
        for json in [r#"{"urls":"#, r#"{"roles":"synthetic-secret"}"#] {
            let blob = compress_json(json.as_bytes()).unwrap();
            let error = decode_config(&blob).unwrap_err();
            assert!(!format!("{error} {error:?}").contains("synthetic-secret"));
        }
    }
}
