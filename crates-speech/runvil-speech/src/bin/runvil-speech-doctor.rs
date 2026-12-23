//! Offline diagnostics for the local Runvil speech service.

use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::time::Duration;

use anyhow::Context as _;
use runvil_speech::assets::{AssetStore, Model, Runtime, WHISPER_RELEASE};
use runvil_speech::{Error, SpeechConfig, SpeechModel, SpeechService, SpeechTuning};
use tokio_util::sync::CancellationToken;

const HELP: &str = "\
Usage: runvil-speech-doctor [--cuda] [--load]

Check local speech without downloading files or opening a microphone.
Uses RUNVIL_SPEECH_CACHE or ~/.cache/runvil-speech.

  --cuda      Check the CUDA runtime instead of the default build
  --load      Start the verified models and open a live session
  -h, --help  Show this help

Output is tab-separated (status, check, detail). Try piping it to
awk '$1 == \"fail\"' or cut -f2,3.
Exit 0 if all required checks pass, 1 on failure, 2 for invalid arguments.";

fn main() -> ExitCode {
    let mut cuda = false;
    let mut load = false;
    for arg in env::args_os().skip(1) {
        match arg.to_str() {
            Some("--cuda") => cuda = true,
            Some("--load") => load = true,
            Some("-h" | "--help") => {
                println!("{HELP}");
                return ExitCode::SUCCESS;
            }
            _ => {
                eprintln!(
                    "Unknown option {}\n\n{HELP}",
                    arg.to_string_lossy().escape_debug()
                );
                return ExitCode::from(2);
            }
        }
    }

    match diagnose(&mut io::stdout().lock(), cuda, load) {
        Ok(code) => code,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Cannot write report: {error}");
            ExitCode::FAILURE
        }
    }
}

// Keep the first two fields under eight characters so the tabs also line
// up on a terminal. No color, padding, or alternate format when redirected.
fn row(out: &mut impl Write, status: &str, key: &str, detail: &str) -> io::Result<()> {
    let mut line = String::new();
    for c in detail.chars() {
        if c.is_control() || c == '\\' {
            line.extend(c.escape_default());
        } else {
            line.push(c);
        }
    }
    writeln!(out, "{status}\t{key}\t{line}")
}

fn diagnose(out: &mut impl Write, cuda: bool, load: bool) -> io::Result<ExitCode> {
    let host = format!(
        "{}-{}  runvil-speech {}",
        env::consts::OS,
        env::consts::ARCH,
        env!("CARGO_PKG_VERSION")
    );
    row(out, "info", "host", &host)?;
    check_ffmpeg(out)?;
    let runtime = if cuda {
        Runtime::cuda_for_host()
    } else {
        Runtime::for_host()
    };
    match &runtime {
        Ok(target) => row(
            out,
            "ok",
            "target",
            &format!("whisper.cpp {WHISPER_RELEASE} for {}", target.platform()),
        )?,
        Err(error) => row(out, "fail", "target", &error.message)?,
    }
    let Some(store) = check_cache(out)? else {
        return Ok(ExitCode::FAILURE);
    };
    let cancel = CancellationToken::new();
    let mut damaged = false;
    let mut asset = |key: &str, name: &str, result: Result<Option<PathBuf>, Error>| {
        let path = match result {
            Ok(Some(path)) => {
                row(out, "ok", key, &format!("{name} verified"))?;
                Some(path)
            }
            Ok(None) => {
                row(out, "fail", key, &format!("{name} is missing"))?;
                None
            }
            Err(error) => {
                damaged = true;
                row(out, "fail", key, &error.message)?;
                None
            }
        };
        Ok::<_, io::Error>(path)
    };
    let library = match runtime {
        Ok(target) => asset(
            "runtime",
            &target.archive_name(),
            store.cached_runtime(target, &cancel),
        )?,
        Err(_) => None,
    };
    let mut model = |key, pin: Model| asset(key, pin.name(), store.cached_model(pin, &cancel));
    let interim = model("interim", Model::BaseEn)?;
    let final_model = model("final", Model::SmallEn)?;
    let silero = model("vad", Model::Silero)?;

    let (Some(library), Some(interim), Some(final_model), Some(silero)) =
        (library, interim, final_model, silero)
    else {
        if damaged || runtime.is_ok() {
            let hint = if damaged {
                "Check the reported paths or set RUNVIL_SPEECH_CACHE to a fresh directory."
            } else if cuda {
                "Provision the CUDA runtime and models with AssetStore."
            } else {
                "Fetch missing files with `cargo run --locked --example dictate`."
            };
            row(out, "info", "next", hint)?;
        }
        return Ok(ExitCode::FAILURE);
    };

    if load {
        match start(library, interim, final_model, silero, &cancel) {
            Ok(backend) => row(
                out,
                "ok",
                "session",
                &format!("Ready for live speech on {backend}."),
            )?,
            Err(error) => {
                row(out, "fail", "session", &error.to_string())?;
                return Ok(ExitCode::FAILURE);
            }
        }
    } else {
        row(
            out,
            "info",
            "next",
            "All files verified. Add --load to test a live session.",
        )?;
    }
    Ok(ExitCode::SUCCESS)
}

fn check_cache(out: &mut impl Write) -> io::Result<Option<AssetStore>> {
    let Some(cache) = env::var_os("RUNVIL_SPEECH_CACHE")
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|home| home.join(".cache/runvil-speech")))
        .filter(|path| !path.as_os_str().is_empty())
    else {
        row(
            out,
            "fail",
            "cache",
            "Set RUNVIL_SPEECH_CACHE to a directory.",
        )?;
        return Ok(None);
    };
    row(out, "info", "cache", &cache.to_string_lossy())?;
    match std::fs::symlink_metadata(&cache) {
        Ok(meta) if !meta.is_dir() => {
            row(
                out,
                "fail",
                "folder",
                "Set RUNVIL_SPEECH_CACHE to a directory, avoiding files and symlinks.",
            )?;
            return Ok(None);
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            row(out, "fail", "folder", &error.to_string())?;
            return Ok(None);
        }
        _ => {}
    }
    Ok(Some(AssetStore::new(cache)))
}

fn check_ffmpeg(out: &mut impl Write) -> io::Result<()> {
    match Command::new("ffmpeg").arg("-version").output() {
        Ok(output) if output.status.success() => {
            let banner = String::from_utf8_lossy(&output.stdout);
            let version = banner.split_whitespace().nth(2).unwrap_or("available");
            row(out, "ok", "ffmpeg", &format!("{version} (dictate example)"))
        }
        Ok(output) => row(
            out,
            "warn",
            "ffmpeg",
            &format!("ffmpeg -version failed with {}", output.status),
        ),
        Err(error) => row(
            out,
            "warn",
            "ffmpeg",
            &format!("Put FFmpeg on PATH for the dictate example ({error})."),
        ),
    }
}

fn start(
    library: PathBuf,
    interim: PathBuf,
    final_model: PathBuf,
    silero: PathBuf,
    cancel: &CancellationToken,
) -> Result<&'static str, Box<dyn std::error::Error>> {
    let config = SpeechConfig::new(
        library,
        silero,
        SpeechModel::new(Model::BaseEn.name(), interim)?,
        Some(SpeechModel::new(Model::SmallEn.name(), final_model)?),
        SpeechTuning::default(),
    )?;
    let runtime = tokio::runtime::Runtime::new().context("starting the Tokio runtime")?;
    let service = SpeechService::new().load(config, None, cancel)?;
    let result: Result<_, Box<dyn std::error::Error>> = runtime.block_on(async {
        let mut session = service.open_session()?;
        let event = tokio::time::timeout(Duration::from_secs(5), session.next_event())
            .await
            .map_err(|_| "Timed out waiting for session.created")?
            .ok_or("Session closed before session.created")?;
        if event["type"] != "session.created" {
            return Err("Expected session.created as the first event".into());
        }
        Ok(if service.status().gpu() { "GPU" } else { "CPU" })
    });
    let shutdown = service.try_shutdown();
    let device = result?;
    shutdown?;
    Ok(device)
}
