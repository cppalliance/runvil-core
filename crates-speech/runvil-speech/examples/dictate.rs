//! Dictate one take into a local Runvil speech session.

use std::env;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::Stdio;

use runvil_speech::assets::{AssetStore, Progress};
use runvil_speech::{
    Error, ErrorCode, Listening, LocalOptions, Microphone, Session, Speech, Transcript,
};

const HELP: &str = "\
Usage: dictate [--cpu | --cpu-library PATH] [--device NAME | --file PATH]

Speak into the microphone and press Enter to finish. Only the final
English transcript goes to stdout. Requires ffmpeg on PATH.

  --cpu               Force CPU inference, including on Apple Silicon
  --cpu-library PATH  Use a trusted local whisper.cpp CPU build with pinned models
  --device NAME       PulseAudio source on Linux, AVFoundation audio index on
                      macOS, or DirectShow microphone name (required on Windows)
  --file PATH         Replay a recording in real time and finish at end of file
  -h, --help          Show this help

Set RUNVIL_SPEECH_CACHE to choose where the runtime and models are cached.";

#[derive(Debug)]
struct Status;

impl Progress for Status {
    fn set_text(&self, text: &str) {
        // Report each loading stage once, skipping per-percent updates.
        if !text.ends_with('%') {
            eprintln!("{text}");
        }
    }
}

enum Source {
    Mic(Microphone),
    File(PathBuf),
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let options = LocalOptions::default().progress(Status);
    let (options, input) = match args.as_slice() {
        [flag, rest @ ..] if flag == "--cpu" => (options.cpu_only(), rest),
        [flag, path, rest @ ..] if flag == "--cpu-library" => (options.cpu_library(path), rest),
        input => (options, input),
    };
    let source = match input {
        [flag] if flag == "-h" || flag == "--help" => {
            println!("{HELP}");
            return Ok(());
        }
        [flag, path] if flag == "--file" => {
            let path = PathBuf::from(path);
            if !tokio::fs::metadata(&path)
                .await
                .is_ok_and(|meta| meta.is_file())
            {
                return Err(Error::new(
                    ErrorCode::InvalidPath,
                    format!("Cannot open {}", path.display()),
                    HELP,
                ));
            }
            Source::File(path)
        }
        [] => Source::Mic(Microphone::default_input()?),
        [flag, name] if flag == "--device" => {
            let name = name
                .to_str()
                .ok_or_else(|| Error::new(ErrorCode::NotUtf8, "Invalid device name", HELP))?;
            Source::Mic(Microphone::named(name)?)
        }
        _ => return Err(Error::new(ErrorCode::InvalidValue, HELP, HELP)),
    };

    // Check the optional capture tool before downloading the models.
    let status = tokio::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .status()
        .await
        .map_err(|cause| {
            Error::new(
                ErrorCode::RequirementsUnmet,
                "Cannot start FFmpeg",
                "Install ffmpeg on PATH.",
            )
            .with_cause(&cause)
        })?;
    if !status.success() {
        return Err(Error::new(
            ErrorCode::RequirementsUnmet,
            format!("ffmpeg -version failed with {status}"),
            "Check your FFmpeg installation.",
        ));
    }

    let cache = AssetStore::default_root()?;
    eprintln!("Using speech assets in {}", cache.display());
    let speech = Speech::local().load_with(options.cache_dir(cache)).await?;
    let result = async {
        match source {
            Source::Mic(mic) => dictate(speech.listen(mic).await?, true).await,
            Source::File(path) => dictate(speech.replay(path).await?, false).await,
        }
    }
    .await;
    if io::stderr().is_terminal() {
        eprint!("\r\x1b[2K");
    }
    let shutdown = speech.shutdown().await;
    writeln!(io::stdout().lock(), "{}", result?.trim()).map_err(|cause| terminal_error(&cause))?;
    shutdown
}

async fn dictate(mut session: Session<Listening>, interactive: bool) -> Result<String, Error> {
    let (stop, mut enter) = tokio::sync::oneshot::channel();
    if interactive {
        eprintln!("Listening. Press Enter to finish.");
        // A stalled stdin read must not delay Tokio shutdown on capture failure.
        std::thread::Builder::new()
            .spawn(move || {
                let _ = stop.send(io::stdin().read_line(&mut String::new()));
            })
            .map_err(|cause| terminal_error(&cause))?;
    }

    loop {
        tokio::select! {
            pressed = &mut enter, if interactive => {
                pressed.map_err(|cause| Error::new(ErrorCode::Internal,
                    "Input thread exited", "Cannot read the terminal.").with_cause(&cause))?
                    .map_err(|cause| terminal_error(&cause))?;
                return session.finish().wait().await;
            }
            event = session.next() => match event? {
                Some(Transcript::Interim(text)) => caption(&text),
                Some(Transcript::Final(text)) => return Ok(text),
                None => return Err(Error::new(ErrorCode::ScopeEnded,
                    "Session ended before transcription completed", "Start a new take.")),
            }
        }
    }
}

fn caption(text: &str) {
    if io::stderr().is_terminal() {
        let start = text
            .char_indices()
            .rev()
            .nth(63)
            .map_or(0, |(index, _)| index);
        eprint!("\r\x1b[2K{}", &text[start..]);
    }
}

fn terminal_error(cause: &io::Error) -> Error {
    Error::new(
        ErrorCode::Io,
        "Terminal I/O failed",
        "Check stdin and stdout.",
    )
    .with_cause(cause)
}
