---
name: Core Speech and Dictation
overview: Prove Core’s batch and live speech APIs as a standalone Rust library, then restore the mic and live dictation in Workshop’s refactored chat UI. Gateway stays read-only.
todos:
  - id: contract
    content: Freeze the existing fixtures and inventory replay, scheduling, lifecycle and editor tests.
    status: completed
  - id: public-api
    content: Define the standalone Rust API, ownership rules and dependency checks.
    status: completed
  - id: workers
    content: Extract decoder workers, the Whisper backend and the native library boundary.
    status: completed
  - id: assets
    content: Port verified runtime and model provisioning with progress, cancellation and retry.
    status: completed
  - id: speech
    content: Extract batch transcription and the complete live session driver, including timing and finalization.
    status: completed
  - id: core-parity
    content: Prove standalone consumption, behavioral parity and native decoding before integrating Workshop.
    status: in_progress
  - id: composer
    content: Connect Workshop to Core and restore first-use preparation, mic controls and live editing.
    status: pending
  - id: verify
    content: Test recorded audio through the real socket and editor, then verify packaged Workshop with a physical microphone.
    status: pending
isProject: false
---

# Move speech to Core and restore Workshop dictation

**Scope:** Change Core and Workshop only. Use Gateway’s current speech code, fixtures and release metadata as read-only references. Audio stays outside the Engine, Harness and chat protocol. Workshop submits ordinary draft text only when the user sends it.

**Sequence:** Steps 3 and 4 can run in parallel after the API is settled. Step 5 can use scripted workers while provisioning proceeds. Step 6 brings both paths together. Workshop UI work against fixtures can proceed after step 2; integration with Core waits for step 6.

## 1. Freeze behavior and inventory tests

- Record the source revisions. Copy the [replay inputs and golden snapshots](runvil-gateway/crates/gateway/stt/api/tests/fixtures/replay/), audio fixtures and scripted decoders unchanged. Map batch, [session lifecycle](runvil-gateway/crates/gateway/stt/api/tests/it/realtime_session/), [scheduling](runvil-gateway/crates/gateway/stt/api/src/realtime/session/route-tests-interim.rs), long-window and Workshop editor tests to their destinations.
- Separate the recognition contract from [Workshop’s wire format](runvil-workshop/crates/workshop/ui/src/services/realtime-event-decoder.ts) and [editor policy](runvil-workshop/crates/workshop/ui/src/parts/take/take-registry-events.ts). Preserve the original expected results throughout extraction.

## 2. Define the standalone Rust API

- Register `crates-speech/*` in [Core’s workspace](runvil-core/Cargo.toml). Expose `runvil-speech` as the sole application dependency. Enforce independence from the Engine, Harness, Client and Gateway in [product checks](runvil-core/crates/build-xtask/src/product.rs). Keep HTTP, WebSockets, microphone capture and rendering in applications.
- Specify runtime preparation, progress, cancellation, retry and shutdown. A prepared runtime shares warm workers across independent sessions. Define batch input as a complete 16 kHz mono WAV and live input as 24 kHz mono PCM16 chunks.
- Define append, commit, clear, backpressure and failure semantics. Each live snapshot identifies its take, revision and audio span, with `transcript = finalized + agreed + tentative`. Preserve the full tentative suffix. A committed take retains its identity through completion or failure, even when another finishes first.

## 3. Extract decoding workers and Whisper

- Port [the decoder crates](runvil-gateway/crates/gateway/stt/) into `speech-engine`, `speech-whisper` and `speech-whisper-ffi`. Preserve worker-owned interim and final decoders, per-take Silero detection, and capacity accounting until canceled work actually exits.
- Replace Gateway progress and configuration dependencies with the step 2 contract. Restrict new unsafe code to [the FFI boundary](runvil-core/crates/build-xtask/src/unsafe_allowlist.rs).

## 4. Extract asset provisioning

- Port [installation](runvil-gateway/crates/gateway/local/src/artifacts.rs) and [model pins](runvil-gateway/crates/gateway/config/src/config/stt.rs) into `speech-assets`. Preserve platform selection, CPU fallback, verified downloads, locking, staged installation and recovery in a shared versioned cache. Prepare base.en, small.en and Silero on demand.
- Reuse the [existing Whisper release](https://github.com/cppalliance/runvil-gateway/releases/tag/whisper-lib-b4938) for this integration. All seven published archive digests match the pins. Verify downloaded bytes before loading. Defer future build and release ownership until Workshop proves the port.

## 5. Extract batch and live transcription

- Port [batch normalization and guidance](runvil-gateway/crates/gateway/stt/api/src/batch.rs). Extract the production scheduler from [the socket loop](runvil-gateway/crates/gateway/stt/api/src/realtime/route.rs) with resampling, segmentation, rolling agreement, overlap reconciliation, bounded queues and finalization.
- Preserve ready interim delivery, commit acknowledgment, pending updates and terminal results. Keep timed work advancing during pauses, independently of incoming audio.

## 6. Prove Core before integration

- Run the frozen [replays](runvil-gateway/crates/gateway/stt/api/tests/it/replay.rs) against the Rust API. Compare every revision, audio span, text region and final transcript. Separately exercise the production scheduler: missed ticks, overload retry, cancellation, clear, stale results, reverse-order completions and hour-long streams. Replay drives ticks directly and cannot prove timing behavior.
- Build standalone batch and live examples using only the facade. Verify clean installation, interrupted download recovery, corrupt-cache repair, offline restart and native decoding of a known WAV. Run Core’s structural, lint, documentation and test gates before advancing Workshop’s pin.

## 7. Restore Workshop dictation

- Add `runvil-speech` to [Workshop’s allowlist](runvil-workshop/crates/build-xtask/src/harness_pin.rs). Advance all [Core pins](runvil-workshop/Cargo.toml) to one fetchable tested revision and refresh the lockfile. Keep local overrides out of the shipped manifests.
- Register one lazy runtime in [workshop-server](runvil-workshop/crates/workshop/server/src/app.rs). Serve `/v1/realtime` locally with same-origin checks, isolated sessions, hypothesis negotiation and the existing item and error events. Release session work on disposal and drain workers at shutdown.
- Replace [eager connection](runvil-workshop/crates/workshop/ui/src/services/realtime-transcription.ts) and [press-again behavior](runvil-workshop/crates/workshop/ui/src/parts/stt/realtime-stt.ts) with one pending mic request. Report preparation progress through [Workshop status](runvil-workshop/crates/workshop/status/src/lib.rs), separate from transcription. Start capture only after readiness and a fresh ownership check. Cancel, disposal or supersession invalidates pending intent. Support retry and keep typed chat available throughout.
- Restore [capture and indicators](runvil-workshop/crates/workshop/ui/src/main.ts), [chat integration](runvil-workshop/crates/workshop/ui/src/parts/agent/agent-session-view.ts), [composer controls](runvil-workshop/crates/workshop/ui/src/parts/chatbox/chat-box.ts) and [desktop permissions](runvil-workshop/crates/workshop/desktop/src/) around the refactored chat. Preserve click-to-toggle, Ctrl/Cmd+Shift+Space, Send/Stop, the LED and meter, selection replacement, one-word holdback, muted tentative text, accessibility announcements and single-step undo. Stop flushes audio. Enter submits visible text once and protects the next draft from late results.

## 8. Verify the complete application

- Reactivate [dictation](runvil-workshop/crates/workshop/ui/test/agent-stt.mjs) and [boot](runvil-workshop/crates/workshop/ui/test/agent-stt-boot.mjs) tests. Cover idle startup, first-use cancellation, retry, denied permission, panel contention, connection loss and typed chat.
- Add a separate deterministic test using recorded PCM, the real Workshop socket, Core with scripted decoders, actual serialization and the real editor. Assert intermediate styling, corrections, final text, undo and submission. The existing boot suite substitutes a fake socket.
- Run Workshop’s Rust and UI verification gates. With Gateway stopped, test packaged Workshop from a clean cache with a physical mic, then restart offline and repeat dictation. Report untested platforms explicitly.

**Confidence: high** on the extraction boundaries and editor reuse, based on the existing code and fixtures. **Confidence: medium** on native packaging until the clean-install test passes.