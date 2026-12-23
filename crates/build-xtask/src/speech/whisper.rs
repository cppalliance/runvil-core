//! Build the verified whisper.cpp source in a private fixture directory.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;
use runvil_speech_assets::WHISPER_RELEASE;

use super::native::Fixtures;
use super::run;

// codeload.github.com/ggml-org/whisper.cpp/tar.gz/refs/tags/b4938
const SOURCE_SHA256: &str = "6d8d70a014ca2b10f8a6d006b8f423e5f5ef2afcfbe92b57ab4e01107238112a";

pub(super) fn unpack(fixtures: &Fixtures) -> Result<PathBuf> {
    let source = fixtures.fetch(
        &format!("whisper-{WHISPER_RELEASE}.tar.gz"),
        SOURCE_SHA256,
        &format!(
            "https://codeload.github.com/ggml-org/whisper.cpp/tar.gz/refs/tags/{WHISPER_RELEASE}"
        ),
    )?;
    run(Command::new("tar")
        .arg("-xzf")
        .arg(source)
        .arg("-C")
        .arg(fixtures.work()))?;
    Ok(fixtures
        .work()
        .join(format!("whisper.cpp-{WHISPER_RELEASE}")))
}

pub(super) fn build(src: &Path, options: &[&str]) -> Result<PathBuf> {
    let build = src.join("build");
    run(Command::new("cmake")
        .stdout(std::io::stderr())
        .arg("-S")
        .arg(src)
        .arg("-B")
        .arg(&build)
        .args([
            "-G",
            "Ninja",
            "-DBUILD_SHARED_LIBS=ON",
            "-DWHISPER_BUILD_TESTS=OFF",
            "-DWHISPER_BUILD_EXAMPLES=OFF",
            "-DWHISPER_BUILD_SERVER=OFF",
            "-DGGML_NATIVE=OFF",
            "-DGGML_CCACHE=OFF",
            "-DCMAKE_BUILD_WITH_INSTALL_RPATH=ON",
            "-DCMAKE_INSTALL_RPATH=$ORIGIN",
        ])
        .args(options))?;
    run(Command::new("cmake")
        .stdout(std::io::stderr())
        .arg("--build")
        .arg(&build)
        .args(["--target", "whisper", "--parallel", "4"]))?;
    Ok(build.join("bin"))
}
