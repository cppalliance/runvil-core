//! The whisper.cpp b4938 release and the three models it consumes.

#[derive(Clone, Copy, Debug)]
pub(crate) struct Pin<'a> {
    pub(crate) url: &'a str,
    pub(crate) sha256: &'a str,
    pub(crate) size: Option<u64>,
}

impl<'a> Pin<'a> {
    pub(crate) fn name(self) -> &'a str {
        self.url.rsplit('/').next().unwrap_or_default()
    }
}

pub(crate) const MODELS: [Pin<'static>; 3] = [
    Pin {
        url: "https://github.com/cppalliance/runvil/releases/download/speech-models-b4938/ggml-base.en.bin",
        sha256: "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002",
        size: None,
    },
    Pin {
        url: "https://github.com/cppalliance/runvil/releases/download/speech-models-b4938/ggml-small.en.bin",
        sha256: "c6138d6d58ecc8322097e0f987c32f1be8bb0a18532a3f88f734d1bbf9c41e5d",
        size: None,
    },
    // Silero VAD (MIT), distributed in GGML format by ggml-org.
    Pin {
        url: "https://github.com/cppalliance/runvil/releases/download/speech-models-b4938/ggml-silero-v6.2.0.bin",
        sha256: "2aa269b785eeb53a82983a20501ddf7c1d9c48e33ab63a41391ac6c9f7fb6987",
        size: Some(885_098),
    },
];

#[derive(Clone, Copy, Debug)]
pub(crate) struct Runtime<'a> {
    pub(crate) platform: &'a str,
    pub(crate) library: &'a str,
    pub(crate) gpu: bool,
    pub(crate) archive: Pin<'a>,
}

// The release asset name and cache directory use the same platform spelling.
macro_rules! runtime {
    ($platform:literal, $library:literal, $gpu:literal, $digest:literal) => {
        Runtime {
            platform: $platform,
            library: $library,
            gpu: $gpu,
            archive: Pin {
                url: concat!(
                    "https://github.com/cppalliance/runvil/releases/download/",
                    "whisper-lib-b4938/whisper-b4938-",
                    $platform,
                    ".zip"
                ),
                sha256: $digest,
                size: None,
            },
        }
    };
}

pub(crate) const WINDOWS: Runtime<'static> = runtime!(
    "windows-x86_64",
    "whisper.dll",
    false,
    "7d4b402495dd8ce1574abcdde3fb37823155571efc3f056caaf3c2b4220de42f"
);
pub(crate) const WINDOWS_CUDA: Runtime<'static> = runtime!(
    "windows-x86_64-cuda",
    "whisper.dll",
    true,
    "b2683fe38fd28d80fdb42d123c3e03d480786095b4a0affa0542ae1ce88ac752"
);
pub(crate) const MAC_METAL: Runtime<'static> = runtime!(
    "macos-aarch64-metal",
    "libwhisper.dylib",
    true,
    "3afe9e7b5754af9bb0231e6b817f2a3dc164e8d72f7e5dab11aaab529cd0e37f"
);
pub(crate) const MAC_INTEL: Runtime<'static> = runtime!(
    "macos-x86_64",
    "libwhisper.dylib",
    false,
    "7dc019031785d1d9d5da3e0235cfd4e161b9b28dee842ef743d9a11965af081a"
);
pub(crate) const LINUX: Runtime<'static> = runtime!(
    "linux-x86_64",
    "libwhisper.so",
    false,
    "1f29906b27587b5ed3412bdcaaa335cd2058e2291c496a73c03a8977e387d427"
);
pub(crate) const LINUX_CUDA: Runtime<'static> = runtime!(
    "linux-x86_64-cuda",
    "libwhisper.so",
    true,
    "d08cfcdfc72ee373745b19a71da8fd67d32fa42ac8d63cfb4a28034937eafa97"
);
pub(crate) const LINUX_ARM: Runtime<'static> = runtime!(
    "linux-aarch64",
    "libwhisper.so",
    false,
    "30033c694a77dc5a82a73a99f846461af38820efc558fd0e2c0665c43fbeee1f"
);
