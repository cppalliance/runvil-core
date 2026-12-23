//! Dictate one take into a local Runvil speech session.

use std::env;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use runvil_speech::assets::{AssetStore, Progress, Runtime};
use runvil_speech::{RealtimeSession, SpeechConfig, SpeechService};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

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

fn main() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let (cpu_only, library, input) = match args.as_slice() {
        [flag, rest @ ..] if flag == "--cpu" => (true, None, rest),
        [flag, path, rest @ ..] if flag == "--cpu-library" => (true, Some(Path::new(path)), rest),
        input => (false, None, input),
    };
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg.args(["-hide_banner", "-loglevel", "error"]);
    match input {
        [flag] if flag == "-h" || flag == "--help" => {
            println!("{HELP}");
            return Ok(());
        }
        [flag, path] if flag == "--file" => {
            let path = Path::new(path);
            ensure!(path.is_file(), "Cannot open {}", path.display());
            ffmpeg
                .args(["-nostdin", "-re", "-protocol_whitelist", "file", "-i"])
                .arg(path);
        }
        [] => microphone_input(&mut ffmpeg, None)?,
        [flag, name] if flag == "--device" => microphone_input(
            &mut ffmpeg,
            Some(name.to_str().context("Invalid device name")?),
        )?,
        _ => bail!("{HELP}"),
    }

    // Check the audio dependency before downloading models on the first run.
    let status = std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .status()
        .context("Cannot start ffmpeg. Install it and put it on PATH")?;
    ensure!(status.success(), "ffmpeg -version failed with {status}");

    let cache = env::var_os("RUNVIL_SPEECH_CACHE")
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|home| home.join(".cache/runvil-speech")))
        .filter(|path| !path.as_os_str().is_empty())
        .context("Set RUNVIL_SPEECH_CACHE to a writable directory")?;
    eprintln!("Using speech assets in {}", cache.display());
    let runtime = tokio::runtime::Runtime::new().context("starting the Tokio runtime")?;
    let progress: Arc<dyn Progress> = Arc::new(Status);
    let cancel = CancellationToken::new();
    let store = AssetStore::new(cache);
    let status = Some(progress.as_ref());
    let config = match library {
        Some(path) => SpeechConfig::with_pinned_models(&store, path, status, &cancel)?,
        None => SpeechConfig::pinned(&store, Runtime::for_host()?, status, &cancel)?,
    };
    let config = if cpu_only { config.cpu_only() } else { config };
    let service = SpeechService::new().load(config, Some(&progress), &cancel)?;

    // Keep blocking model loading and worker shutdown outside the async runtime.
    let result = runtime.block_on(async { dictate(service.open_session()?, ffmpeg).await });
    if io::stderr().is_terminal() {
        eprint!("\r\x1b[2K");
    }
    let shutdown = service.try_shutdown();
    writeln!(io::stdout().lock(), "{}", result?.trim()).context("writing the transcript")?;
    shutdown?;
    Ok(())
}

fn microphone_input(ffmpeg: &mut Command, device: Option<&str>) -> Result<()> {
    match env::consts::OS {
        "linux" => ffmpeg.args(["-f", "pulse", "-i", device.unwrap_or("default")]),
        "macos" => ffmpeg
            .args(["-f", "avfoundation", "-i"])
            .arg(format!(":{}", device.unwrap_or("default"))),
        "windows" => {
            let name = device.context("Pass --device with the microphone name from `ffmpeg -list_devices true -f dshow -i dummy`")?;
            ffmpeg
                .args(["-f", "dshow", "-i"])
                .arg(format!("audio={name}"))
        }
        _ => bail!("No microphone input for this platform"),
    };
    ffmpeg.stdin(Stdio::piped());
    Ok(())
}

async fn dictate(mut session: RealtimeSession, mut ffmpeg: Command) -> Result<String> {
    session
        .send(json!({
            "type": "session.update",
            "session": {
                "type": "transcription",
                "include": ["item.input_audio_transcription.hypothesis"]
            }
        }))
        .await?;

    let mut child = ffmpeg
        .args(["-ac", "1", "-ar", "24000", "-f", "s16le", "pipe:1"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("Cannot start FFmpeg capture")?;
    let mut audio = child.stdout.take().context("Missing FFmpeg audio pipe")?;
    let (stop, mut enter) = tokio::sync::oneshot::channel();
    if child.stdin.is_some() {
        eprintln!("Listening. Press Enter to finish.");
        // A blocking stdin read must not hold up runtime shutdown if capture fails.
        std::thread::spawn(move || {
            let _ = stop.send(io::stdin().read_line(&mut String::new()));
        });
    }

    let mut pending = None;
    let mut committed = false;
    loop {
        tokio::select! {
            pressed = &mut enter, if child.stdin.is_some() => {
                pressed?.context("reading Enter from stdin")?;
                // Ask FFmpeg to flush its resampler, then drain the pipe through EOF.
                if let Some(mut control) = child.stdin.take()
                    && let Err(error) = control.write_all(b"q").await
                    && error.kind() != io::ErrorKind::BrokenPipe
                {
                    return Err(error.into());
                }
            }
            samples = read_pcm(&mut audio, &mut pending), if !committed => {
                if let Some(samples) = samples? {
                    session.append_pcm16_owned(samples).await?;
                } else {
                    // FFmpeg may already have closed stdin when Enter arrived.
                    // Its exit status decides whether to commit the drained audio.
                    let status = child.wait().await.context("waiting for FFmpeg")?;
                    ensure!(status.success(), "FFmpeg exited with {status}");
                    session.commit().await?;
                    committed = true;
                    if io::stderr().is_terminal() {
                        eprint!("\r\x1b[2KFinishing transcript…");
                    }
                }
            }
            event = session.next_event() => {
                let event = event.context("Speech session ended before transcription completed")?;
                if let Some(text) = transcript(&event, !committed)? {
                    return Ok(text.to_owned());
                }
            }
        }
    }
}

// Keep a split sample across select! iterations. Waiting for its second
// byte outside select! would prevent Enter from stopping a stalled capture.
async fn read_pcm(
    audio: &mut (impl AsyncRead + Unpin),
    pending: &mut Option<u8>,
) -> Result<Option<Vec<i16>>> {
    let mut bytes = [0; 4800]; // 100 ms of mono 24 kHz PCM16
    loop {
        let offset = usize::from(pending.is_some());
        let count = audio
            .read(&mut bytes[offset..])
            .await
            .context("reading PCM from FFmpeg")?;
        if count == 0 {
            ensure!(pending.is_none(), "Incomplete PCM16 sample");
            return Ok(None);
        }
        if let Some(low) = *pending {
            bytes[0] = low;
        }
        let (pairs, tail) = bytes[..offset + count].as_chunks::<2>();
        *pending = tail.first().copied();
        if !pairs.is_empty() {
            return Ok(Some(
                pairs.iter().copied().map(i16::from_le_bytes).collect(),
            ));
        }
    }
}

#[tokio::test]
async fn stop_can_interrupt_a_split_sample_without_losing_audio() -> Result<()> {
    let (mut writer, mut reader) = tokio::io::duplex(4);
    let mut pending = None;
    writer
        .write_all(&[1])
        .await
        .context("writing the first sample byte")?;
    tokio::select! {
        biased;
        result = read_pcm(&mut reader, &mut pending) => bail!("unexpected audio: {result:?}"),
        () = std::future::ready(()) => {}
    }
    assert_eq!(pending, Some(1));
    writer
        .write_all(&[2, 3, 4])
        .await
        .context("writing the remaining sample bytes")?;
    drop(writer);
    assert_eq!(
        read_pcm(&mut reader, &mut pending).await?,
        Some(vec![513, 1027])
    );
    assert_eq!(read_pcm(&mut reader, &mut pending).await?, None);
    Ok(())
}

#[tokio::test]
async fn truncated_audio_cannot_be_committed() -> Result<()> {
    let mut audio = &[1_u8, 0, 2][..];
    let mut pending = None;
    assert_eq!(read_pcm(&mut audio, &mut pending).await?, Some(vec![1]));
    assert!(read_pcm(&mut audio, &mut pending).await.is_err());
    Ok(())
}

fn transcript(event: &serde_json::Value, show_caption: bool) -> Result<Option<&str>> {
    let text = || event["transcript"].as_str().context("Missing transcript");
    match event["type"].as_str() {
        Some("conversation.item.input_audio_transcription.hypothesis")
            if show_caption && io::stderr().is_terminal() =>
        {
            // Each hypothesis replaces the previous one. Show its last 64 characters.
            let caption = text()?;
            let start = caption
                .char_indices()
                .rev()
                .nth(63)
                .map_or(0, |(index, _)| index);
            eprint!("\r\x1b[2K{}", &caption[start..]);
        }
        Some("conversation.item.input_audio_transcription.completed") => return Ok(Some(text()?)),
        Some("error" | "conversation.item.input_audio_transcription.failed") => {
            let message = event["error"]["message"]
                .as_str()
                .unwrap_or("Unknown speech error");
            bail!("{message}");
        }
        _ => {}
    }
    Ok(None)
}
