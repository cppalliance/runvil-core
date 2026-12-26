//! Runtime selection. Only Windows and Linux x86-64 have two builds.

use std::env::consts::{ARCH, OS};
use std::time::Duration;

use tokio::process::Command;

use crate::pins::{self, Runtime};
use crate::{Error, Work};

pub(crate) fn select(work: &Work) -> Result<(Runtime<'static>, Option<Runtime<'static>>), Error> {
    let (default, cuda) = builds(OS, ARCH)?;
    // b4938 enables all six extensions with GGML_NATIVE off, including in
    // the CPU code the GPU builds run before dispatching to a device.
    #[cfg(target_arch = "x86_64")]
    for (name, present) in [
        ("sse4.2", std::arch::is_x86_feature_detected!("sse4.2")),
        ("avx", std::arch::is_x86_feature_detected!("avx")),
        ("avx2", std::arch::is_x86_feature_detected!("avx2")),
        ("bmi2", std::arch::is_x86_feature_detected!("bmi2")),
        ("fma", std::arch::is_x86_feature_detected!("fma")),
        ("f16c", std::arch::is_x86_feature_detected!("f16c")),
    ] {
        if !present {
            return Err(Error::Unsupported(format!(
                "b4938 requires CPU extension {name}"
            )));
        }
    }
    if let Some(cuda) = cuda
        && let Some(report) = work.wait(probe())?
    {
        let devices = std::env::var_os("CUDA_VISIBLE_DEVICES");
        let visible = devices.as_ref().map(|value| value.to_string_lossy());
        #[cfg(target_os = "linux")]
        let cpp = cpp_runtime(work)?;
        #[cfg(not(target_os = "linux"))]
        let cpp: Option<Vec<u8>> = None;
        if compatible(OS, &report, visible.as_deref(), cpp.as_deref()) {
            return Ok((cuda, Some(default)));
        }
    }
    Ok((default, None))
}

fn builds(os: &str, arch: &str) -> Result<(Runtime<'static>, Option<Runtime<'static>>), Error> {
    match (os, arch) {
        ("windows", "x86_64") => Ok((pins::WINDOWS, Some(pins::WINDOWS_CUDA))),
        ("linux", "x86_64") => Ok((pins::LINUX, Some(pins::LINUX_CUDA))),
        ("linux", "aarch64") => Ok((pins::LINUX_ARM, None)),
        ("macos", "x86_64") => Ok((pins::MAC_INTEL, None)),
        ("macos", "aarch64") => Ok((pins::MAC_METAL, None)),
        _ => Err(Error::Unsupported(format!(
            "b4938 has no build for {os}-{arch}"
        ))),
    }
}

async fn probe() -> Option<String> {
    let mut command = Command::new("nvidia-smi");
    command.kill_on_drop(true).args([
        "--query-gpu=compute_cap,driver_version",
        "--format=csv,noheader",
    ]);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let output = tokio::time::timeout(Duration::from_secs(5), command.output())
        .await
        .ok()?
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn compatible(os: &str, report: &str, visible: Option<&str>, cpp: Option<&[u8]>) -> bool {
    // CUDA orders devices independently of nvidia-smi. Every GPU that
    // could be device zero must work with this build.
    let mut count = 0;
    for line in report.lines().filter(|line| !line.trim().is_empty()) {
        let Some((cap, driver)) = line.split_once(',') else {
            return false;
        };
        let Some(major) = driver
            .trim()
            .split('.')
            .next()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            return false;
        };
        let cap = cap.trim();
        if os == "windows" {
            // b4938 ships native CUDA 13 code for just these capabilities.
            // Other GPUs would need a driver that can compile its PTX.
            if major < 580 || !matches!(cap, "8.6" | "8.9" | "12.0" | "12.1") {
                return false;
            }
        } else if major < 570
            || !cap
                .split_once('.')
                .is_some_and(|(a, b)| a.parse::<u32>().is_ok() && b.parse::<u32>().is_ok())
        {
            return false;
        }
        count += 1;
    }
    if count == 0 {
        return false;
    }
    if let Some(devices) = visible {
        let first = devices.split(',').next().unwrap_or_default().trim();
        // An unmatched UUID on Windows risks a shutdown crash after CUDA
        // falls back to CPU: https://github.com/ggml-org/whisper.cpp/issues/2373
        let identifier = os == "linux" && (first.starts_with("GPU-") || first.starts_with("MIG-"));
        if !identifier && !first.parse::<usize>().is_ok_and(|index| index < count) {
            return false;
        }
    }
    // Linux's libggml-cuda.so.0 needs GCC 12's condition_variable::wait.
    os == "windows"
        || cpp.is_some_and(|bytes| {
            bytes
                .split(|&byte| byte == 0)
                .any(|name| name == b"GLIBCXX_3.4.30")
        })
}

#[cfg(target_os = "linux")]
fn cpp_runtime(work: &Work) -> Result<Option<Vec<u8>>, Error> {
    for path in [
        "/usr/lib/x86_64-linux-gnu/libstdc++.so.6",
        "/usr/lib64/libstdc++.so.6",
        "/lib/x86_64-linux-gnu/libstdc++.so.6",
        "/lib64/libstdc++.so.6",
        "/usr/lib/libstdc++.so.6",
    ] {
        match std::fs::read(path) {
            Ok(bytes) => return Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                work.report(&format!("Cannot read {path}: {error}, using CPU"), 0, None)?;
                break;
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_platform_selects_its_pinned_archive_and_library() {
        let mut hashes = std::collections::BTreeSet::new();
        for (os, arch, library, gpu, cuda) in [
            ("windows", "x86_64", "whisper.dll", false, true),
            ("linux", "x86_64", "libwhisper.so", false, true),
            ("linux", "aarch64", "libwhisper.so", false, false),
            ("macos", "x86_64", "libwhisper.dylib", false, false),
            ("macos", "aarch64", "libwhisper.dylib", true, false),
        ] {
            let (base, alternate) = builds(os, arch).unwrap();
            assert_eq!(base.gpu, gpu);
            assert_eq!(alternate.is_some(), cuda);
            for runtime in std::iter::once(base).chain(alternate) {
                let suffix = if !runtime.gpu {
                    ""
                } else if gpu {
                    "-metal"
                } else {
                    "-cuda"
                };
                assert_eq!(runtime.library, library);
                assert_eq!(runtime.platform, format!("{os}-{arch}{suffix}"));
                assert_eq!(
                    runtime.archive.name(),
                    format!("whisper-b4938-{os}-{arch}{suffix}.zip")
                );
                assert!(hashes.insert(runtime.archive.sha256));
            }
        }
        assert_eq!(hashes.len(), 7);
        for pin in pins::MODELS {
            assert!(hashes.insert(pin.sha256));
        }
        assert!(
            hashes
                .iter()
                .all(|pin| pin.len() == 64 && pin.bytes().all(|b| b.is_ascii_hexdigit()))
        );
        assert!(builds("windows", "aarch64").is_err());
    }

    #[test]
    fn windows_requires_visible_native_gpus_and_driver_580() {
        let report = "8.6, 580.12\r\n12.1, 591.86\r\n";
        assert!(compatible("windows", report, Some("1,0"), None));
        for hidden in ["", "-1", "2", "GPU-abc", "MIG-abc"] {
            assert!(!compatible("windows", report, Some(hidden), None));
        }
        for bad in ["", "8.6, 579.4", "8.9, 591.1\n9.0, 591.1", "8.6, [N/A]"] {
            assert!(!compatible("windows", bad, None, None));
        }
    }

    #[test]
    fn linux_requires_driver_570_and_the_bundles_cpp_symbol() {
        let report = "7.5, 570.133.07\n";
        let cpp = Some(&b"\0GLIBCXX_3.4.30\0"[..]);
        assert!(compatible("linux", report, Some("GPU-abcd"), cpp));
        assert!(!compatible("linux", report, None, None));
        assert!(!compatible("linux", "8.6, 569.1", None, cpp));
        assert!(!compatible(
            "linux",
            report,
            None,
            Some(b"GLIBCXX_3.4.300\0")
        ));
    }
}
