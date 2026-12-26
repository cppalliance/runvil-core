# Speech recognition

Applications use `runvil-speech` for complete recordings and live dictation. The library owns the decoder workers, audio windows and per-take recognition state. Applications own capture, networking, editing and display.

## Application contract

Prepare `Speech` once per process. `Speech::prepare` takes a cache directory, a progress callback and a cancellation token. Retry by preparing again. After preparation, `transcribe` decodes a complete 16 kHz mono WAV with an optional prompt. `listen` opens an independent live session with a prompt. Both reuse the same workers.

Append 24 kHz mono PCM16 samples to the live session. Consume its events while recording and during pauses. A hypothesis identifies the take and revision, gives the start and end of its audio window in milliseconds, and splits the exact displayed text into `finalized`, `agreed` and `tentative`. Agreement protects a prefix during interim revisions. Use the completed transcript as authoritative.

Commit after flushing capture. The next take may start before the last result arrives. Match results by take, since completions can arrive in a different order. Clear discards only uncommitted input. Capacity errors let a caller stop capture and finalize accepted audio. Dropping a session cancels its pending work. Shut down the shared runtime after sessions finish to drain the workers.

## Extraction baseline

The reference is `cppalliance/runvil-gateway` at `fa2afc5d72e235d981f716363650212a26c2e7b2`, under `crates/gateway/stt`. The starting Core and Workshop revisions are `e3861dd8c62fe2b45635fbd386c1335609751315` and `3107c85743bb41efae1751b27dba9f1bfd83cb47`.

- Keep the input audio and snapshot files under `runvil-speech/tests/fixtures` byte-identical to `api/tests/fixtures/audio` and `api/tests/fixtures/replay`. Replay checks the whole sequence, including agreement, punctuation, overlap and final text.
- Worker tests exercise the scripted decoder, queue pressure, cancellation and shutdown independently of model files. Backend tests cover the Whisper ABI and Silero.
- Session tests cover scheduling, missed ticks, long streams, stale results, clear, commit ordering and out-of-order completion. Replay alone bypasses the live timer.
- Workshop tests own the wire fixtures, microphone, multi-panel lifetime, editor styling, undo and submission. The library publishes the entire tentative suffix.
