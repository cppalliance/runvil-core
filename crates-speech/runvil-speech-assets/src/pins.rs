use crate::{AssetError, Error};

/// whisper.cpp release used by the native bindings.
pub const WHISPER_RELEASE: &str = "b4938";

/// A packaged whisper.cpp runtime for a particular platform and backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runtime {
    /// Windows x86-64 CPU.
    WindowsX86,
    /// Windows x86-64 CUDA.
    WindowsCuda,
    /// Apple Silicon with Metal.
    MacArm,
    /// Intel macOS.
    MacX86,
    /// Linux x86-64 CPU.
    LinuxX86,
    /// Linux x86-64 CUDA.
    LinuxCuda,
    /// Linux ARM64.
    LinuxArm,
}

/// CPU replacement built against the corresponding b4938 release (see native/README.md).
pub(crate) struct CpuLibrary {
    pub(crate) names: &'static [&'static str],
    pub(crate) bytes: &'static [u8],
    pub(crate) digest: &'static str,
}

impl Runtime {
    pub(crate) fn cpu_library(self) -> Option<CpuLibrary> {
        #[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
        if self == Self::WindowsX86 {
            return Some(CpuLibrary {
                names: &["ggml-cpu.dll"],
                bytes: include_bytes!("../native/windows-x86_64/ggml-cpu.dll"),
                digest: "7b27c9560983683662b6e72911b82552c1f0efb1a4ffd3dc87b1f23b80f91d2d",
            });
        }
        #[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
        if self == Self::MacArm {
            return Some(CpuLibrary {
                names: &[
                    "libggml-cpu.0.dylib",
                    "libggml-cpu.dylib",
                    "libggml-cpu.0.20.2.dylib",
                ],
                bytes: include_bytes!("../native/macos-aarch64-metal/libggml-cpu.0.dylib"),
                digest: "15fc47841d12c5bb830438156b7f069b6ffa165fc9118b084282df4f1ee5d2cd",
            });
        }
        #[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
        if self == Self::LinuxX86 {
            return Some(CpuLibrary {
                names: &[
                    "libggml-cpu.so.0",
                    "libggml-cpu.so",
                    "libggml-cpu.so.0.20.2",
                ],
                bytes: include_bytes!("../native/linux-x86_64/libggml-cpu.so.0"),
                digest: "f1e9183c2692a257fc2a98cdbe005ccc6c38cc129c4f3226cd171488d8240f7b",
            });
        }
        None
    }

    /// Selects the standard runtime for the current machine.
    ///
    /// # Errors
    /// Returns an error when there is no compatible packaged runtime.
    pub fn for_host() -> Result<Self, Error> {
        Self::select_host(false)
    }

    /// Selects the CUDA runtime on Linux or Windows x86-64. The caller
    /// supplies a compatible NVIDIA driver.
    ///
    /// # Errors
    /// Returns an error when the platform or CPU cannot use the CUDA build.
    pub fn cuda_for_host() -> Result<Self, Error> {
        Self::select_host(true)
    }

    fn select_host(cuda: bool) -> Result<Self, Error> {
        let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
        let runtime = match (os, arch, cuda) {
            ("windows", "x86_64", false) => Self::WindowsX86,
            ("windows", "x86_64", true) => Self::WindowsCuda,
            ("macos", "aarch64", false) => Self::MacArm,
            ("macos", "x86_64", false) => Self::MacX86,
            ("linux", "x86_64", false) => Self::LinuxX86,
            ("linux", "x86_64", true) => Self::LinuxCuda,
            ("linux", "aarch64", false) => Self::LinuxArm,
            _ => return Err(AssetError::UnsupportedRuntime { os, arch, cuda }.into()),
        };
        #[cfg(target_arch = "x86_64")]
        if !(std::is_x86_feature_detected!("sse4.2")
            && std::is_x86_feature_detected!("avx")
            && std::is_x86_feature_detected!("avx2")
            && std::is_x86_feature_detected!("bmi2")
            && std::is_x86_feature_detected!("fma")
            && std::is_x86_feature_detected!("f16c"))
        {
            return Err(AssetError::UnsupportedCpu.into());
        }
        Ok(runtime)
    }

    /// The platform identifier in the release and on disk.
    #[must_use]
    pub const fn platform(self) -> &'static str {
        match self {
            Self::WindowsX86 => "windows-x86_64",
            Self::WindowsCuda => "windows-x86_64-cuda",
            Self::MacArm => "macos-aarch64-metal",
            Self::MacX86 => "macos-x86_64",
            Self::LinuxX86 => "linux-x86_64",
            Self::LinuxCuda => "linux-x86_64-cuda",
            Self::LinuxArm => "linux-aarch64",
        }
    }

    /// The main library filename. Load it alongside the other extracted files.
    #[must_use]
    pub const fn library_name(self) -> &'static str {
        match self {
            Self::WindowsX86 | Self::WindowsCuda => "whisper.dll",
            Self::MacArm | Self::MacX86 => "libwhisper.dylib",
            Self::LinuxX86 | Self::LinuxCuda | Self::LinuxArm => "libwhisper.so",
        }
    }

    /// The SHA-256 digest of the released archive.
    #[must_use]
    pub const fn sha256(self) -> &'static str {
        match self {
            Self::WindowsX86 => "7d4b402495dd8ce1574abcdde3fb37823155571efc3f056caaf3c2b4220de42f",
            Self::WindowsCuda => "b2683fe38fd28d80fdb42d123c3e03d480786095b4a0affa0542ae1ce88ac752",
            Self::MacArm => "3afe9e7b5754af9bb0231e6b817f2a3dc164e8d72f7e5dab11aaab529cd0e37f",
            Self::MacX86 => "7dc019031785d1d9d5da3e0235cfd4e161b9b28dee842ef743d9a11965af081a",
            Self::LinuxX86 => "1f29906b27587b5ed3412bdcaaa335cd2058e2291c496a73c03a8977e387d427",
            Self::LinuxCuda => "d08cfcdfc72ee373745b19a71da8fd67d32fa42ac8d63cfb4a28034937eafa97",
            Self::LinuxArm => "30033c694a77dc5a82a73a99f846461af38820efc558fd0e2c0665c43fbeee1f",
        }
    }

    /// The published archive filename.
    #[must_use]
    pub fn archive_name(self) -> String {
        format!("whisper-{WHISPER_RELEASE}-{}.zip", self.platform())
    }

    /// The published archive URL.
    #[must_use]
    pub fn source(self) -> String {
        format!(
            "https://github.com/cppalliance/runvil-gateway/releases/download/whisper-lib-{WHISPER_RELEASE}/{}",
            self.archive_name()
        )
    }
}

/// A model pinned by this release of the asset manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Model {
    /// Whisper base.en, the interim model.
    BaseEn,
    /// Whisper small.en, the final model.
    SmallEn,
    /// Silero VAD v6.2.0.
    Silero,
}

impl Model {
    /// Stable model name used in the cache and model catalog.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::BaseEn => "whisper-base-en",
            Self::SmallEn => "whisper-small-en",
            Self::Silero => "silero-vad",
        }
    }

    pub(crate) const fn version(self) -> &'static str {
        match self {
            Self::BaseEn | Self::SmallEn => "ggml",
            Self::Silero => "6.2.0",
        }
    }

    pub(crate) const fn filename(self) -> &'static str {
        match self {
            Self::BaseEn => "ggml-base.en.bin",
            Self::SmallEn => "ggml-small.en.bin",
            Self::Silero => "ggml-silero-v6.2.0.bin",
        }
    }

    /// Model download URL.
    #[must_use]
    pub const fn source(self) -> &'static str {
        match self {
            Self::BaseEn => {
                "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.en.bin"
            }
            Self::SmallEn => {
                "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.en.bin"
            }
            Self::Silero => {
                "https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v6.2.0.bin"
            }
        }
    }

    /// The SHA-256 digest of the model bytes.
    #[must_use]
    pub const fn sha256(self) -> &'static str {
        match self {
            Self::BaseEn => "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002",
            Self::SmallEn => "c6138d6d58ecc8322097e0f987c32f1be8bb0a18532a3f88f734d1bbf9c41e5d",
            Self::Silero => "2aa269b785eeb53a82983a20501ddf7c1d9c48e33ab63a41391ac6c9f7fb6987",
        }
    }
}
