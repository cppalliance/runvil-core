# File-by-file synopsis

Start with the [caller example and check commands](README.md). The Engine
publishes the API in `runvil-engine`. The verified implementations live in
all seven supporting crates. Each section below follows the corresponding source
directory. **Extracted** means Lean checked an adapted Rust definition.
**Model** means a handwritten specification. An **adapter** is part of the
trusted translation. Tests supply evidence for the examples they run.

## Rust entry points and tests

| File | What it does and what the evidence covers |
| --- | --- |
| [lib.rs](../crates-engine/runvil-engine/src/lib.rs) | Publishes the caller contract for effects, withdrawals and completion. Re-exports the run types from the runtime. |
| [exchange.rs](../crates/runvil-types/src/inference/exchange.rs) | Provides both the existing vector and a borrowed client-call iterator. Result exchange uses the iterator. |
| [message.rs](../crates/runvil-types/src/message.rs) | Projects tool calls from message blocks in order, ignoring other block kinds. |
| [exchange-tests-reply.rs](../crates/runvil-types/src/inference/exchange-tests-reply.rs) | Checks borrowed call identity and order across messages, including a provider-only response. |
| [public-api.txt](../crates/runvil-types/public-api.txt) | Records the borrowed iterator in the shared types API. |
| [answer.rs](../crates-engine/runvil-lua/src/protocol/answer.rs) | Names the reason for a task suspension and maps it to a Lua status tag. |
| [request.rs](../crates-engine/runvil-lua/src/protocol/request.rs) | Defines the 21 yielded request variants. The dispatch adapter checks their compiled names and order. |
| [globals.rs](../crates-engine/runvil-lua/src/globals.rs) | Installs arguments after checking their object shape. Diagnostic conversion can itself fail. |
| [vm.rs](../crates-engine/runvil-lua/src/vm.rs) | Injects values, resumes a suspended thread and tears down a VM. Proofs track setup and cleanup calls, excluding Lua internals and panics. |
| [params.rs](../crates-engine/runvil-runtime/src/execute/params.rs) | Collects the caller’s Pack roster once and shares it for the run. |
| [context-tests.rs](../crates-engine/runvil-runtime/src/execute/context-tests.rs) | Checks that even a Pack neither prompt declares retains one roster identity across linked prompts. |
| [bindings.rs](../crates-engine/runvil-lua/src/bindings.rs) | Lets the runtime share a Pack roster while preserving the caller’s owned-map constructor and empty lookups. |
| [section_context.rs](../crates-engine/runvil-runtime/src/execute/section_context.rs) | Installs the section environment. Returns a usable VM after all steps or tears it down on the first ordinary failure. |
| [models_loop.rs](../crates-engine/runvil-lua/src/models_loop.rs) | Builds Lua call records directly from the iterator. |
| [scenario_serial.rs](../crates-engine/runvil-runtime/src/test_support/scenario_serial.rs) | Collects names for scenario recording directly from pending calls. |
| [run.rs](../crates-engine/runvil-runtime/src/execute/run.rs) | Defines the caller-facing run loop and records call names directly from the iterator. All four operations on an existing run are extracted. The proofs cover cancellation, tool-file emission and late input, with separate scheduler projections. The constructor now connects to refusal and premature reply behavior on the first poll. |
| [context.rs](../crates-engine/runvil-runtime/src/execute/context.rs) | Assembles runtime requirements and borrows the shared roster for validation. A source-checked model covers acceptance, with lookup, compatibility and argument outcomes as inputs. |
| [selection.rs](../crates/runvil-types/src/model/selection.rs) | Defines the roles that startup checks. The traversal list is read from compiled Rust. |
| [scheduler.rs](../crates-engine/runvil-runtime/src/execute/scheduler.rs) | Drives scheduling, teardown and completion. `check_start`, `check_version`, `resume`, `apply_answer`, `issue`, `request_file`, `ending` and final error conversion are extracted. `step`, `end` and `teardown` are extracted with callbacks. The compiled chain step supplies branch traces. Lifecycle reporting and the read-only task join were factored out for extraction. |
| [effects.rs](../crates-engine/runvil-runtime/src/execute/scheduler/effects.rs) | Tracks issued effects and the continuations awaiting answers. All eleven production `EffectTable` methods have extracted definitions. `has_awaited` uses an explicit closure so the translator can follow the predicate. A Rust test reads the shared trace. |
| [tasks.rs](../crates-engine/runvil-runtime/src/execute/scheduler/tasks.rs) | Defines task status and outcome storage. Proofs cover read-only status, ownership, wait selection, reply publication, idle transitions, completion, result consumption and the cost of reporting live children. |
| [tasks-chain-end.rs](../crates-engine/runvil-runtime/src/execute/tests/tasks-chain-end.rs) | Verifies that a failed owner still abandons both running children with the original failure reason. |
| [admission.rs](../crates-engine/runvil-runtime/src/execute/scheduler/admission.rs) | Plans resumptions and new tasks under ancestor limits. Slot operations, spawn enqueue, membership and tree lookups are extracted. The walk, planning scan and record transfers use models. |
| [parallel_tool_calls-withdrawn.rs](../crates-engine/runvil-runtime/src/execute/tests/parallel_tool_calls-withdrawn.rs) | Extends a cancellation regression test. Answers two of three IDs out of order, checks for an empty pending step, then answers the last and checks the result. |
| [prompt.rs](../crates-engine/runvil-prompt/src/prompt.rs) | Constructs the root prompt and traverses links with a finder and FIFO queue. |
| [args.rs](../crates-engine/runvil-prompt/src/args.rs) | Checks schema keywords, required names and defaults. Compiled recursion covers array and object traversal. Scalar checks remain inputs. |
| [real.rs](../crates-engine/runvil-vfs/src/real.rs) | Checks whether a path can be removed and selects the operation. Parent resolution leaves the last component untouched. |
| [sections.rs](../crates-engine/runvil-prompt/src/sections.rs) | Supplies the label only if Lua needs it. Repeated titles anywhere in the document require the heading line. |
| [fence.rs](../crates-engine/runvil-prompt/src/fence.rs) | Splits prose and Lua blocks. Prose skips label construction. A Lua section requests a single shared diagnostic label. |
| [section_fences.rs](../crates-engine/runvil-prompt/src/tests/section_fences.rs) | Fails if a prose section requests its label and keeps the malformed-fence regression. |
| [selector.rs](../crates-engine/runvil-markdown/src/selector.rs) | Converts a signed match number to a zero-based position. Checks signed selection, ambiguity and diagnostic call counts. |
| [traits.rs](../crates-engine/runvil-vfs/src/traits.rs) | Defines `copy_range`, used by the default range reader. The proof covers byte selection after data is available. |
| [memory.rs](../crates-engine/runvil-vfs/src/memory.rs) | The memory backend calls `copy_range`. The extracted copy path checks the destination before cloning. Validation and map internals remain assumptions. |
| [memory-tests.rs](../crates-engine/runvil-vfs/src/memory-tests.rs) | Checks source-error precedence, directory and file-ancestor refusals, self-copy and unchanged contents. |
| [inbox.rs](../crates-engine/runvil-runtime/src/execute/scheduler/inbox.rs) | Stores per-task messages. Queue proofs cover consumption, restoration, teardown and reuse of the staged buffer when creating a main queue. Event delivery, batch application and receive dispatch are checked through their callback handoffs. Wake admission is checked separately. Delivery now checks reader, chat and queue priority through `deliver_to`. |
| [cancel.rs](../crates-engine/runvil-engine-types/src/cancel.rs) | Creates child handles and polls ancestor flags. Waiter registration uses a mutex history model. Actual scheduling and external wake completion remain open. |
| [tools.rs](../crates-engine/runvil-engine-types/src/tools.rs) | Catalog construction, lookup and tool-call origins. Wire decoding starts after deserialization. |
| [context.rs](../crates-engine/runvil-plugin/src/context.rs) | Accepts a model descriptor only for a model caller with a compatible name. Server identity and call authorization are separate. |
| [metrics.rs](../crates-engine/runvil-engine-types/src/metrics.rs) | Constructs a tool-call report entry, preserving its original ID, alias and arguments and attaching optional identity and vendor. |
| [emitter.rs](../crates-engine/runvil-engine-types/src/emitter.rs) | Assigns a per-task sequence to each event and effect. Library reports defer the path copy until publication. Thinking reports accept owned or borrowed strings. Rust tests check reasoning, tool batch and nested JSON buffer identity. The extracted guard closes the shared sink at exhaustion. Publication releases the lock before requesting cancellation. A Rust test drains the failure and checks old and new handles remain closed. |
| [ids.rs](../crates-engine/runvil-engine-types/src/ids.rs) | Defines task paths and provenance. Checks creation, ordering and the number of parent components copied along a task path. |
| [scope.rs](../crates-engine/runvil-vfs/src/handle/scope.rs) | Ends access and checks the lifetime of retained scope identities. |
| [path.rs](../crates-engine/runvil-vfs/src/path.rs) | Splits borrowed input on either separator. Tests check mixed separators, Unicode and exact diagnostics on traversal. |
| [handle.rs](../crates-engine/runvil-vfs/src/handle.rs) | Checks read permission on the source and write permission on the destination. Also defers the origin copy until view acquisition succeeds. |
| [refusals.rs](../crates-engine/runvil-vfs/src/handle/tests/refusals.rs) | Counts origin construction across scope refusal, backend refusal and successful view creation. |
| [claims.rs](../crates-engine/runvil-vfs/src/handle/claims.rs) | Selects a conflict to report from candidate accesses. Also checks copy and rename publication. Candidate discovery and the clock test are inputs. |
| [packs.rs](../crates-engine/runvil-engine-types/src/packs.rs) | Supplies reserved Pack IDs. Shares prelude code and tests source and ID identity, equality and native attachments. |
| [ids.rs](../crates/runvil-types/src/tool/definition/ids.rs) | Supplies Pack ID validation, including the byte alphabet and single-segment requirement. |
| [registry.rs](../crates-engine/runvil-plugin/src/registry.rs) | Registers Packs and reserves their IDs even if setup fails. The proof covers insertion and conflict handling. |
| [walk_budget.rs](../crates-engine/runvil-lua/src/walk_budget.rs) | Limits node count and bytes during conversion of Lua values. The proof covers the supplied charges. |
| [data.rs](../crates-engine/runvil-lua/src/data.rs) | Charges records and text. The proof assumes the recorded size and excludes the rest of the Lua traversal. |
| [compactors.rs](../crates-engine/runvil-lua/src/compactors.rs) | Decides whether a model call fits, merits compaction or must be refused. The estimate and compaction plan are supplied. |
| [frontmatter.rs](../crates-engine/runvil-prompt/src/frontmatter.rs) | Validates the decoded list of linked prompt names and identifies the first invalid entry. |
| [error.rs](../crates/runvil-types/src/error.rs) | Supplies `StampLimitExceeded` and the `Internal` code and standard prose checked by the final-result adapter. |
| [chain.rs](../crates-engine/runvil-runtime/src/execute/scheduler/chain.rs) | Bounds chain creation and maintains walks, call depth, chats and suspended responses. Direct matches and a single-pass reader search expose answer delivery and unread recovery to extraction. |
| [tool_call.rs](../crates-engine/runvil-runtime/src/execute/scheduler/tool_call.rs) | Fills slots in parallel tool batches. The extracted check runs between answer conversion and the batch completion callback. |
| [section_path.rs](../crates-engine/runvil-runtime/src/section_path.rs) | Defines a position in a sibling list. The walk proof includes `SectionIndex::next`. Resolving a user-supplied path is a separate operation. |
| [error-tests.rs](../crates/runvil-types/src/error-tests.rs) | Pins the new code to the run error family. |
| [Cargo.toml](../crates-engine/runvil-engine-types/Cargo.toml) | Makes counter injection available to tests only through the test-support feature. |
| [Cargo.toml](../crates-engine/runvil-runtime/Cargo.toml) | Enables the stamp test helper for runtime tests. |
| [error_value.rs](../crates-engine/runvil-lua/src/error_value.rs) | Classifies the run-fatal stamp failure in the exhaustive Lua error mapping. |
| [error.rs](../crates-engine/runvil-runtime/src/error.rs) | Builds error 706 with the per-task limit in its facts. |
| [context.rs](../crates-engine/runvil-runtime/src/execute/context.rs) | Shares the sink and a private cancellation child with Lua so exhaustion interrupts only this run. |
| [debug_and_counts-infer-rounds.rs](../crates-engine/runvil-runtime/src/execute/tests/debug_and_counts-infer-rounds.rs) | Checks debug capture and output events for explicit empty and nonempty reasoning blocks. |
| [chat.rs](../crates-engine/runvil-runtime/src/execute/scheduler/chat.rs) | Checks for a pending client call without materializing the list. Handles refused stamps before issuing outside work. Transfers assembled reasoning to the thinking event and defers debug metadata and tool-call event construction until emission. |
| [provenance.rs](../crates-engine/runvil-runtime/src/execute/tests/provenance.rs) | Wires the exhaustion suite into the existing provenance tests. |
| [provenance-exhaustion.rs](../crates-engine/runvil-runtime/src/execute/tests/provenance-exhaustion.rs) | Exercises the last usable key, a refused effect and delivery, unread text, outstanding withdrawals, a child log and failure instead of success. |
| [effect_loop.rs](../crates-harness/harness-runner/src/effect_loop.rs) | Commits prior events without inventing an input record when a delivery lacks a stamp. |
| [engine.md](../decisions/engine.md) | Documents the per-task replay limit and shutdown rule. |
| [harness-and-host.md](../decisions/harness-and-host.md) | Explains how unaccepted text is returned. |
| [tasks-and-fanout.md](../decisions/tasks-and-fanout.md) | Documents the exception to per-task terminal reports when emission closes. |
| [language.md](../docs/language.md) | Documents the run-fatal limit for prompt authors. |

## runvil-engine-types

| File | What it does and what the evidence covers |
| --- | --- |
| [replay_limit.rs](Runvil/crates-engine/runvil-engine-types/src/replay_limit.rs) | **Optional Rust regression.** Checks every ordinary key from zero and verifies one failure at the reserved position followed by refusal. Keeps no growing event history. |
| [TaskPaths.lean](Runvil/crates-engine/runvil-engine-types/src/ids/TaskPaths.lean) | **Extracted.** Proves root and child identity, sibling and ancestor ordering, and the exact triangular number of components copied by nested extensions, subject to size bounds. |
| [extract_task_paths.py](Runvil/crates-engine/runvil-engine-types/src/ids/extract_task_paths.py) | **Adapter.** Extracts constructors and comparisons. Counts reserved slots, prefix copies and pushes. Assumes lexicographic comparison and successful allocation. |
| [Waiters.lean](Runvil/crates-engine/runvil-engine-types/src/cancel/Waiters.lean) | **Mixed.** A racing cancel gives a ready poll or detaches the registered waker, assuming fresh keys and coherent mutex handoff. Counts one handle clone and one registration per level. Proves the key period and displacement on reuse. |
| [extract_waiters.py](Runvil/crates-engine/runvil-engine-types/src/cancel/extract_waiters.py) | **Adapter.** Extracts the constructor and clone. Checks register, poll, drain, cancellation and drop bodies for changes. Uses per-node histories with no intervening drop or re-poll of the same waiter. |
| [Catalog.lean](Runvil/crates-engine/runvil-engine-types/src/tools/Catalog.lean) | **Extracted.** Catalog construction accepts distinct tool IDs. Successful lookup returns an original entry, preserving the input order in listings. |
| [extract_catalog.py](Runvil/crates-engine/runvil-engine-types/src/tools/extract_catalog.py) | **Adapter.** Extracts the constructor loop, listing and lookup. Checks the borrowed predicate against source and assumes canonical IDs. |
| [Origin.lean](Runvil/crates-engine/runvil-engine-types/src/tools/Origin.lean) | **Mixed.** Script origins reject model names. Accepted origins preserve decoded fields. |
| [extract_origin.py](Runvil/crates-engine/runvil-engine-types/src/tools/extract_origin.py) | **Adapter.** Extracts origin builders and getters. Checks the post-deserialization branch for changes. |
| [Propagation.lean](Runvil/crates-engine/runvil-engine-types/src/cancel/Propagation.lean) | **Extracted with a visibility model.** A child inherits its parent’s cancellation. Canceling a child leaves the parent poll unchanged. A positive ordered poll stays positive with no more loads, assuming coherent reads. |
| [extract_propagation.py](Runvil/crates-engine/runvil-engine-types/src/cancel/extract_propagation.py) | **Adapter.** Extracts child creation and the acquire-load loop. Models visible flag values by identity. No simultaneous snapshot or eventual visibility is assumed. |
| [Emitter.lean](Runvil/crates-engine/runvil-engine-types/src/Emitter.lean) | **Extracted.** Other tasks cannot change a task’s next replay key. From empty counters its number is the count of earlier stamps for that task, capped at `u32::MAX`. Two keys repeat precisely when the task matches and the earlier key already saturated. This describes the raw counter. The extracted guard controls which keys can leave the sink. |
| [ToolCalls.lean](Runvil/crates-engine/runvil-engine-types/src/emitter/ToolCalls.lean) | **Extracted composition.** One owned event batch in call order, with one JSON argument clone per occurrence. A refused stamp never invokes the builder. |
| [extract_tool_calls.py](Runvil/crates-engine/runvil-engine-types/src/emitter/extract_tool_calls.py) | **Adapter.** Extracts the emitter, callback and event constructors. Checks the Rust chat builder against source. Assumes correct binding lookup and a returning builder that does not reenter the sink. |
| [Thinking.lean](Runvil/crates-engine/runvil-engine-types/src/emitter/Thinking.lean) | **Extracted.** An owned thinking string reaches the event unchanged with copies of just the section and model. A refused report skips the payload. |
| [extract_thinking.py](Runvil/crates-engine/runvil-engine-types/src/emitter/extract_thinking.py) | **Adapter.** Extracts the builder with owned String conversion. Checks the surrounding Rust emitter and reporting methods against source. |
| [LibraryLoad.lean](Runvil/crates-engine/runvil-engine-types/src/emitter/LibraryLoad.lean) | **Extracted with a sink model.** Every accepted phase copies the section and library once. At exhaustion only the failure header is copied. Closure leaves the copy trace unchanged. |
| [extract_library_load.py](Runvil/crates-engine/runvil-engine-types/src/emitter/extract_library_load.py) | **Adapter.** Extracts library reporting, emit and both callbacks. Checks the sink record path against Rust and counts explicit string bytes up to unlock. |
| [library_alloc.rs](Runvil/crates-engine/runvil-engine-types/src/emitter/library_alloc.rs) | **Standalone Rust regression.** Counts path-sized allocator requests in a debug build. Checks the accepted, first refused and closed cases. |
| [Record.lean](Runvil/crates-engine/runvil-engine-types/src/emitter/Record.lean) | **Extracted.** Proves exactly when a publisher runs, which key reaches the scheduler, and that the terminal failure enters the queue before explicit release and cancellation. Closed sinks do no publisher work. |
| [extract_record.py](Runvil/crates-engine/runvil-engine-types/src/emitter/extract_record.py) | **Adapter.** Uses the actual grant, identity callback and explicit drop. Observes actions under normal mutex and callback semantics. Implicit drops and the implementation of cancellation are outside the trace. |
| [Prelude.lean](Runvil/crates-engine/runvil-engine-types/src/packs/Prelude.lean) | **Compiled projection and model.** Construction moves owned input to one code block. Every selected prelude retains it, preserving declaration and input order without copying Pack ID or Lua bytes. |
| [extract_prelude.py](Runvil/crates-engine/runvil-engine-types/src/packs/extract_prelude.py) | **Adapter.** Checks the compiled constructor, getters and clone. Source-checks the modeled selection loop. Assumes Arc semantics. Excludes borrowed conversions, collection storage and Lua compilation. |
| [Limit.lean](Runvil/crates-engine/runvil-engine-types/src/emitter/Limit.lean) | **Extracted with a model link.** Proves `Stamps::grant` implements the exact limit for all finite task orders. The complete trace has unique keys, one root failure at exhaustion and no subsequent output, including attempts from other tasks. |
| [extract_emitter.py](Runvil/crates-engine/runvil-engine-types/src/extract_emitter.py) | **Adapter.** Extracts `Stamps::grant`, `next_provenance`, the provenance constructor and task path clones, with standard map operations and saturating addition. |

## runvil-runtime

### execute

| File | What it does and what the evidence covers |
| --- | --- |
| [Roster.lean](Runvil/crates-engine/runvil-runtime/src/execute/context/Roster.lean) | **Compiled projection.** The main and linked prompts check the caller’s map and each take one reference to the same allocation. An absent roster acquires no references and stays distinct from a supplied empty one. |
| [extract_roster.py](Runvil/crates-engine/runvil-runtime/src/execute/context/extract_roster.py) | **Adapter.** Checks the collection, validation borrow and storage of the optional Arc across RunParams, PromptState and ToolSet. Trusts Arc identity and collection semantics. |
| [Requirements.lean](Runvil/crates-engine/runvil-runtime/src/execute/context/Requirements.lean) | **Model with extracted inputs.** Startup acceptance combines versions, argument parsing, Pack availability, reserved IDs and role fallback including playback. The maximum context request summarizes all prompts for a role. |
| [extract_requirements.py](Runvil/crates-engine/runvil-runtime/src/execute/context/extract_requirements.py) | **Adapter.** Reads the role list from Charon and checks fingerprints of the reviewed Rust gate bodies. The gate bodies remain manually modeled. |
| [SetupVm.lean](Runvil/crates-engine/runvil-runtime/src/execute/section_context/SetupVm.lean) | **Compiled control flow.** A constructed VM is handed off only after every applicable setup stage. A first error stops setup and triggers teardown. Non-object args fail before later installation. |
| [extract_setup_vm.py](Runvil/crates-engine/runvil-runtime/src/execute/section_context/extract_setup_vm.py) | **Adapter.** Follows Charon paths for setup, injection, argument checks and teardown. Tracks normal returns and bridged errors, excluding unwinding and event acceptance. |
| [Construct.lean](Runvil/crates-engine/runvil-runtime/src/execute/Construct.lean) | **Extracted.** Construction initializes the empty scheduler. A refused start completes on the first step with cancellation taking precedence. A premature reply produces an internal error and the next poll completes. |
| [extract_construct.py](Runvil/crates-engine/runvil-runtime/src/execute/extract_construct.py) | **Adapter.** Follows Run construction through scheduler and arena defaults. Takes root context creation as input. Assumes empty inbox delivery is inert. |
| [Run.lean](Runvil/crates-engine/runvil-runtime/src/execute/Run.lean) | **Extracted.** Connects public steps and replies to cancellation. Also proves that a request on an open tool call appears with the correct access and continuation on an otherwise idle pass. Late input at the limit retains the text without cloning it. |
| [extract_run.py](Runvil/crates-engine/runvil-runtime/src/execute/extract_run.py) | **Adapter.** Preserves all four public scheduler calls, representing the owning box by its contents. Delivery uses a stateful callback. |

### execute/scheduler

| File | What it does and what the evidence covers |
| --- | --- |
| [ToolCall.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/ToolCall.lean) | **Extracted portion.** Only an open slot in the target batch can change. An invalid or duplicate slot leaves the scheduler unchanged. An existing answer in any batch survives every fill up to the completion callback. |
| [extract_tool_call.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_tool_call.py) | **Adapter.** Isolates the slot update after answer conversion. Takes the converted value and a valid chain as inputs. Models indexing and mutable writeback, stopping at `answer_full_batch`. |
| [Start.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Start.lean) | **Extracted.** Startup succeeds exactly when the root and every linked value declare version zero and there is no refusal. The first invalid declaration wins. Valid versions preserve the original refusal. |
| [extract_start.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_start.py) | **Adapter.** Extracts `check_start`, its loop and `check_version` together. Models map values as an ordered list and diagnostics as constructor calls. Lean checks loop termination. Formatting and frontmatter parsing are outside the proof. |
| [RequestKind.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/RequestKind.lean) | **Checked vocabulary.** Request discriminants shared by suspension and dispatch. Payloads are abstract. |
| [Parked.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Parked.lean) | **Extracted composition.** All request kinds have the expected initial status. Inbox waits start unarmed. A wake clears a stale block or reports queued until a slot is available. |
| [extract_parked.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_parked.py) | **Adapter.** Extracts parked_on and both blocked methods. Checks the borrowed running and answer lookup against source. |
| [Requests.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Requests.lean) | **Compiled control flow.** Only work needing an unheld slot defers. The deferred request is preserved and retries once through its handler given readmission and redispatch. |
| [extract_requests.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_requests.py) | **Adapter.** Checks Charon operand flow, parked writes and inline answer tags for all 21 request arms with both wake outcomes. Handler internals remain inputs. |
| [StoreDispatch.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/StoreDispatch.lean) | **Extracted.** Missing capabilities and failed views issue nothing. A successful view transfers the payload and clones the owner path once, even on later stamp refusal. |
| [extract_store_dispatch.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_store_dispatch.py) | **Adapter.** Extracts dispatch and operation classification. Models chain access, view construction, error placement and issuance. |
| [StoreAnswer.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/StoreAnswer.lean) | **Compiled control flow.** Checks lifecycle attempts and error classification. Conflict escapes ordinary delivery. Other failures are delivered to Lua. |
| [extract_store_answer.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_store_answer.py) | **Adapter.** Tracks Charon branches through store result handling and error-code selection. Excludes diagnostic formatting and event acceptance. |
| [ApplyAnswer.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/ApplyAnswer.lean) | **Extracted.** Rejects wrong reply kinds, routes drops, preserves tool batch slots and captured model bindings, and distinguishes ordinary store errors from fatal determinism errors. With `resume`, checks that tool receipts do not resume Lua and that duplicate timer answers cannot fire a second time under successful table operations. |
| [extract_apply_answer.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_apply_answer.py) | **Adapter.** Retains the nested matches on continuation and answer. Models payloads abstractly, retains call site and slot, and supplies handlers as parameters. Shared-reference side effects are outside the projection. |
| [Finished.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Finished.lean) | **Extracted.** Before returning a result, converts only caller errors numbered 800 through 899 to `Internal` (703) and its prose. Preserves message, location and facts. Successful results pass through unchanged. Exhaustion overrides any previous outcome with code 706. |
| [extract_finished.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_finished.py) | **Adapter.** Extracts `ending`, `finished` and the error conversion closure. Checks the stamp-limit constructor and wire code. Checks the code and prose mapping in `runvil-types` and uses ordinary result mapping and successful allocation. |
| [RequestFile.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/RequestFile.lean) | **Extracted.** A tool file request queues its exact operation and access under the owning chain. A withdrawn request is ignored, an answered or invalid ID takes the error path and a finished run ignores every request. Assumes a valid chain and its next provenance value, and space for a new ID. A refused stamp cannot register an effect. |
| [extract_request_file.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_request_file.py) | **Adapter.** Connects `Scheduler::request_file` and `Scheduler::issue` to extracted table operations. Models the optional stamp as input and leaves error handling opaque. |
| [Drain.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Drain.lean) | **Extracted composition.** Connects teardown, both output polls, reply routing and completion. The first report contains each outstanding ID exactly once in order. The second has no new output. Each original ID still needs an answer, even if others arrive twice. Assumes an error cannot change an already decided result or state. |
| [End.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/End.lean) | **Extracted.** Once decided, the outcome is immutable. A running scheduler settles tasks, tears down and reports before checking exhaustion. A fresh one skips these actions. |
| [extract_end.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_end.py) | **Adapter.** Threads the shared emitter through the final report and specializes result handling to `ending`. |
| [Ready.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Ready.lean) | **Extracted iteration and loop model.** Finite processing stops with an empty ready queue or a decided outcome. Checks cancellation before work and on failure, admission on empty, and when a live step must wait or stall. |
| [extract_ready.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_ready.py) | **Adapter.** Checks the loop driver and extracts one iteration with FIFO popping and independent cancellation reads. Models chain execution and admission as callbacks. |
| [ModelTurn.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chat/ModelTurn.lean) | **Source-checked composition.** Verifies channel order, reasoning and finish copies, empty reasoning and tool-only replies for supplied stamp grants. Excludes text assembly, JSON, metrics and interleaving. |
| [StepChain.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/StepChain.lean) | **Compiled control flow.** A chain step starts or resumes the VM at most once. Direct requeue happens at most once and never on returned error. Tracks deferred work, prose, yields, jumps, and failure paths. |
| [extract_step_chain.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_step_chain.py) | **Adapter.** Uses Charon branches and local producers for lifecycle calls, writes and return status. Models callee results and assumes normal returns. Excludes unwinding and work inside callbacks. |
| [Step.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Step.lean) | **Extracted.** Covers startup refusal and stamp exhaustion, stalls, repeated calls and final output. After withdrawal, `Done` requires every original reply, even in the presence of duplicates. Delivery, root walk, ready processing and event and scope operations are callbacks. |
| [extract_step.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_step.py) | **Adapter.** Names three consecutive blocks in `step` and carries event and stamp state through shared-reference calls. Uses the extracted effect and result gates. |
| [Teardown.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Teardown.lean) | **Extracted.** Clears slots, ready work, frames and access handles. Restores each unread batch in order, putting later batches first for a shared task. Orphans effects while retaining reply obligations. Proves the unread projection agrees with the extracted answer operation. |
| [extract_scheduler_teardown.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_scheduler_teardown.py) | **Adapter.** Projects the mutable chain loop onto unread batches, access handles and inboxes. Assumes arena order and abstracts external joins and other chain cleanup. |
| [Shutdown.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Shutdown.lean) | **Composition.** Connects the deciding step to the publication gate and links teardown to terminal stamp failure through an explicit projection. |
| [Children.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Children.lean) | **Compiled trace and model.** Call and execute respect depth and setup errors, reserve lineage and install one child on success. Inline recovery requeues only the caller and cannot overwrite an answer. |
| [extract_children.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_children.py) | **Adapter.** Checks compiled operands and control flow through argument preparation, ID reservation, insertion and scheduling. Assumes normal allocation, JSON conversion and supplied callbacks. |
| [Resume.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Resume.lean) | **Extracted.** Proves the four routes through `Scheduler::resume`. A finished run ignores a reply, an orphan loses its entry, an unknown ID invokes the error path and a live ID invokes its handler. A failing handler passes its updated state to `end`. |
| [extract_resume.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_resume.py) | **Adapter.** Selects `resume`, connects it to the extracted `arrive`, groups the remaining scheduler fields and exposes answer application, error creation and finishing as callbacks. |
| [Dispatch.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Dispatch.lean) | **Model with an extraction link.** Relates arrival classification to dispatch. Proves how duplicates and failed applications end a running scheduler, and why later input cannot replace a decided result. |
| [Ending.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Ending.lean) | **Model.** Follows a decided run to the first completion poll. Accounts for earlier withdrawals and requires an answer after each issue, assuming no further issuance. |
| [Admission.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Admission.lean) | **Model.** Proves resumptions precede spawns, deeper spawns go first and ties follow queue order. A full ancestor explains each skipped candidate. Lowering a limit below current use cannot increase that overage. Assumes valid ancestor and holder lists. |
| [Tasks.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Tasks.lean) | **Extracted.** Characterizes live, internal, idle and ready states and public phase. Compares waiting and delivered records with the same success bit. A live task loses readiness after delivery. |
| [extract_tasks.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_tasks.py) | **Adapter.** Selects the five task queries and represents reply contents and unrelated fields abstractly while retaining state and outcome distinctions. |

### execute/scheduler/chain

| File | What it does and what the evidence covers |
| --- | --- |
| [Walk.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/Walk.lean) | **Extracted composition.** After any balanced child walk, returning resumes at the original parent’s next sibling. Root exhaustion leaves the cursor unchanged. Starting at the root, eight nested calls are admitted and the ninth returns the depth error. Assumes resolved targets and room to increment the parent index. |
| [extract_walk.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/extract_walk.py) | **Adapter.** Extracts walk operations, the call depth check and constants, and the section-index increment. Models vector append and pop with lists and checked 64-bit arithmetic. |
| [Answers.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/Answers.lean) | **Extracted.** A suspended block accepts one answer. Missing or occupied slots reject without changes. Cleanup takes receive, reply and arrival text exactly once while leaving unrelated answers alone. |
| [extract_answers.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/extract_answers.py) | **Adapter.** Preserves every answer variant, projects frames and models successful vector construction. Payloads unrelated to messages remain opaque. |
| [Arena.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/Arena.lean) | **Extracted.** A full arena rejects insertion without mutation. A new chain has a fresh index and preserves earlier identities. Bounds ordinary grants across all chains even with shared task IDs. |
| [extract_arena.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/extract_arena.py) | **Adapter.** Projects chains to their task IDs. Checks the production capacity, insertion and index conversion. Assumes allocation succeeds and at least 32-bit usize. |
| [Reader.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/Reader.lean) | **Extracted.** Selects the first matching task waiting for a message. A main reader prevents a stall and sets the step input flag. |
| [extract_reader.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/extract_reader.py) | **Adapter.** Extracts the search and callback. Models arena iteration in insertion order with stable task IDs. |
| [Anchor.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/Anchor.lean) | **Extracted with two modeled closures.** A failed or unmeasured settlement clears the in-flight request and keeps the previous measurement. The newest measured round is available only to its model. A different model gets the same budget decision as a call with no measurement. |
| [extract_anchor.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/extract_anchor.py) | **Adapter.** Extracts send, settle and lookup. The borrowed projection blocks translation of the closures. The adapter checks the Rust source of both the model equality test and the projection before using Lean equivalents. The estimator and usage constructor are supplied. |

### execute/scheduler/tasks

| File | What it does and what the evidence covers |
| --- | --- |
| [DispatchReply.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/DispatchReply.lean) | **Extracted composition.** Reply dispatch handles main and invalid tasks, notification failure, a waiting owner and FIFO delivery after wake. Stops at the cap and parking handoffs. |
| [extract_dispatch_reply.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/extract_dispatch_reply.py) | **Adapter.** Extracts dispatch, owner notification and clearing the wait set. Connects reply, join, idle and inbox operations using coherent projections. |
| [IdleCap.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/IdleCap.lean) | **Mixed.** A positive idle cap with distinct task IDs excludes the replier and prefers a task without live children, then the oldest stamp. Links selection to close while preserving the reply. Assumes a sorted permutation and faithful ownership. |
| [Idle.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/Idle.lean) | **Extracted.** Only an idle task wakes, once. A new idle rank is newest given fresh counters. Closing an idle task keeps a waiting reply consumable once. |
| [extract_idle.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/extract_idle.py) | **Adapter.** Checks the cap selector and caller against source. Translates idle, wake and close using the task delivery map and clock presence. Successful idle entry requires room in the u64 counter. |
| [Reply.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/Reply.lean) | **Extracted.** Publishing replaces the reply and clears its clock. The latest reply reaches a compatible singleton owner wait after idle entry. |
| [extract_reply.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/extract_reply.py) | **Adapter.** Connects reply and snapshot to join dispatch with coherent snapshots and returning scope calls. |
| [Join.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/Join.lean) | **Extracted composition.** An invalid wait returns an error before consuming any result. A selected ordinary reply reaches the owner with its task ID and original outcome. A canceled timer reports cancellation. When nothing is ready, parking a wait on timers alone preserves the slot. Assumes the read and mutable views agree and scope joins return normally. |
| [extract_join.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/extract_join.py) | **Adapter.** Extracts `dispatch_join_any`, `deliver` and the timer, clock, execution and owner lookups. Connects the wait scan, delivery and admission methods. Observes the inline answer handoff and models the presence of each reply clock. |
| [Status.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/Status.lean) | **Compiled trace and model.** Visibility gates target reads. Checks metadata copies by task state. Connects idle position to the first waiting reader or backing chain in a coherent arena. |
| [extract_status.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/extract_status.py) | **Adapter.** Checks 16 compiled status paths including the section closure. Excludes rendering and concurrent turn updates. |
| [Visibility.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/Visibility.lean) | **Extracted.** Visibility permits an owner or the task itself. A wait checks ownership of every listed task before returning the first eligible index in list order. A later invalid task can veto an earlier ready task. |
| [extract_visibility.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/extract_visibility.py) | **Adapter.** Extracts the ownership and visibility checks and `first_deliverable` loop. Represents task paths, entry lookup, caller IDs and refusal reasons. The scheduler supplies caller identity. |
| [Settlement.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/Settlement.lean) | **Extracted.** Only successful owners collect nonidle chain-backed child IDs for the live-task error. Checks the first spawn line, zero diagnostic pushes in all discard paths and the same cleanup calls in either mode. |
| [extract_settlement.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/extract_settlement.py) | **Adapter.** Extracts four settlement operations and their loops. Counts diagnostic pushes independently of the returned list. Models arena snapshots, backing cleanup, source locations and diagnostic construction. |
| [Delivery.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/Delivery.lean) | **Extracted.** Completing a live task publishes its exact outcome. Taking it once preserves the success bit and other tasks. Taking it again or completing that terminal task again cannot overwrite the result. |
| [extract_delivery.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/extract_delivery.py) | **Adapter.** Extracts `complete` and `take_delivery` with arbitrary failure payloads, task lookup and mutable writeback. Clock contents and the public join wrapper are outside its scope. |

### execute/scheduler/admission

| File | What it does and what the evidence covers |
| --- | --- |
| [Counters.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/Counters.lean) | **Source-checked model.** Earlier parents keep counter accesses in range and distinct. Initial counts and every accepted increment fit under stated machine bounds. Recomputing usage gives the same decisions. Invalid admitted metadata exposes no partial plan. |
| [SpawnQueue.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/SpawnQueue.lean) | **Mixed.** Enqueue preserves earlier records. The modeled plan selects each valid queue index at most once. Taking sections and removing indices in reverse leaves precisely the unselected records in order. |
| [extract_spawn_queue.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/extract_spawn_queue.py) | **Adapter.** Extracts enqueue and membership. Checks the source of the planner and slot counters for changes. The model assumes successful task checks and standard sort and move semantics. |
| [Parents.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/Parents.lean) | **Mixed.** For earlier parents, ancestry terminates and counts each ancestor once. Nested calls share their task’s slot, and the modeled planner blocks their wake under any full ancestor. |
| [extract_parents.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/extract_parents.py) | **Adapter.** Extracts chain kind, limit, call parent and enclosing chain. Checks the Rust loop and iterator bodies against the traversal model. Assumes valid arena lookups and task ownership. |
| [Wake.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/Wake.lean) | **Extracted.** Failed deliveries leave scheduling unchanged. Success appends to exactly one queue according to the current slot owner and holding. |
| [extract_wake.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/extract_wake.py) | **Adapter.** Connects the chain delivery operation to admission and models indexed updates on the valid chain arena. |
| [Slots.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/Slots.lean) | **Extracted with a model link.** A yielding task releases its slot and queues for readmission on wake. A timer alone retains the slot. Timing out removes the matching request without disturbing others. The modeled planner blocks a woken task under a full ancestor. Aborting a chain removes its queued requests in both queues and releases its holding. The next modeled plan excludes that chain. Clearing leaves no work to admit. |
| [extract_slots.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/extract_slots.py) | **Adapter.** Extracts park, release, wake, timeout removal, abort and clear. Supplies a slot owner mapping and models the set of holders, both queues and stable filtering. |

### execute/scheduler/inbox

| File | What it does and what the evidence covers |
| --- | --- |
| [QueueMessage.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/QueueMessage.lean) | **Extracted.** A completed run ignores input. An ending run out of stamps drains existing events and keeps late text without cloning it. Other calls follow the delivery proof. |
| [extract_queue_message.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/extract_queue_message.py) | **Adapter.** Uses snapshots of the shared emitter and a callback for the phase after ordinary stamp refusal. |
| [Deliver.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/Deliver.lean) | **Extracted.** The returned event list ends with a copy of the new message, the queue retains the original and the prior events drain. Each accepted message adds one explicit clone. Refusal hands off the error and retains the original for unread recovery without copying it. |
| [extract_deliver.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/extract_deliver.py) | **Adapter.** Preserves explicit text clones and vector pushes in `deliver_message`. Models optional grants, section lookup and the error handoff. Excludes allocation strategy, section name ownership costs and hidden work in library calls. |
| [Round.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/Round.lean) | **Extracted.** Selects the earliest matching chain with a live chat. A miss rules out any such chat for that task. |
| [extract_round.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/extract_round.py) | **Adapter.** Extracts both iterator closures. Models a lazy filter followed by the first successful lookup in arena order. |
| [Routing.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/Routing.lean) | **Extracted composition.** Readers take priority, using reply for an idle task and receive otherwise. A chat loses its pending measurement and gains one withdrawal. Successful interruption supplies one arrival and one ready turn. Otherwise the fallback appends once. |
| [extract_routing.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/extract_routing.py) | **Adapter.** Connects delivery, abortion and inline answers to extracted operations. Models coherent chain indices and stable ownership. Unexpected tool cleanup fails the model. |
| [Messages.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/Messages.lean) | **Extracted.** All buffered messages are attempted on the main task in order, even after an error. The first error survives. Receiving answers with the oldest message or parks on an empty queue. Uses `pop_fifo` to check task isolation up to the handoff. |
| [extract_messages.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/extract_messages.py) | **Adapter.** Extracts `apply_deliveries` and `dispatch_receive` with valid chain indices. Models the batch iterator, `Result::and` and arbitrary delivery, park and answer callbacks. |
| [Staged.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/Staged.lean) | **Extracted.** Tracks the original message buffer through a new main queue. An existing queue gets one bulk extension. Completion returns restored batches, older queued messages and late input in order. |
| [extract_staged.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/extract_staged.py) | **Adapter.** Preserves the buffer identity and capacity across the vector-to-deque conversion. Counts lookups, cloned keys, installs and extensions. Assumes successful container operations. |
| [Inbox.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/Inbox.lean) | **Extracted.** Between resets, consumed messages followed by pending messages reconstruct every input to the task in order. Other inboxes stay isolated. Restoring unread text places it ahead of later arrivals before completion. |
| [extract_inbox.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/extract_inbox.py) | **Adapter.** Extracts push, pop, drain, discard, unread retrieval and restoration including the reverse loop. Models queues as lists and the main path as `[0]`. |

### execute/scheduler/effects

| File | What it does and what the evidence covers |
| --- | --- |
| [Capacity.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Capacity.lean) | **Extracted composition and model.** Bounds effect IDs by the total ordinary grants available to chains. Checks the next effect and round increments assuming matched grants, fixed task owners and the dispatch rules for Render and direct calls. Connects the actual stamp result to the next scheduler issue or refusal. |
| [History.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/History.lean) | **Extracted composition.** For arbitrary successful table calls, the records returned by polls and the undrained tail reconstruct the original issues with consecutive IDs. Any later answer or file lookup sees only the original continuation or access, an orphan, or an absent ID according to the intervening calls. Both counters equal the start plus their actual allocations. Completion requires an answer after every issue. Withdrawals are strictly ordered and still require replies. |
| [Model.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Model.lean) | **Model.** Tracks monotonically increasing natural-number IDs, outstanding replies, live continuations and report queues. Proves freshness, lifetime until reply, and the effect of duplicates and withdrawals over finite histories. |
| [Primitives.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Primitives.lean) | Defines the Lean representations and library contracts used by the translation, including 64-bit IDs, successful allocation, checked increments, maps, arrays and mutable writeback. A key with an empty value is still owed. |
| [EffectTypes.txt](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/EffectTypes.txt) | Records the expected Rust extraction layout and signatures for the core methods. A mismatch requires reviewing the corresponding Lean representations. |
| [extract_effects.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/extract_effects.py) | **Adapter.** Checks declarations and maps generated library calls to the local primitives. Preserves the extracted control flow and record updates. |
| [Extracted.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Extracted.lean) | Generated definitions of `issue`, `number_round`, `arrive`, `asking`, `orphan`, `all_answered` and `take_step`, plus the tool identity helper and withdrawal filter. |
| [Issue.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Issue.lean) | **Extracted.** Proves the returned ID, stored continuation, outgoing effect and counter updates. Freshness requires a reachable matching state and space for the increment. Also proves the checked and wrapping cases at the counter limit. |
| [Arrive.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Arrive.lean) | **Extracted.** Returns the exact continuation or classifies the answer as orphaned or unknown. Removes only the selected key. States the map-removal contract and proves Lean’s map can satisfy it. |
| [Orphan.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Orphan.lean) | **Extracted.** Only an open tool call yields its chain and file access. Withdrawal returns tool cleanup identity when applicable, preserves the unpaid key and leaves other entries alone. Repeating it has no effect. |
| [Awaited.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Awaited.lean) | **Extracted.** Proves `awaited_by` lists the live IDs of one chain in order. `awaited_round` returns a matching live chat if one exists. Multiple matches depend on traversal order. `has_awaited` detects exactly the live waits. Teardown clears them without paying the reply debt. Checks that callbacks preserve their captures. |
| [extract_awaited.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/extract_awaited.py) | **Adapter.** Selects all three queries and their closures. Maps iterator filtering, mapping, collecting and search to Lean operations. |
| [Teardown.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Teardown.lean) | **Extracted.** Proves the `orphan_all` loop clears each continuation, keeps every key and replaces the withdrawal queue with all outstanding IDs, including previous orphans. Models one legal mutable iteration order. |
| [extract_teardown.py](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/extract_teardown.py) | **Adapter.** Translates the generated mutable iterator loop and its writeback functions, retaining the loop body and exit conditions. |
| [Report.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Report.lean) | **Extracted.** Proves `take_step` drains both queues, keeps issue order and sorts withdrawals after filtering paid IDs. Links `all_answered` to the model’s completion condition. |
| [Withdrawal.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Withdrawal.lean) | **Model.** Proves each reachable report has strictly increasing IDs, contains only outstanding orphans and is cleared by a step. A later teardown may report a still-unpaid ID again. |
| [traces.txt](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/traces.txt) | Shared example covering 27 operations and expected observations. Rust and Lean read the same file independently. |

## runvil-lua

| File | What it does and what the evidence covers |
| --- | --- |
| [Coroutine.lean](Runvil/crates-engine/runvil-lua/src/vm/Coroutine.lean) | **Extracted.** A suspended thread gets the answer envelope. Proves when it suspends again, when a jump wins over an error or return and when the error mapper runs. |
| [extract_coroutine.py](Runvil/crates-engine/runvil-lua/src/vm/extract_coroutine.py) | **Adapter.** Keeps coroutine identity, values, jump and error flow. Assumes normal returns through the panic wrapper. Lua and request parsing remain separate. |
| [WalkBudget.lean](Runvil/crates-engine/runvil-lua/src/WalkBudget.lean) | **Extracted.** A mixed charge sequence succeeds exactly when both byte and node limits fit. Checks remaining budget and partial node debit on byte refusal. |
| [extract_walk_budget.py](Runvil/crates-engine/runvil-lua/src/extract_walk_budget.py) | **Adapter.** Extracts budget construction, node and byte checks and two Lua charge wrappers. VM limit and record sizes are inputs. Heap usage is outside the model. |
| [UsageAnchor.lean](Runvil/crates-engine/runvil-lua/src/UsageAnchor.lean) | **Mixed.** A matching history prefix reuses measured tokens and estimates only the suffix. Accounts for non-replayed reasoning and exact fits. An edited prefix falls back to full estimation. |
| [extract_usage_anchor.py](Runvil/crates-engine/runvil-lua/src/extract_usage_anchor.py) | **Adapter.** Extracts input counting and usage lookup. Checks construction against Rust. Assumes faithful comparison and estimates, and room in the replay sum. |
| [Blocked.lean](Runvil/crates-engine/runvil-lua/src/protocol/answer/Blocked.lean) | **Extracted.** Seven suspension causes remain distinct through conversion to Lua tags. |
| [extract_blocked.py](Runvil/crates-engine/runvil-lua/src/protocol/answer/extract_blocked.py) | **Adapter.** Extracts the enum and tag function, interpreting static Rust strings as Lean strings. |
| [Compactors.lean](Runvil/crates-engine/runvil-lua/src/Compactors.lean) | **Extracted.** An estimate above the allowance always gives a hard refusal. Within budget, compaction requires strictly more than 85% usage and either a rewrite or at least 512 summarizable tokens. Covers exact fits and saturation across all 64-bit counts and 32-bit limits. |
| [extract_compactors.py](Runvil/crates-engine/runvil-lua/src/extract_compactors.py) | **Adapter.** Extracts admission, token checks, budget construction and threshold constants. Treats the token estimator and planner as inputs. Does not run the Lua VM. |

## runvil-markdown

| File | What it does and what the evidence covers |
| --- | --- |
| [Pick.lean](Runvil/crates-engine/runvil-markdown/src/Pick.lean) | **Extracted.** Proves signed selection from either end. Only an unindexed choice among multiple matches is ambiguous. Success skips formatting. Failure formats once. |
| [extract_pick.py](Runvil/crates-engine/runvil-markdown/src/extract_pick.py) | **Adapter.** Extracts `pick`, reuses position arithmetic and counts explicit formatting and line-list calls. Matching and diagnostic text are inputs. |
| [Selector.lean](Runvil/crates-engine/runvil-markdown/src/Selector.lean) | **Extracted.** Proves the signed arithmetic stays in range for Rust inputs. Positive positions count from one and negative positions count back from the end. Zero, out-of-bounds positions and counts too large for `i64` yield no position. |
| [extract_selector.py](Runvil/crates-engine/runvil-markdown/src/extract_selector.py) | **Adapter.** Checks the generated position function and its bounds predicate, then maps integer conversions and optional results to Lean with 64-bit `usize`. |

## runvil-plugin

| File | What it does and what the evidence covers |
| --- | --- |
| [Context.lean](Runvil/crates-engine/runvil-plugin/src/Context.lean) | **Mixed.** Context starts with no attached model. A script call or name mismatch refuses attachment. Otherwise all unrelated fields survive. |
| [extract_context.py](Runvil/crates-engine/runvil-plugin/src/extract_context.py) | **Adapter.** Checks context methods around dynamic files by source and model-name projections via Charon. Assumes the decoded tool origin and descriptor. |
| [PackId.lean](Runvil/crates-engine/runvil-plugin/src/PackId.lean) | **Mixed.** Proves exact acceptance of two nonempty segments using lowercase ASCII letters, digits, dots, hyphens and underscores. Links registration to the concrete reserved and built-in IDs. |
| [extract_pack_id.py](Runvil/crates-engine/runvil-plugin/src/extract_pack_id.py) | **Adapter.** Reads the compiled byte bounds and reserved IDs from Charon. Checks the Rust parser and validation bodies and models splitting on the first slash. |
| [Registry.lean](Runvil/crates-engine/runvil-plugin/src/Registry.lean) | **Mixed.** A refusal skips setup and preserves entries. Accepted setup runs once. Even a failed setup reserves the ID through any sequence of later attempts. Assumes parsing, reservation rules, map semantics and a returning setup callback. |
| [extract_registry.py](Runvil/crates-engine/runvil-plugin/src/extract_registry.py) | **Adapter.** Extracts built-in names with hax. Checks and translates the Rust `insert_with` guards directly because the factory trait object blocks Aeneas. Ignores error formatting. |

## runvil-prompt

| File | What it does and what the evidence covers |
| --- | --- |
| [Links.lean](Runvil/crates-engine/runvil-prompt/src/Links.lean) | **Mixed.** Each linked name is looked up once. Successful traversal of a finite graph reaches exactly its reachable prompts excluding the root. |
| [extract_links.py](Runvil/crates-engine/runvil-prompt/src/extract_links.py) | **Adapter.** Extracts successful file construction and projections. Checks source for traversal through the dynamic finder. Assumes successful lookup and parsing. |
| [Defaults.lean](Runvil/crates-engine/runvil-prompt/src/args/Defaults.lean) | **Mixed.** Non-null defaults must validate. Omission uses one clone of the normalized default. Supplied values do not fall back. Required null is refused. |
| [extract_defaults.py](Runvil/crates-engine/runvil-prompt/src/args/extract_defaults.py) | **Adapter.** Extracts default conversion handling and checks the field loop against Rust. Models one field with recursive checks as inputs. |
| [Traversal.lean](Runvil/crates-engine/runvil-prompt/src/args/Traversal.lean) | **Compiled loops and model.** Checks nested array and object error paths, first refusal and normalized default copies up to refusal. Handles explicit null and optional omission. |
| [extract_traversal.py](Runvil/crates-engine/runvil-prompt/src/args/extract_traversal.py) | **Adapter.** Tracks ordered fields, recursive visits, paths and unknown-key checks. Inputs include field slots, scalar outcomes and logical default sizes. Excludes heap overhead. |
| [Accept.lean](Runvil/crates-engine/runvil-prompt/src/args/Accept.lean) | **Compiled trace.** The string and value entry points agree after parsing. Invalid JSON keeps the cause, non-objects fail before field checks and successful validation returns the normalized object without cloning it. |
| [extract_accept.py](Runvil/crates-engine/runvil-prompt/src/args/extract_accept.py) | **Adapter.** Checks the compiled acceptance branches, errors and moves. Treats parsing and recursive field validation as inputs. |
| [Schema.lean](Runvil/crates-engine/runvil-prompt/src/args/Schema.lean) | **Extracted.** Checks keyword applicability and error priority. Required names must be distinct declared fields even in open objects. Extra fields default to forbidden. |
| [extract_schema.py](Runvil/crates-engine/runvil-prompt/src/args/extract_schema.py) | **Adapter.** Extracts keyword checks and the object loop. Models decoded presence and set operations and checks the final projection. |
| [Violation.lean](Runvil/crates-engine/runvil-prompt/src/fence/Violation.lean) | **Extracted.** Checks the Lua-like label prefix, diagnostic precedence and spans for a supplied Markdown fence. Bounds require valid line ranges. |
| [extract_violation.py](Runvil/crates-engine/runvil-prompt/src/fence/extract_violation.py) | **Adapter.** Extracts the UTF-8 prefix and violation checks with line lookup and range reading as inputs. |
| [Location.lean](Runvil/crates-engine/runvil-prompt/src/Location.lean) | **Mixed.** Prose skips the location scan and format. A Lua section formats once, including its line exactly when the title occurs at least twice. Counts title comparisons for distinct headings. |
| [extract_location.py](Runvil/crates-engine/runvil-prompt/src/extract_location.py) | **Adapter.** Extracts the heading comparison and second-match lookup. Checks the lazy Rust call sites and observes formatting arguments, excluding literal text. |
| [Frontmatter.lean](Runvil/crates-engine/runvil-prompt/src/Frontmatter.lean) | **Extracted.** Accepts exactly the lists of nonempty, distinct prompt names. The first empty or repeated name determines the refusal, regardless of later entries. |
| [extract_frontmatter.py](Runvil/crates-engine/runvil-prompt/src/extract_frontmatter.py) | **Adapter.** Extracts the validation loop and models the set of names and diagnostic arguments. YAML decoding and linked-file resolution remain separate. |

## runvil-vfs

| File | What it does and what the evidence covers |
| --- | --- |
| [EndAccess.lean](Runvil/crates-engine/runvil-vfs/src/handle/scope/EndAccess.lean) | **Compiled trace.** Ending a retained child clears saved reads. Under serialized access its registered identity refuses view, attach and fork. No explicit clone in the two end frames. |
| [extract_scope_end.py](Runvil/crates-engine/runvil-vfs/src/handle/scope/extract_scope_end.py) | **Adapter.** Tracks scope identity, access release, lock and merge order. Excludes concurrent reuse, in-flight operations and copying inside merge. |
| [StoreView.lean](Runvil/crates-engine/runvil-vfs/src/handle/StoreView.lean) | **Compiled trace.** A refused view copies no origin. Success preserves the origin and copies its label and file bytes exactly once. Checks release after backend refusal. |
| [extract_store_view.py](Runvil/crates-engine/runvil-vfs/src/handle/extract_store_view.py) | **Adapter.** Tracks the view closure, acquisition and derived clone in Charon. Assumes scope and backend results, excludes Arc traffic and allocations inside those helpers. |
| [Path.lean](Runvil/crates-engine/runvil-vfs/src/Path.lean) | **Compiled loops and model.** Splitting either separator preserves all Unicode components and the old normalization result. Checks root underflow, required leading slash and original error path. No normalized scratch copy remains. |
| [extract_canonicalize.py](Runvil/crates-engine/runvil-vfs/src/extract_canonicalize.py) | **Adapter.** Checks both compiled loops and absolute-path entry. Assumes standard string splitting, stack operations and allocation. Counts full input copies, excluding result creation and Arc conversion. |
| [NoFollow.lean](Runvil/crates-engine/runvil-vfs/src/real/NoFollow.lean) | **Extracted.** Resolves only the parent and retains the mount prefix by component. Tracks path copies and diagnostics. |
| [extract_no_follow.py](Runvil/crates-engine/runvil-vfs/src/real/extract_no_follow.py) | **Adapter.** Translates containment on normalized components with a common OS root. Parent resolution is an input. No filesystem race claim. |
| [Remove.lean](Runvil/crates-engine/runvil-vfs/src/real/Remove.lean) | **Extracted.** Read-only and mount-root refusals precede I/O. A resolution or metadata failure cannot delete. Checks deletion kind and target. |
| [extract_real_remove.py](Runvil/crates-engine/runvil-vfs/src/real/extract_real_remove.py) | **Adapter.** Translates remove and its writable check. Rooted deletion assumes the callback uses the verified parent resolver. OS behavior remains external. |
| [Memory.lean](Runvil/crates-engine/runvil-vfs/src/Memory.lean) | **Extracted.** A rejected copy or a self-copy clones zero payloads. A successful distinct copy clones exactly the source length once and inserts those bytes. |
| [extract_memory_copy.py](Runvil/crates-engine/runvil-vfs/src/extract_memory_copy.py) | **Adapter.** Records validation, byte-vector clones, ancestor creation and insertion in call order under the tree lock. Models canonical paths and successful allocation. |
| [Handle.lean](Runvil/crates-engine/runvil-vfs/src/Handle.lean) | **Extracted.** A refused read stops before a destination check. An allowed read passes its updated policy state into the write check, which determines the result. Does not cover path resolution or backend I/O. |
| [extract_handle.py](Runvil/crates-engine/runvil-vfs/src/extract_handle.py) | **Adapter.** Extracts `gate_parts` and its callbacks, records each permission check and leaves policy and error conversion to the caller. |
| [Claims.lean](Runvil/crates-engine/runvil-vfs/src/handle/Claims.lean) | **Extracted.** For fixed conflict decisions the search accepts exactly when no candidate conflicts. The reported conflict is genuine and deterministic under reordering or repetition. |
| [extract_claims.py](Runvil/crates-engine/runvil-vfs/src/handle/extract_claims.py) | **Adapter.** Maps conflict search construction, comparison, candidate inspection and completion to Lean. The underlying overlap and clock decisions are supplied. |
| [Transactions.lean](Runvil/crates-engine/runvil-vfs/src/handle/claims/Transactions.lean) | **Extracted.** Copy and rename check all paths before recording claims. Proves first-error precedence, successful record order and the prune threshold under a 64-bit accounting bound. |
| [extract_transactions.py](Runvil/crates-engine/runvil-vfs/src/handle/claims/extract_transactions.py) | **Adapter.** Records calls under one lock. Treats scope lookup, permission decisions, record updates and pruning internals as inputs. |
| [Traits.lean](Runvil/crates-engine/runvil-vfs/src/Traits.lean) | **Extracted.** Proves `copy_range` drops the requested offset and takes at most the requested length. The exact length is the smaller of that length and the bytes remaining, including at EOF and when addition saturates. |
| [extract_traits.py](Runvil/crates-engine/runvil-vfs/src/extract_traits.py) | **Adapter.** Specializes range arithmetic, slice lookup, empty fallback and copying to 64-bit sizes and successful allocation. |

## Shared dependencies

| File | What it does and what the evidence covers |
| --- | --- |
| [Exchange.lean](Runvil/crates/runvil-types/src/inference/Exchange.lean) | **Mixed.** The borrowed iterator yields exactly the previous client-call sequence. An existence check stops at the first client block or exhausts the output once. |
| [extract_exchange.py](Runvil/crates/runvil-types/src/inference/extract_exchange.py) | **Adapter.** Extracts the message iterator and executor variants. Checks borrowed predicates, collection and consumers against source. Counts inspected blocks, excluding allocator and timing claims. |

## Project and automation

| File | What it does and what the evidence covers |
| --- | --- |
| [Progress.md](Progress.md) | Tracks current coverage and the next proof targets across the Engine. |
| [README.md](README.md) | Walks through cancellation, running checks, interpreting results and adding another crate. |
| [Synopsis.md](Synopsis.md) | Maps files to guarantees, assumptions and unverified responsibilities. |
| [AGENTS.md](AGENTS.md) | Sets the standard for correctness, ownership and memory cost proofs. |
| [Findings.md](Findings.md) | Lists counter limits, their evidence and what remains unknown about practical impact. |
| [Runvil.lean](Runvil.lean) | Imports proof modules and checks each listed guarantee’s transitive dependencies against the three allowed Lean axioms. |
| [Trace.lean](Trace.lean) | Parses the shared operations, executes the handwritten effect model and fails on unexpected IDs, classifications, reports or completion flags. |
| [extract.py](extract.py) | Finds adapters under the mirrored crate tree, runs hax or its pinned Charon translator against the corresponding Rust crate in a temporary directory and compares or refreshes generated definitions. |
| [check-extraction.sh](check-extraction.sh) | Installs the pinned Rust nightly and components, downloads and checks cargo-hax, then invokes the adapter runner on Linux. |
| [lean-toolchain](lean-toolchain) | Pins Lean 4.36.0. |
| [lakefile.toml](lakefile.toml) | Builds the `Runvil` library, treats warnings as errors and sets the trace executable as the test driver. |
| [lake-manifest.json](lake-manifest.json) | Records Lake’s resolved package dependencies. The project currently needs only the bundled Lean libraries. |
| [ci.yml](../.github/workflows/ci.yml) | Adds a Linux job to regenerate and compare Rust extractions, build the proofs and replay the shared example. |
| [.gitignore](../.gitignore) | Excludes Lean build output, local verification tool installations and Python caches throughout the mirrored tree. |
