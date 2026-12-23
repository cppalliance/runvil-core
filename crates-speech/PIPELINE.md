# Speech-to-text

The transcription service turns recorded speech into live captions and completed transcripts for Runvil applications.

## Crates

| Directory | Package | Owns |
|---|---|---|
| `crates-speech/runvil-speech/` | `runvil-speech` | The batch endpoint, the realtime WebSocket session, audio buffering and resampling, segmentation, each take's transcript state, and publication |
| `crates-speech/runvil-speech-assets/` | `runvil-speech-assets` | Download, verification and installation of model files and native libraries |
| `crates-speech/runvil-speech-engine/` | `runvil-speech-engine` | Backend-neutral decoder and detector contracts, the worker threads, and the decode policy |
| `crates-speech/runvil-speech-backend-whisper/` | `runvil-speech-backend-whisper` | Whisper decoders, the Silero detector, per-role decode profiles, prompts, and the interim guard |
| `crates-speech/runvil-speech-whisper-ffi/` | `runvil-speech-whisper-ffi` | The runtime-loaded whisper.cpp C ABI, and the only `unsafe` code in the subsystem |

The local service uses the backend-neutral `runvil-speech-engine` and the Whisper backend. Only the backend depends directly on `runvil-speech-whisper-ffi`. The worker and queue logic runs under Miri without loading native libraries.

## One take

```mermaid
flowchart LR
  append[Append PCM16] --> resample[Resample 16 kHz]
  resample --> detect[Silero speech]
  detect --> segment[Segmenter]
  segment -->|"every interval"| interim[Interim decode]
  interim --> agree[Agreement]
  segment -->|"closed range"| finalDecode[Final decode]
  agree --> publish[Publish events]
  finalDecode --> publish
```

1. The client appends 24 kHz PCM16 as Base64 to `AudioBuffer` (`crates-speech/runvil-speech/src/audio.rs`). `Resampler24To16` low-pass filters it to 16 kHz with a polyphase FIR. Each `n` input samples yield exactly `ceil(2n / 3)` output samples, and the audio runs 1 ms behind its timeline.
2. `Segmenter` (`crates-speech/runvil-speech/src/segment.rs`) classifies every 32 ms chunk with the take's `SpeechDetector`, which is Silero in production (`crates-speech/runvil-speech-backend-whisper/src/silero.rs`). The endpoint rules (`crates-speech/runvil-speech/src/segment/endpoint.rs`) close a segment after 2 s of silence, or after 0.2 s when the latest accepted interim text ends a sentence or the speech run was shorter than 1 s. Continuous speech is cut into forced strides of 10.016 s, at the longest late pause when there is one, and each forced window overlaps its predecessor by 8 s.
3. Every interval tick, 500 ms by default, the session decodes the window that ends at the speech tail with the interim model, and skips a window that holds no new speech. If a decoder still owns audio or the buffer holds audio before the caption window, the session skips captions that would use more than half the remaining PCM budget. This leaves space for live input during decoding. `WholeWindowState` (`crates-speech/runvil-speech/src/take/window.rs`) folds each hypothesis into agreed and tentative text.
4. Closed ranges go to the take's `FinalPipeline` (`crates-speech/runvil-speech/src/take/finalization.rs`) for decoding with the final model. Natural segments use settled transcript history when no forced window is pending. Forced windows start without transcript history, including the first stride after a natural close. `TakeState` (`crates-speech/runvil-speech/src/take/state.rs`) applies the outcomes in audio order.
5. The session publishes hypothesis snapshots or standard deltas (`crates-speech/runvil-speech/src/realtime/session/route.rs`), and a commit produces the completed transcript.

### Silero lifetime

The [runtime](runvil-speech/src/generation-silero.rs) preloads one Silero detector per available live session before starting the Whisper workers. This uses more memory at idle, but a new take can start while another session decodes audio. Loading a detector during capture would require exclusive access to ggml's process-wide logging state.

Each take borrows a detector exclusively and resets its recurrent state and speech thresholds before classifying audio. Commit, clear and disconnect release the detector as soon as capture ends. Pending final decodes only need the recorded decisions and audio.

## Transcript states

A hypothesis snapshot shows `finalized + agreed + tentative`. These states feed it:

| State | Lives in | Meaning and invariant |
|---|---|---|
| Finalized text | `FinalizedState.text`, `crates-speech/runvil-speech/src/take/state.rs` | The settled transcript through `samples`. It only grows, by final outcomes in audio order or by accepted interim text that stands in for a range the final pass skipped. |
| Decoded text | `FinalizedState.decoded_text` | Only final decodes contribute to this history. Natural segments can reuse its punctuation and style once all earlier windows have settled. |
| Agreed text | `Agreement`, `crates-speech/runvil-speech/src/take/window/evidence.rs` | A word is agreed once it holds at the same position in at least 2 hypotheses whose audio ends are at least 0.5 s apart. Agreed text never shrinks: a hypothesis that disputes it replaces only the tentative text after it. A last word that ends in punctuation waits for a later hypothesis to continue past it. |
| Tentative text | `InterimSnapshot.tentative`, `crates-speech/runvil-speech/src/take/interim.rs` | The rest of the active hypothesis after its agreed text. It can change on every tick. |
| Accepted hypotheses | `WholeWindowState.pending`, `crates-speech/runvil-speech/src/take/window.rs` | Earlier hypotheses the window accepted and still renders, shown agreed, ahead of the active one. At most 2048 are retained. |
| Pending forced text | `FinalizedState.pending_forced` | A forced window's final text, shown but not yet authoritative. When the successor window arrives, the pending text before the overlap becomes finalized and the successor becomes pending. Pending text never enters a final decode's prompt. |
| Anchored suffix | `FinalizedState.anchored`, `crates-speech/runvil-speech/src/take/live_prefix.rs` | Up to 5 displayed words after a natural final's last word, kept live when the 2 displayed tokens before them equal the final's last tokens, and dropped when they only repeat the final. It lives until the next final outcome and seeds the next window's agreement once (`seeded_through`). |
| Held closed ranges | `TakeState.held`, `crates-speech/runvil-speech/src/take/finalization/retry.rs` | Closed ranges that wait in audio order, with their PCM resident, for a final queue slot. When new audio would exceed the retained PCM cap, the oldest one is released and its accepted interim text becomes final. |

## Interim and final passes

| | Interim | Final |
|---|---|---|
| Recommended model | `base.en` | `small.en` |
| Runs | Every interval tick | When a segment closes or a stride is forced, and at commit |
| Profile (`crates-speech/runvil-speech-backend-whisper/src/profile.rs`) | One segment, no temperature fallback, an encoder context fit to the window, 4 tokens per window second, token timestamps | Whisper's defaults with multiple segments |
| Prompt (`crates-speech/runvil-speech-backend-whisper/src/prompt.rs`) | The glossary alone | Glossary alone for forced windows. Natural segments also receive decoded history unless a forced window is pending. |
| Guard (`crates-speech/runvil-speech-backend-whisper/src/guard.rs`) | Drops a pass that is likely silent and low in confidence, and collapses 4 or more copies of a word or phrase | None |

The glossary lists the `[stt] vocabulary` first, then the comma-separated terms of the client's prompt - a Realtime session's transcription prompt or a batch request's `prompt` field (`crates-speech/runvil-speech/src/guidance.rs`). A glossary trimmed to fit the prompt budget drops the client's trailing terms first.

A prompt can cause Whisper to return just one or two words for an entire stride. Speech before the eight-second overlap exists only in that stride. If a forced window with a glossary produces at most two words, the worker retries once without the prompt on the same audio. It uses the retry only if it contains more than two words. This rule excludes natural pauses and short replies.

At commit, if the last stride ended during a pause and no speech followed, the session keeps the existing transcript without decoding the overlap again. It still uses overlap when the cut fell on speech and the tail could contain the end of a word.

Both passes decode English only (`crates-speech/runvil-speech-backend-whisper/src/model.rs`), and the batch endpoint rejects any other `language`.

## Workers and backpressure

- `SttEngine` (`crates-speech/runvil-speech-engine/src/engine.rs`) runs one OS thread per role, `stt-interim` and an optional `stt-final` (`crates-speech/runvil-speech-engine/src/worker.rs`).
- Each worker's queue holds 8 jobs. A full queue fails the request with `TranscribeError::Overloaded` instead of blocking, and the session skips that interim tick and sends the same window again later.
- Each take keeps up to 4 closed segments in its final pipeline. Further closed ranges wait in the held queue.
- Dropping a request's reply skips its decode, and a request's cancellation flag aborts whisper during a pass. Shutdown closes the queue and joins the thread.
- A take retains at most 30 s of PCM (`crates-speech/runvil-speech/src/take/pcm.rs`), and the budget counts allocated capacity once. An append reserves only the buffer's growth, or its own capacity when it becomes the buffer, and spare capacity the buffer already holds is not charged again. When splitting off a final window would leave more than half a second of spare capacity in the original allocation, the buffer shrinks it and releases the freed capacity. A rejected append reports the retained and requested durations against the 30 s limit.

## Testing

On Linux x86-64, run `cargo xtask speech cpu smoke` for the managed CPU checks. The task seeds a private asset store from the pinned archive. Hosted Linux runs the smoke checks with `RUNVIL_WHISPER_DISABLE_AVX512=1` to exercise AVX2 and uses automatic dispatch for `cargo xtask speech managed`. Use `replay` to capture and replay JFK or `accuracy` for the six long recordings. Replace `cpu` with `cuda` for the CUDA package. The task verifies downloads in `target/native-fixtures`. Long speech requires hardware fast enough for real-time inference within the 30-second audio budget.

- Replay: `crates-speech/runvil-speech/tests/it/replay.rs` replays the scripted and natively captured takes in `crates-speech/runvil-speech/tests/fixtures/replay/` against golden snapshots, `metrics.json`, and the thresholds in `baseline.json`. `RUNVIL_REPLAY_UPDATE=1` rewrites the snapshots and metrics, and adds baseline sections only for new fixtures. A native fixture is never edited by hand; a new capture gets a new name.
- Metrics: UPWR counts displayed words that a later update revises, per completed word. UPSR is the share of updates that revise anything. Partial latency and commit lag are regression proxies, not measured recognition latency: a word's audio end is estimated by spreading a final's words evenly, and a word counts only once it shows correctly at its position.
- Hour simulation: `realtime_forced_windows::hour` runs one take through an hour of fixture audio whose levels encode time, and checks every decoded window bit for bit against the production resampler's output.
- Native tests are `#[ignore]`d. They read `RUNVIL_WHISPER_LIBRARY`, `RUNVIL_WHISPER_MODEL`, the optional `RUNVIL_WHISPER_FINAL_MODEL`, `RUNVIL_WHISPER_AUDIO` with its `<stem>-lines.json` beside it, `RUNVIL_SILERO_MODEL`, `RUNVIL_NOISE_CLIPS`, and, on the gateway path, `RUNVIL_WHISPER_BACKEND`. Run them one at a time, with `--run-ignored only --test-threads 1` under nextest or `-- --ignored --test-threads=1` under `cargo test`.
- Hosted Linux runs `cargo xtask speech cpu controlled` on every CI run. It replays clip `4077-13751-0018` twice, once without guidance and once with the glossary term “Runvil”. At 5.5 seconds a scripted caption ends in a period during the pause that exposed the omission. The test waits for each final before continuing, so the result does not depend on real-time caption scheduling. Silero detects speech and `small.en` decodes the natural segment and two forced windows on CPU. Both transcripts must contain “driven beaten and killed with a” and “shall read” exactly once after normalization, pass the five-word check below and finish without another decode for trailing silence.
- Long speech: `realtime_long_speech` (`crates-speech/runvil-speech/tests/it/long_speech.rs`) streams six LibriSpeech test-clean clips (CC BY 4.0) through a production Realtime session as 100 ms appends, each followed by a 100 ms sleep on the wall clock, and fails when a completed transcript lacks five or more consecutive reference words. It uses the same Silero and Whisper service as the short live test in `crates-speech/runvil-speech/tests/it/local_session.rs`. The test requires `RUNVIL_LONG_SPEECH_CLIPS` to name the directory with `clips.json` and all six 16 kHz mono WAV files. Set `RUNVIL_WHISPER_LIBRARY` and `RUNVIL_SILERO_MODEL` to the native library and the Silero model. Run `cargo test --locked -p runvil-speech --test it long_speech::realtime_long_speech -- --exact --ignored --nocapture` with `RUNVIL_WHISPER_MODEL` at `ggml-base.en.bin` for captions and `RUNVIL_WHISPER_FINAL_MODEL` at `ggml-small.en.bin` for finals. The clips are `260-123288-0015`, `8224-274381-0005`, `4077-13751-0018`, `5105-28233-0007`, `2300-131720-0028` and `3575-170457-0046`, packed as release asset `stt-long-speech-1.zip` on `cppalliance/runvil` with SHA256 `C8BB0618630D5FA76026F2B6CEC5EC3A0227DC12F710FB0BF01D12FDF1ED3FC7`.
- [The managed CPU test](README.md#run-on-the-cpu) runs on hosted Linux, Windows and macOS in `.github/workflows/speech.yml`. It selects the platform package and disables GPU inference for both `base.en` and `small.en`. The JFK recording checks live captions, final transcription and the transition to silence. Hosted Linux also checks cancellation with `tiny.en`.
- The workflow runs the `miri_` tests of `runvil-speech-engine` and `runvil-speech` under Miri. The optional self-hosted Windows CUDA suite covers the backend, Silero, timing, warm-up, prompt budgets, native bindings and speech integration. Its long-speech step uses the recommended model pair and six reference recordings to check for dropped words.

### Checking for races

The [workspace tasks](../crates/build-xtask/src/speech.rs) run the same checks locally and in CI. Install the pinned nightly once. The native sanitizer task requires Linux x86-64 with Clang, CMake, Ninja, binutils, curl, tar and GNU coreutils.

```sh
rustup toolchain install nightly-2026-09-05 --profile minimal --component rust-src,miri
cargo xtask miri
cargo xtask tsan
```

- `miri` checks Rust ownership and bounded queues in both crates. It repeats the admission and shutdown test with eight [scheduler seeds](https://github.com/rust-lang/miri#testing-multiple-different-executions).
- `tsan` checks engine workers, admission, initial publication and shutdown. It also runs the shared-library probes and races two Whisper decoders against a Silero detector. Each native test runs in its own process because b4938 installs a process-wide C++ terminate handler when ggml loads.
- `cargo test --locked -p runvil-speech --example dictate` interrupts an FFmpeg pipe read between sample bytes and checks clean and truncated EOF with an in-memory pipe.

[ThreadSanitizer](https://doc.rust-lang.org/unstable-book/compiler-flags/sanitizer.html#threadsanitizer) needs to observe synchronization on both sides of the FFI boundary. The task verifies the b4938 source archive, builds whisper.cpp and its bundled ggml with Clang's `-fsanitize=thread`, and checks for instrumented reads and writes in all four shared libraries. It disables OpenMP to exercise ggml's own CPU threads. Rust's nightly compiler instruments the test binaries and rebuilds the standard library under `target/tsan/rust`. The test executable supplies the sanitizer runtime to the dynamically loaded libraries. A race report fails the task.

To reproduce a specific Miri seed, substitute its number for `N` below.

```sh
MIRIFLAGS="-Zmiri-seed=N" cargo +nightly-2026-09-05 miri test --locked \
  -p runvil-speech --features test-fixtures --lib miri_job_admission_racing_shutdown
```
