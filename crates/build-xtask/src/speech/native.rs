//! Pinned fixtures for packaged and instrumented native tests.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use runvil_speech_assets::{AssetStore, Model, Runtime, WHISPER_RELEASE};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use super::{exact_test, run};

type Assets = BTreeMap<&'static str, PathBuf>;

pub(super) const PROBES: &str = "tests::packaged_runtime_handles_share_native_globals_safely";
pub(super) const STARTUP: &str = "tests::concurrent_worker_and_detector_initialization";

pub(super) fn managed() -> Result<()> {
    exact_test(
        Command::new("cargo").args(["test", "--locked", "-p", "runvil-speech", "--test", "it"]),
        "local_session::native_managed_assets_transcribe_in_process",
    )
}

/// Downloads can be shared across invocations. Keep extracted code and test
/// outputs private to one run, including when developers run two tasks at once.
pub(super) struct Fixtures {
    cache: PathBuf,
    work: TempDir,
}

impl Fixtures {
    pub(super) fn new() -> Result<Self> {
        ensure!(
            cfg!(all(target_os = "linux", target_arch = "x86_64")),
            "requires Linux x86-64"
        );
        let cache = env::current_dir()
            .context("locating the workspace")?
            .join("target/native-fixtures");
        fs::create_dir_all(&cache).with_context(|| format!("creating {}", cache.display()))?;
        Ok(Self {
            work: tempfile::tempdir_in(&cache).context("creating a native fixture directory")?,
            cache,
        })
    }

    pub(super) fn work(&self) -> &Path {
        self.work.path()
    }

    pub(super) fn fetch(&self, name: &str, digest: &str, url: &str) -> Result<PathBuf> {
        let cached = self.cache.join(name);
        if cached.is_file() && sha256(&cached)? == digest {
            return Ok(cached);
        }
        let download = self.work().join(name);
        run(Command::new("curl")
            .args([
                "--fail",
                "--location",
                "--silent",
                "--show-error",
                "--retry",
                "3",
                "--connect-timeout",
                "30",
                "--speed-time",
                "60",
                "--speed-limit",
                "1",
                "--output",
            ])
            .arg(&download)
            .arg(url))?;
        ensure!(
            sha256(&download)? == digest,
            "unexpected SHA-256 for {name}"
        );
        fs::rename(download, &cached)
            .with_context(|| format!("publishing {}", cached.display()))?;
        Ok(cached)
    }

    fn model(&self, model: Model) -> Result<PathBuf> {
        let name = model
            .source()
            .rsplit('/')
            .next()
            .context("missing model filename")?;
        self.fetch(name, model.sha256(), model.source())
    }

    fn tiny(&self) -> Result<Assets> {
        let model = self.fetch(
            "ggml-tiny.en.bin",
            "921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f",
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny.en.bin",
        )?;
        let audio = self.fetch(
            "jfk.wav",
            "59dfb9a4acb36fe2a2affc14bacbee2920ff435cb13cc314a08c13f66ba7860e",
            &format!("https://raw.githubusercontent.com/ggml-org/whisper.cpp/{WHISPER_RELEASE}/samples/jfk.wav"),
        )?;
        Ok(Assets::from([
            ("RUNVIL_WHISPER_MODEL", model),
            ("RUNVIL_WHISPER_AUDIO", audio),
        ]))
    }

    pub(super) fn smoke(&self) -> Result<Assets> {
        let mut assets = self.tiny()?;
        assets.insert("RUNVIL_SILERO_MODEL", self.model(Model::Silero)?);
        Ok(assets)
    }

    fn long_speech(&self) -> Result<Assets> {
        let clips = self.fetch(
            "stt-long-speech-1.zip",
            "c8bb0618630d5fa76026f2b6cec5ec3a0227dc12f710fb0bf01d12fdf1ed3fc7",
            "https://github.com/cppalliance/runvil/releases/download/stt-long-speech-1/stt-long-speech-1.zip",
        )?;
        let dir = self.work().join("clips");
        unzip(&clips, &dir)?;
        Ok(Assets::from([
            ("RUNVIL_WHISPER_FINAL_MODEL", self.model(Model::SmallEn)?),
            ("RUNVIL_SILERO_MODEL", self.model(Model::Silero)?),
            ("RUNVIL_LONG_SPEECH_CLIPS", dir),
        ]))
    }
}

fn sha256(path: &Path) -> Result<String> {
    let output = Command::new("sha256sum")
        .arg("--zero")
        .arg(path)
        .output()
        .context("running sha256sum")?;
    ensure!(output.status.success(), "failed to hash {}", path.display());
    Ok(String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .context("missing digest")?
        .to_owned())
}

fn unzip(archive: &Path, destination: &Path) -> Result<()> {
    run(Command::new("unzip")
        .arg("-q")
        .arg(archive)
        .arg("-d")
        .arg(destination))
}

pub(super) fn set_library(command: &mut Command, dir: &Path) -> Result<()> {
    let existing = env::var_os("LD_LIBRARY_PATH").unwrap_or_default();
    let paths = std::iter::once(dir.to_owned())
        .chain(env::split_paths(&existing).filter(|p| !p.as_os_str().is_empty()));
    command
        .env("RUNVIL_WHISPER_LIBRARY", dir.join("libwhisper.so"))
        .env("LD_LIBRARY_PATH", env::join_paths(paths)?)
        .env_remove("RUNVIL_WHISPER_FINAL_MODEL")
        .env_remove("RUNVIL_REPLAY_UPDATE");
    Ok(())
}

pub(super) fn packaged(backend: &str, suite: &str) -> Result<()> {
    let fixtures = Fixtures::new()?;
    let runtime = if backend == "cuda" {
        Runtime::LinuxCuda
    } else {
        Runtime::for_host()?
    };
    let archive = fixtures.fetch(&runtime.archive_name(), runtime.sha256(), &runtime.source())?;
    let lib = if runtime == Runtime::LinuxX86 {
        // Exercise the same pinned CPU backend and loader paths as applications.
        let store = AssetStore::new(fixtures.work().join("speech"));
        let library = store.install_runtime_with_seed(
            runtime,
            Some(&archive),
            None,
            &CancellationToken::new(),
        )?;
        library
            .parent()
            .context("runtime has no parent")?
            .to_owned()
    } else {
        let lib = fixtures.work().join("lib");
        unzip(&archive, &lib)?;
        lib
    };
    let assets = match suite {
        "controlled" => fixtures.long_speech()?,
        "accuracy" => {
            let mut assets = fixtures.long_speech()?;
            assets.insert("RUNVIL_WHISPER_MODEL", fixtures.model(Model::BaseEn)?);
            assets
        }
        "replay" => {
            let mut assets = fixtures.tiny()?;
            if env::var_os("RUNVIL_REPLAY_CAPTURE").is_none_or(|value| value.is_empty()) {
                assets.insert(
                    "RUNVIL_REPLAY_CAPTURE",
                    fixtures.work().join("capture.json"),
                );
            }
            assets
        }
        _ => fixtures.smoke()?,
    };
    let test = |target: &[&str], name| {
        let mut cmd = Command::new("cargo");
        set_library(&mut cmd, &lib)?;
        cmd.args(["test", "--locked", "-p"])
            .args(target)
            .envs(&assets);
        exact_test(&mut cmd, name)
    };
    let it = &["runvil-speech", "--test", "it"];
    match suite {
        "controlled" => {
            let plain = test(it, "long_speech::controlled::plain");
            let guided = test(it, "long_speech::controlled::guided");
            plain.and(guided)
        }
        "accuracy" => test(it, "long_speech::realtime_long_speech"),
        "replay" => test(
            it,
            "replay::native_capture::native_jfk_capture_replays_exactly_and_records_the_native_fixture_once",
        ),
        _ => {
            for name in [
                PROBES,
                STARTUP,
                "tests::packaged_runtime_receives_cpu_only_at_context_init",
            ] {
                test(&["runvil-speech-whisper-ffi", "--lib"], name)?;
            }
            test(
                it,
                "local_session::native_silero_and_whisper_stream_live_captions_and_a_final",
            )?;
            test(
                &["runvil-speech-backend-whisper", "--test", "native_whisper"],
                "a_decode_ends_when_its_cancellation_flag_is_set",
            )
        }
    }
}
