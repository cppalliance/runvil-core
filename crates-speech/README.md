# Runvil Speech

Live speech-to-text for Runvil applications. The `runvil-speech` crate contains the interim and final transcription pipeline, including Silero voice detection, endpointing, and transcript assembly. `runvil-speech-assets` manages the native whisper.cpp runtime and model files.

| Feature | Entry point |
| --- | --- |
| `microphone` (default) | `Speech::listen` for microphone input and `Speech::replay` for recordings. Includes `local` and uses FFmpeg. |
| `local` | `Speech::listen_pcm16` for raw audio, `SpeechService::open_session` for Realtime commands, and `SpeechService::routes` for HTTP and WebSocket clients |
| `client` | `client::RealtimeClient` for an authenticated WebSocket connection to a transcription endpoint |
| `doctor` | `runvil-speech-doctor` for offline diagnostics. Enables `local` |

## Dictate from the terminal

Install FFmpeg on your `PATH`, then run the [dictation example](runvil-speech/examples/dictate.rs) from the repository root.

```sh
cargo run --locked -p runvil-speech --example dictate
```

The first run downloads the pinned runtime and English models to `~/.cache/runvil-speech`. Set `RUNVIL_SPEECH_CACHE` to use another directory. Transcription runs locally.

Speak when you see **Listening** and press **Enter** to finish. Live captions appear on the terminal. Only the final transcript goes to stdout, so you can redirect it to a file.

Linux uses the default PulseAudio source and macOS uses the default AVFoundation microphone. Use `--device` to select a source name or audio index. On Windows, run `ffmpeg -list_devices true -f dshow -i dummy` and pass the DirectShow microphone name. You can also replay a recording at normal speed on any platform.

```sh
cargo run --locked -p runvil-speech --example dictate -- --device "Microphone (USB Audio Device)"
cargo run --locked -p runvil-speech --example dictate -- --file recording.wav > transcript.txt
```

## Live transcription in Rust

This example captures ten seconds from the default Linux or macOS microphone.
On Windows, replace `Microphone::default_input()?` with `Microphone::named("your DirectShow device")?`.
Use Tokio with `macros`, `rt-multi-thread`, and `time`.

```rust
use std::time::Duration;
use runvil_speech::{Error, Microphone, Speech, Transcript};

#[tokio::main]
async fn main() -> Result<(), Error> {
    let mic = Microphone::default_input()?;
    let speech = Speech::local().load().await?;
    let mut session = speech.listen(mic).await?;
    let stop = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(stop);

    loop {
        tokio::select! {
            _ = &mut stop => {
                println!("{}", session.finish().wait().await?);
                break;
            }
            event = session.next() => match event? {
                Some(Transcript::Interim(text)) => eprintln!("{text}"),
                Some(Transcript::Final(text)) => { println!("{text}"); break; }
                None => break,
            }
        }
    }
    speech.shutdown().await
}
```

Loading consumes `Speech<Unloaded>` and returns `Speech<Ready>`. Reuse it across
takes. Shutdown consumes the service and joins the decoder workers. For custom
options, use `Speech::local().load_with(LocalOptions::default().cpu_only()).await?`.

Each take starts as a `Session<Listening>`. Its `finish()` method consumes the
listening handle and returns a `Session<Finalizing>`. Calling `wait()` returns
the final text. Dropping a session cancels the take. The [terminal example](runvil-speech/examples/dictate.rs)
shows how to stop on Enter and shut down even after an error.

For a recording, `speech.replay(path).await?` commits automatically at EOF.
For a custom audio source, pass a Tokio `AsyncRead` to `speech.listen_pcm16(reader).await?`
with mono 24 kHz signed little-endian PCM16. Raw PCM input works without FFmpeg.
A take needs at least 100 ms of audio. Each interim replaces the previous
caption. Slow readers may skip superseded captions. The final transcript can
be empty for silence. After a final or an error, `next()` returns `Ok(None)`.

## Run on the CPU

Put `--cpu` before the input option to disable GPU inference for both live captions and the final transcript. Silero always runs on the CPU.

```sh
cargo run --locked -p runvil-speech --example dictate -- --cpu --file recording.wav
```

In an application, call `SpeechConfig::pinned(&store, Runtime::for_host()?, None, &cancel)?.cpu_only()` and pass the result to `SpeechService::new().load(config, None, &cancel)`. The standard Linux and Windows packages require no CUDA installation. Apple Silicon uses the Metal-capable package with GPU inference disabled. The packaged x86-64 builds require SSE4.2, AVX, AVX2, BMI2, FMA and F16C.

Run the same native test from a Linux shell, macOS Terminal or Windows PowerShell. To check Windows from a WSL setup, use Windows Cargo in a Windows checkout. WSL Cargo tests the Linux shared library.

```sh
cargo xtask speech managed
```

This test verifies the host runtime, base.en, small.en, Silero and a short JFK recording (about 610 MiB total). It checks CPU status, a live caption, the final transcript and silence. It needs neither FFmpeg nor a microphone. By default it downloads into a temporary directory. Set `RUNVIL_SPEECH_CACHE` to reuse verified models and libraries and `RUNVIL_WHISPER_AUDIO` to use a local copy of the pinned `jfk.wav`.

### Automatic CPU selection

On Linux and Windows x86-64, the default managed CPU runtime selects the AVX-512F
kernel when the processor and operating system support it. Otherwise it
runs the optimized AVX2 kernel. On Apple Silicon the CPU backend uses NEON
with FP16 accumulation. Metal and Accelerate remain available. The kernels
preserve the respective release's reduction order and decoder settings.
See the [Linux measurements](../scripts/bench/native.md#managed-linux-cpu-runtime),
[Windows AVX-512 results](../scripts/bench/native.md#windows-avx-512-investigation),
[Windows AVX2 results](../scripts/bench/native.md#windows-avx2-investigation) and
[Apple Silicon checks](../scripts/bench/native.md#apple-silicon).

No flag or local build is required. To test the fallback on an AVX-512 host,
set `RUNVIL_WHISPER_DISABLE_AVX512=1` before starting the process. ggml
selects a kernel once during CPU initialization.

### Optional local CPU build

To [reproduce the Linux backend](runvil-speech-assets/native/linux-x86_64/README.md)
or test a local build, use Linux x86-64 with GCC, G++, OpenMP, CMake,
Ninja, curl, sha256sum, tar and patch.

```sh
library=$(cargo xtask speech cpu build) &&
    cargo run --locked -p runvil-speech --example dictate -- --cpu-library "$library" --file recording.wav
```

The build verifies the source archive, applies the FP16 optimization, checks
matrix results bit for bit and prints the library path. Keep the entire
`target/whisper-cpu-*/lib` directory together. Use a fresh process without
other ggml libraries on the loader search path. The managed cache and
`--cpu` behavior stay unchanged.

Applications can use `SpeechConfig::with_pinned_models(&store, &library, None, &cancel)?.cpu_only()`
with a `PathBuf` for the local library. Only pass a trusted library and
dependencies. The asset store still verifies base.en, small.en and Silero.

## Diagnose local speech

Run the [doctor](runvil-speech/src/bin/runvil-speech-doctor.rs) from the repository root. The task enables the optional `doctor` feature. It checks the host, FFmpeg, the pinned whisper.cpp archive and extracted libraries, and all three models in the dictation cache. It leaves the cache untouched, downloads nothing, and never opens the microphone.

```sh
cargo xtask doctor
cargo xtask doctor --load
```

Use `--load` to start the verified models, wait for a live session to open, and shut it down. Add `--cuda` to either command to check the CUDA build. Set `RUNVIL_SPEECH_CACHE` to inspect another installation. To build only the binary, run `cargo build --locked -p runvil-speech --features doctor --bin runvil-speech-doctor`.

Each stdout line has three tab-separated fields, with no header or color. The first is the status (`ok`, `warn`, `fail`, or `info`), the second is a stable check name, and the third is a readable detail with control characters and backslashes escaped. A missing FFmpeg only warns because the service can run without it.

```sh
target/debug/runvil-speech-doctor | awk '$1 == "fail" {print $2}'
target/debug/runvil-speech-doctor | cut -f2,3
```

The doctor exits with `0` when required checks pass, `1` on failure, and `2` for invalid arguments. To keep its exit status in a script, run it directly and save stdout to a file before filtering.

## Use from a Runvil workspace

Pin `runvil-speech` to the same Runvil Core commit as `runvil-client` and any other Core dependencies. For a remote transcription endpoint, enable only the `client` feature.

```toml
[dependencies]
runvil-speech = { version = "0.1.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>", default-features = false, features = ["client"] }
```

For microphone input, use the defaults. For local streaming without FFmpeg capture, disable the defaults and enable `local`. Add `client` to either configuration to connect to remote services too.

### Lower-level Realtime API

For in-process transcription, create a `SpeechService<Unloaded>` with `SpeechService::new()`. Call `load_pinned` on a blocking thread to obtain a `SpeechService<Ready>`. For files the application already manages, construct a `SpeechConfig` and call `load`. Only a ready service can open a session.

Call `service.shutdown_async().await?` inside Tokio so active sessions can drain. On a blocking thread, `try_shutdown()?` joins workers and reports failures. `shutdown()` logs failures. All three consume the ready service.

On a Tokio runtime, call `open_session`, append mono 24 kHz PCM16 samples with `append_pcm16`, and read interim updates and the completed transcript with `next_event`. Call `commit` to finalize a take or `clear` to discard it. `send` accepts Realtime JSON events for protocol-specific settings.

For separate capture and event tasks, move `session.input()` into the capture task and keep calling `session.next_event()` in the reader. Use `append_pcm16_owned` to transfer a `Vec<i16>` directly. Successful sends mean the command was queued. Check events for validation errors and the final result. Both queues hold eight messages, and a blocked event send ends the session after 500 ms.

The public client, service, and asset manager return the same `runvil_types::Error` that the `runvil` crate re-exports. Use `ErrorCode` and `ErrorFact` for programmatic handling.

`SpeechService<Ready>::routes` and `SpeechEndpoint::routes` provide `POST /v1/audio/transcriptions` and `GET /v1/realtime?intent=transcription`. The embedding application supplies any authentication and network access policy.

### Serve dictation on an application route

An application such as Workshop can serve its browser directly. Keep the existing authentication, Origin and subprotocol checks in the Axum handler. After those checks, return `speech.upgrade_realtime(ws)` where `ws` is the extracted `WebSocketUpgrade`. The handler selects transcription, so the browser needs no query string. This mounts only the socket and requires no Gateway connection. The standard `routes()` handler still validates `?intent=transcription`.

Use a clone of `SpeechEndpoint::new()` as handler state while loading in the background. On a blocking thread, call `load_initial` once with a closure that returns `SpeechConfig::pinned(&store, Runtime::for_host()?, None, &cancel).map(Some)`. The endpoint returns HTTP 503 until both models are ready. Its sockets and in-process sessions share eight slots. A full endpoint returns HTTP 429 before upgrading.

Cancel the loading token when the application exits and await `shutdown_async()`. Shutdown closes active sockets with code 1001. It does not wait for outstanding HTTP handshakes or provisioning callbacks. Join the loading task separately.

### Batch requests and error handling

Post a multipart `file` and `model` to `/v1/audio/transcriptions`. Use a nonempty 16 kHz mono WAV with finite samples. The file limit is 25 MiB and the whole request limit is 26 MiB. Exceeding either returns HTTP 413. Two uploads can be active per service. Retry HTTP 429 after a delay if the upload slots or decoder queue are full.

The default `json` response contains only `text`. Use `response_format=verbose_json` for the original clip duration and a single clip-wide segment. For Gateway compatibility, the server validates `temperature` and `timestamp_granularities[]` but uses fixed decoder settings and always returns an empty `words` array in verbose mode.

For Realtime connections, `RealtimeClient::connect` exposes HTTP refusals through `ErrorFact::Reason` (for example, `http_429`). Use `ErrorCode::Overloaded` for capacity, `ErrorCode::Unavailable` for HTTP 503, and `ErrorCode::PermissionDenied` for HTTP 401 or 403.

## Managed assets

The manager selects a published whisper.cpp **b4938** runtime for the platform, and pins Whisper **base.en**, Whisper **small.en**, and Silero VAD **6.2.0**. Linux and Windows x86-64 have separate CUDA builds. A caller can request one with `Runtime::cuda_for_host()` on a compatible machine.

Pass an application-owned cache directory to `AssetStore`. To reuse the dictation and doctor cache, pass the path from `AssetStore::default_root()` to `AssetStore::new`. An empty `RUNVIL_SPEECH_CACHE` or a missing home directory without an override returns `ErrorCode::InvalidPath`.

A download can run for longer than a minute while data arrives. A 60-second read timeout stops a stalled transfer. Cancelling the token interrupts a pending HTTP request or body read and discards the staged installation.

The asset manager stages files in the cache, verifies SHA-256, and publishes complete installations by renaming the staged directory. Runtime cache hits verify extracted libraries against their pins. On Linux x86-64, Windows x86-64 and Apple Silicon, the standard runtime combines the released Whisper archive with a [bundled ggml CPU library](runvil-speech-assets/native/README.md). Its cache key includes both digests. CPU library upgrades can reuse a verified archive offline and leave previous installations intact. Gateway can seed the installation from its previous cache after verifying those bytes against the same pins.

## Development checks

See the [Realtime benchmarks](../scripts/bench/README.md) for timing and allocation measurements and instructions for comparing revisions.

Run `cargo xtask --help` to list the speech tools. Use `cargo xtask miri` to check Rust ownership and `cargo xtask tsan` on Linux x86-64 to check for races across Rust, whisper.cpp and ggml. See [setup and coverage](PIPELINE.md#checking-for-races) and [native fixtures](PIPELINE.md#testing).

Run the speech tests without downloading models or native libraries.

```sh
cargo nextest run --locked -p 'runvil-speech*' --all-features
```
