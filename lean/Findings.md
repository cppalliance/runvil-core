# Engine verification findings

## Fixed — partial admission repeatedly shifted waiting records

With one blocked spawn, four accepted and five more waiting, Lean computed selected positions 1 through 4. [Admission](../crates-engine/runvil-runtime/src/execute/scheduler/admission.rs) removed them in reverse. Under Rust 1.99 deque semantics the front record shifted four times. The [regression](../crates-engine/runvil-runtime/src/execute/scheduler/admission-tests.rs) failed before the fix with a 160-byte displacement on Windows x64. The shifts moved record headers, leaving the owned string contents alone.

The planner now drains a selected prefix directly. Otherwise it consumes sorted positions in one retain pass. [Prune](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/Prune.lean) and [SpawnQueue](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/SpawnQueue.lean) prove survivor order and at most one relocation per surviving record under the reviewed deque implementation. A single scattered removal may move more records than removing from the nearer end. The bound excludes discarded placeholders and sort work.

An isolated Rust probe using the actual helper and the [allocation meter](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/idle_alloc.py) checked all subsets and starting offsets through 12 records with reversed selection order. All 90,115 cases, including 81,924 wrapped layouts, preserved survivor order and string addresses with zero allocation requests during removal. The compiled checks rejected a nonzero starting index, double increment, wrong drain range, inverted keep decision and cloned index vector.

## Fixed — ranking spawns when every slot was blocked

With two tasks and one root slot, [the planner](../crates-engine/runvil-runtime/src/execute/scheduler/admission.rs) admitted the first. Lean reduced the next pass to zero starts but one ranking pair. The planner now tests for any eligible task after charging resumptions. [SpawnAdmission](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/SpawnAdmission.lean) proves that skipping the sort preserves all choices and builds no ranking entries exactly when no spawn could start. The [Rust test](../crates-engine/runvil-runtime/src/execute/scheduler/admission-tests.rs) checks zero capacity and retry after release. Compiled checks alone rejected an inverted branch, different counters, eager reservation and requiring every candidate to fit.

The Windows allocation probe described below measured 65,536 → 0 requested bytes for 4,096 blocked root spawns and 65,620 → 84 with distinct nested owners. Busy passes were unchanged at 66,140 bytes for eight starts and 655,624 for 4,096 nested starts. Filtering the vector instead raised the eight-start case to 131,612 bytes from repeated growth. The chosen guard can check a blocked prefix twice and still ranks the entire queue if anything can start.

Moving the check and sort into `rank_spawns` reduced the compiled planner from seven loop bodies to five. The adapter now checks one commit path. It previously had to check two copies of the final loops. Four interleaved Charon runs per version had medians of 1.50 s before and 1.58 s after, excluding Lean. The change simplified the review and showed no extraction speedup.

## Fixed — slot counters grew with historical chains

Every nonempty [admission pass](../crates-engine/runvil-runtime/src/execute/scheduler/admission.rs) allocated a zeroed vector the length of the chain arena. A Lean counterexample had 65,536 chains, one held slot and one blocked resumption. The only ancestor was the root. The planner now keeps its count inline. [Sparse](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/Sparse.lean) proves the table has exactly one entry per distinct charged non-root ancestor and the selection order agrees with recomputing usage. [The regression](../crates-engine/runvil-runtime/src/execute/scheduler/admission-tests.rs) checks that looking at an uncharged owner leaves capacity zero. Doubling an increment, changing the root index and cloning the map before lookup each broke extraction or comparison in temporary Rust copies.

Requested bytes on Windows x64, including the rest of the plan, measured after setup with the [test allocator](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/idle_alloc.py) and the planner methods compiled against stand-in chain and task lookups. These are cumulative allocation and reallocation requests, excluding stack and allocator overhead. They do not measure peak memory.

| Case | Vector | Inline root and map |
| --- | ---: | ---: |
| 65,536 chains, one blocked root resumption | 524,288 | 0 |
| Same size, two different nested owners, root full | 524,288 | 84 |
| 4,096 root resumptions, eight admitted | 33,380 | 604 |
| 4,096 distinct nested owners, all admitted | 376,980 | 590,088 |

The dense case costs more because the map grows as owners are charged. Reserving for all potential owners would restore the allocation for blocked work. The byte counts are measurements. The Lean bound covers logical entries.

The new planner drops the vector dereference operations at each site. Four interleaved Charon runs per version during a workspace build gave median times of 9.96 s before and 9.97 s after, with considerable variation. No speedup is established. The separate Aeneas translation of the two table operations took 0.85 s in one run. These timings exclude Lean checking.

## Fixed — admission copied blocked resumptions

[Admission](../crates-engine/runvil-runtime/src/execute/scheduler/admission.rs) pushed every blocked pair into a second queue even when no task could run. A Lean check on two blocked pairs required zero scratch writes and found two. The [Rust regression](../crates-engine/runvil-runtime/src/execute/scheduler/admission-tests.rs) caught a changed buffer address when only the middle task resumed. After both queues validate, the planner removes selected pairs in place. It releases the buffer on a complete drain and can retain spare capacity on a partial drain.

[ResumeDelay](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/ResumeDelay.lean) proves one scratch pair per accepted resumption and unchanged FIFO order for the rest. This excludes movement inside the deque, allocation overhead, per-chain counters and spawn ranking. Even after accepting changed source fingerprints in temporary copies, the [adapter](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/extract_resume_delay.py) caught removing a blocked ticket, writing it to scratch and resuming the holder instead of its caller. Duplicating a scratch write or swapping the emitted pair in Lean broke the proofs.

The helper reduced Charon's loop count in the planner from nine to seven but added a closure with three captures. Four interleaved runs per version gave median extraction times of 1.42 s before and 1.49 s after. Checking the original delay claims with the old and new scan took 2.09 s and 1.87 s respectively, excluding the new retention proofs. The ranges overlap. The reason to keep the change is the eliminated queue copy.

## Fixed — the scheduler copied the section name on creation and entry

[Chain setup](../crates-engine/runvil-runtime/src/execute/scheduler/chain.rs) used to allocate the starting name and copy every successful entry's name into that string. The frame and callbacks already shared the same text. Both pointer comparisons failed independently before the fix. The chain now borrows the starting name, takes one Arc handle per successful entry and keeps the previous name across failures. The regression checks one surviving owner after the frame exits and none after cleanup. [FrameEntry](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/FrameEntry.lean) rejects a private copy and a write on failed entry. JSON and published events have separate owners.

Removing a redundant section lookup reduced [entry](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/extract_chain_progress.py) from four compiled branches to three and 20 call sites to 16. The cursor projection stayed identical. Four interleaved Charon extractions per version took a median 1.40 s each, including the new label checks in the updated extraction scope. No measured speedup. Passing the walk and context to the label accessor shifted local numbers throughout [step_chain](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/extract_step_chain.py). Binding observations by producer and field would reduce future review work.

## Fixed — spawning built a temporary chain context

[Spawn preparation](../crates-engine/runvil-runtime/src/execute/scheduler/tasks.rs) used to clone or replace arguments in a temporary context before checking the model, target, access and child ID. [The task constructor](../crates-engine/runvil-runtime/src/execute/context.rs) then copied the handles again. With a store, the old path acquired nine references with supplied arguments or ten with inherited arguments. The single fork takes three or four respectively. The JSON payload was already moved or shared. [ForkContext](Runvil/crates-engine/runvil-runtime/src/execute/context/ForkContext.lean) counts direct Arc operations separately from the emitter's sink. A duplicate reference breaks the proof. [Tests](../crates-engine/runvil-runtime/src/execute/context-tests.rs) check text buffer identity, inherited arguments and independent turns. Arena rejection can still follow construction.

## Proof coverage — spawn index and catchable errors

Two temporary mutations compiled without changing the projections tested. Dropping `opts.index` in [tasks.spawn](../crates-engine/runvil-lua/src/__impl_tasks.lua) escaped the join, wait-list and argument checks. Changing [call_error](../crates-engine/runvil-lua/src/protocol/parse.rs) to return `Malformed` instead of `Argument` escaped the argument, join-key and initial index checks. [SpawnIndex](Runvil/crates-engine/runvil-lua/src/protocol/parse/SpawnIndex.lean) now guards the embedded script and follows both Rust item paths. The [argument adapter](Runvil/crates-engine/runvil-lua/src/protocol/parse/extract_call_args.py) checks the helper's constructor. These were verification gaps found with deliberate changes. No shipping defect was observed.

## Verification cost — spawn preparation

[dispatch_spawn](../crates-engine/runvil-runtime/src/execute/scheduler/tasks.rs) uses an immediately invoked closure. Checking the seed move requires following the capture field. A private `prepare_spawn` trial removed that step but left 152 compiled assignments and 68 calls in the dispatch and preparation bodies. Four interleaved Charon runs per version on `e6946f12` took median 1.52 s for the closure and 1.58 s for the helper. These are local extraction times. No speedup was evident, so the Rust stayed unchanged.

## Fixed — the sys help page promised a nil index

The [help page](../help/reference/sys.md) recommended `sys.index or 0`. With no seed the lookup raises before the fallback. [The decision](../decisions/tasks-and-fanout.md) and [existing flow tests](../crates-engine/runvil-runtime/src/execute/tests/suite/exec_flow/fanout_arms.rs) require absence. The help now agrees with them. A new regression exercises the old expression and the corrected example with spawn zero and fanout one. [SectionJson.luaIndex](Runvil/crates-engine/runvil-runtime/src/execute/section_context/SectionJson.lean) distinguishes omission from a number through Lua lookup. Defaulting a missing index to zero breaks the proof. Runtime behavior is unchanged.

## Fixed — three Lua callbacks kept separate copies of the frame label

The [log](../crates-engine/runvil-lua/src/globals.rs) and two [library](../crates-engine/runvil-lua/src/require.rs) callbacks copied the same name for each section. The frame now shares one immutable string with all three. A runtime test observed one handle before the fix, four after installation and one after teardown. [CallbackLabels](Runvil/crates-engine/runvil-lua/src/vm/CallbackLabels.lean) checks every setup prefix. A private copy in the first library callback breaks the proof. This excludes the scheduler's last label, JSON and emitted records.

## Fixed — VM injection cloned the entire section metadata object

[VM injection](../crates-engine/runvil-lua/src/vm.rs) copied the freshly built JSON into the live cell before checking arguments. Its caller discarded the original. Production setup now transfers ownership, including on error. The entry-ID pointer regression failed before the fix and passes now. [SetupVm](Runvil/crates-engine/runvil-runtime/src/execute/section_context/SetupVm.lean) counts two Arc owners and zero JSON bytes copied during handoff. Adding a deep copy to the projection breaks the proof. Installer internals and borrowed test fixtures are outside that bound.

## Fixed — section setup retained a task path and recopied its rendered text

[Section setup](../crates-engine/runvil-runtime/src/execute/section_context.rs) cloned the chain's task vector into each frame. It then formatted it and serialized that string through `json!`, which copied the bytes again. The frame now keeps its entry ID and section name. It formats the borrowed task once and moves the string into the JSON object. A pointer regression covers the move. [SectionJson](Runvil/crates-engine/runvil-runtime/src/execute/section_context/SectionJson.lean) distinguishes the two IDs and rejects another task string copy. This claim ends at VM setup.

## Fixed — publishing the first model replaced the entire live sys object

[First-call setup](../crates-engine/runvil-runtime/src/execute/section_context.rs) retained a model string, rebuilt the section JSON, replaced its model field and cloned the result into Lua. A [VM regression](../crates-engine/runvil-lua/src/vm.rs) observed a different entry-ID buffer despite exclusive ownership. Setup now forwards the borrowed name directly. [FirstModel](Runvil/crates-engine/runvil-lua/src/vm/FirstModel.lean) checks the single field update, including JSON null for an unresolved role. A unique object keeps its ID buffer. A shared snapshot requires a private copy. Forcing an unconditional copy breaks the proof.

## Fixed — each internal timer owned another copy of its label

[Timer setup](../crates-engine/runvil-runtime/src/execute/scheduler/tasks.rs) stored an allocated copy of `timer` even though its backing already identifies it. The Rust regression found different buffers before the fix. Timers now share a static label and keep zero section-name capacity. Workers keep their original name buffer. [TimerRegistration](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/TimerRegistration.lean) checks the label, owner, path copies and both failure paths.

## Fixed — ended chains retained the last section name

[Chain cleanup](../crates-engine/runvil-runtime/src/execute/scheduler/chain.rs) left the label buffer in every ended arena slot. A Rust regression measured 1,048,576 bytes of capacity before the fix and zero afterward. [ClearEnded](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/ClearEnded.lean) now checks that clearing the slot drops its last label handle. [Leaf](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/Leaf.lean) checks that removing it leaves inbox label lookup unchanged. Terminal events use the recorded task target.

## Fixed — ambiguity diagnostics allocated a string for every line

[Selectors](../crates-engine/runvil-markdown/src/selector.rs) and paths built a list of decimal strings before they knew whether all matches had a line number. [AtLines](Runvil/crates-engine/runvil-markdown/src/selector/AtLines.lean) checks that one missing line suppresses the entire list and that known lines keep their punctuation. For each caller the [Windows probe](Runvil/crates-engine/runvil-markdown/src/selector/line_alloc.rs) saw fresh allocations fall from 8,196 to one on 8,192 known lines, and from 8,194 to one with a trailing unknown line. The final buffer grew nine times and zero times respectively.

## Fixed — child string arguments were copied into a one-field object

[Call and spawn](../crates-engine/runvil-runtime/src/execute/context.rs) and [execute](../crates-engine/runvil-runtime/src/execute/scheduler.rs) serialized an owned string again to build its text field. The Rust regression saw a different buffer before the change and the same buffer afterward. [ChainArgs](Runvil/crates-engine/runvil-runtime/src/execute/context/ChainArgs.lean) checks transfer through the shared converter. Only the four-byte field name needs an explicit string copy.

## Fixed — inbox routing rescanned every effect for each matching chain

[The old lookup](../crates-engine/runvil-runtime/src/execute/scheduler/inbox.rs) restarted the effect iterator for every matching chain. The [counted probe](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/round_visits.py) saw 524,288 visits on a miss with 512 matching chains and 1,024 outstanding entries. One traversal now visits 1,024. Finding the lowest eligible index can take more work on early hits. [Round](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/Round.lean) checks chain priority and visit bounds under valid indexing.

## Fixed — inbox event labels scanned older chains after the answer was known

[The arena](../crates-engine/runvil-runtime/src/execute/scheduler/chain.rs) used a forward filter and last match. With 4,096 stand-in chains the Rust method compared 4,096 IDs for the newest match. Reverse selection used one comparison for that case, six for the sixth newest and 4,096 for a miss. [Leaf](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/Leaf.lean) proves the same section choice, both fallback rules and the exact comparison count.

## Fixed — ID decoding allocated a temporary copy of the path text

[ChainId](../crates-engine/runvil-engine-types/src/ids.rs) requested an owned string from Serde before parsing. A deserializer refusing that request reproduced the failure. A release probe decoding a valid million-zero JSON path requested 1,000,016 bytes before the change and 16 afterward. [ReplayKey](Runvil/crates-engine/runvil-engine-types/src/ids/ReplayKey.lean) checks the slice handoff, one word per component and arbitrary zero padding. Scratch space inside Serde and error text are separate.

## Fixed — replies copied the task path before checking for a waiter

[Reply dispatch](../crates-engine/runvil-runtime/src/execute/scheduler/inbox.rs) cloned the entire ID even on rejection or an unclaimed reply. Delivery cloned it again. The [probe](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/reply_copies.py) caught 64 copied words with no waiter. All 32 cases now pass. [DispatchReply](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/DispatchReply.lean) proves zero words for a missed wait and one path for delivery under the stated slot and clock assumptions.

## Fixed — formatting the winning key created an extra full string

[The key formatter](../crates-engine/runvil-lua/src/proxy.rs) copied a Lua string before inserting it into errors. It now writes valid runs directly, with one replacement per invalid chunk. The address regression failed before the change. A Rust allocation probe on the plain-table offer path with a 1 MiB winning key measured 2,097,417 → 1,048,841 requested bytes. [KeyText](Runvil/crates-engine/runvil-lua/src/proxy/KeyText.lean) bounds logical writes. Debug quoting and lookups requiring a string may still allocate.

## Fixed — discarded tool and prelude keys were formatted eagerly

Tools and prelude validation built descriptions during iteration, although only one could reach the caller. They now render the winning key after a successful walk. For a plain table with key 0 and 128 losing 8 KiB keys, a Rust allocation probe of the offer scan measured 1,050,839 → 2,263 requested bytes with identical error text. The probe used a plain-table view and excludes Lua allocations. [KeyDiagnostics](Runvil/crates-engine/runvil-lua/src/order/KeyDiagnostics.lean) covers error precedence and the exact rendering count.

## Fixed — comparing refused Lua keys duplicated every string

[FirstRefusal](../crates-engine/runvil-lua/src/order.rs) built a separate byte vector for each rejected string before comparing it, even if it discarded that key immediately. The selector now keeps one original key and borrows both sides of a comparison. The regression failed the byte-address check before the change. [The proof](Runvil/crates-engine/runvil-lua/src/order/FirstRefusal.lean) covers minimum selection, ties, incremental work and comparison spans. Error payloads have separate costs.

## Fixed — fanout allocated a diagnostic label for each accepted key

[Key classification](../crates-engine/runvil-lua/src/order.rs) formatted every scalar and duplicated text before member validation. The borrowed label now renders only on refusal. A Rust allocation probe using the actual classifiers measured 32,768 → 16,384 requested bytes for a 16 KiB string and zero after the change for the tested numeric and boolean keys. The address regression failed before the fix. [FanoutKey](Runvil/crates-engine/runvil-lua/src/collection/FanoutKey.lean) checks key precedence, exact index selection and the byte bound before least-error selection.

## Fixed — stalled runs copied all waiting task paths

[ChainArena](../crates-engine/runvil-runtime/src/execute/scheduler/chain.rs) cloned every waiting chain’s numeric task path before sorting it, even for duplicates. The arena lives through error construction. The list now holds one reference per waiting chain. The regression failed the address check before the fix. [InboxWaiters](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/InboxWaiters.lean) checks the resulting order, membership, bounds and stall branch.

## Fixed — task diagnostics built a temporary joined string

[The runtime](../crates-engine/runvil-runtime/src/error.rs) joined all IDs before copying that text into the final message and converting the string vector into a JSON array. [TaskFacts](Runvil/crates-engine/runvil-runtime/src/error/TaskFacts.lean) checks the shared output order and single rendering per ID. A Windows probe compiled both live-task helpers with the real task and error types. For 4,096 IDs of the form `0.1.i`, peak live requested bytes above setup fell from 342,013 to 210,125. This measurement counts a realloc as overlapping allocations.

## Fixed — stamp exhaustion cloned a discarded path

[The grant](../crates-engine/runvil-engine-types/src/emitter.rs) constructed a key for the saturated requester and immediately discarded it. Only the root failure key is needed. [Emitter](Runvil/crates-engine/runvil-engine-types/src/Emitter.lean) checks each vector clone and the full next state against the replay model. A Rust test covers a saturated child and a root with sequence space remaining. The extra copy could occur only once per run.

## Fixed — terminal events recopied owned task IDs

[Task cleanup](../crates-engine/runvil-runtime/src/execute/scheduler/tasks.rs) copied IDs again for abandonment and idle-cap events. [EventBuilders](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/EventBuilders.lean) checks the stamped handoff, including the borrowed IDs needed for explicit cancellation and leak diagnostics. With 4,096 stand-in IDs of 64 words each, the [Rust probe](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/terminal_copies.py) measured extra abandonment payload clones falling from 1 MiB to zero on shutdown and idle cleanup. A simultaneous leak report still needed 1 MiB. The probe excludes arena snapshots and provenance.

## Fixed — frontmatter line numbers could wrap

[The header scanner](../crates-engine/runvil-prompt/src/frontmatter.rs) incremented a `u32` without checking. With the loop seeded at `u32::MAX` in an isolated Rust probe, the next delimiter caused a panic with overflow checks and returned zero without them. Both now return the existing parser arithmetic error. [YamlInput](Runvil/crates-engine/runvil-prompt/src/error/YamlInput.lean) checks every count through the closing delimiter. The Rust regression exercises the shared operation at the boundary.

## Fixed — rejected prompt headers copied the entire body

[Frontmatter splitting](../crates-engine/runvil-prompt/src/frontmatter.rs) normalized the file and allocated shared section text before the header was accepted. [YamlInput](Runvil/crates-engine/runvil-prompt/src/error/YamlInput.lean) checks the borrowed ranges and deferred body cost. A Windows `Prompt::parse` probe moved a prebuilt 1 MiB body through the finder. For malformed YAML, allocation requests of at least 1 MiB totaled 1,048,592 bytes with LF and 2,097,194 with CRLF. Both fell to zero. Smaller allocations remain.

## Fixed — YAML diagnostics rewrote the wrong location

[Decode errors](../crates-engine/runvil-prompt/src/error.rs) rewrote one apparent line number. A flow sequence on line 2 reported the problem on line 1, and a key named `bad at line 1 column 9` was renamed in the message. Both regressions failed before the fix. [YamlInput](Runvil/crates-engine/runvil-prompt/src/error/YamlInput.lean) checks file alignment by retaining the opening LF. Errors at the first YAML character can now include an explicit line 2, column 1.

## Fixed — virtual directory probes copied every child name

[RoutingAccess](../crates/runvil-vfs/src/router.rs) built a set and vector of owned names for existence and metadata checks. Listings also copied duplicate and already visible names. [MountChildren](Runvil/crates/runvil-vfs/src/router/MountChildren.lean) checks the borrowed scan and exact additions. In a Windows Rust probe using the methods with a missing backend and 8,192 mounts under one shared child, allocation requests fell from 8,194 to zero for stat and 8,195 to three for list. The probe used stand-in paths and entries.

## Fixed — failed JSON fields retained unnecessary owned names

[Object conversion](../crates-engine/runvil-lua/src/json.rs) copied full key names before descending, holding all ancestor copies through a child failure. It now keeps the Lua handles for diagnostics and copies names only at insertion. [Object](Runvil/crates-engine/runvil-lua/src/json/Object.lean) checks the prefix cost and error order. With two 65,536-byte keys above a failing function, the Rust regression counted 131,073 owned key bytes before and one after, for a successful sibling.

## Fixed — JSON conversion built text for both modes

[The encoder](../crates-engine/runvil-lua/src/json.rs) formatted discarded refusals for unsupported values, unreadable views and excessive depth in debug mode. Strict conversion built unused placeholders, including on cycles. [TableWalk](Runvil/crates-engine/runvil-lua/src/json/TableWalk.lean) checks formatter calls. The Rust test makes the unused closure panic if invoked.

## Fixed — JSON failures copied the entire path at each key

[Encoder::error](../crates-engine/runvil-lua/src/json.rs) rebuilt every prefix and formatted the result again. [ErrorPath](Runvil/crates-engine/runvil-lua/src/json/ErrorPath.lean) checks the same text with one append per step. A Windows Rust probe using the method body with 127 stand-in 64-byte field names requested 1,600,461 bytes before and 29,707 after, including reallocations. Both produced 8,289 bytes. This excludes Lua and error conversion.

## Fixed — abandoning an internal timer cloned its task path

[TaskArena](../crates-engine/runvil-runtime/src/execute/scheduler/tasks.rs) used to copy every stopped task ID into the cleanup list, even though a timer abort only needs the effect ID. [Abandon](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/Abandon.lean) checks the explicit copies and ordered cleanup. The mixed-task Rust test covers a timer between two author tasks, another owner and a repeated cleanup.

## Fixed — linked finder error documentation omitted two cases

[Prompt::parse](../crates-engine/runvil-prompt/src/prompt.rs) now documents that internal errors pass through and that an empty span filename takes the listing prompt’s name without changing coordinates. [LinkFailure](Runvil/crates-engine/runvil-prompt/src/prompt/LinkFailure.lean) and [regressions](../crates-engine/runvil-prompt/src/tests/linked.rs) check existing behavior. Only the documentation changed in production.

## Fixed — copy and rename computed unused destination keys

A destination on a case-insensitive mount could allocate a lowercase suffix even when no claim ran. [ClaimKeys](Runvil/crates/runvil-vfs/src/handle/ClaimKeys.lean) checks that both key lookups now wait for admission without changing its result. [The Windows probe](Runvil/crates/runvil-vfs/src/handle/claim_key_alloc.rs) measured one 65,537-byte request before and zero after for cross-mount copy, rename and closed copy.

## Fixed — each idle-cap check collected all idle tasks

The selector now probes one past the cap with a borrowed iterator. Only overflow builds an owner set and scans for the best task. [IdleCap](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/IdleCap.lean) checks priority, exclusion and copy bounds. With 8,192 idle entries and one owner, [the Windows probe](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/idle_alloc.py) measured 262,080 → 0 requested bytes at the cap and 852,096 → 288 one over. It uses stand-in two-component IDs and sums requests including reallocations.

## Fixed — unread Lua views could exhaust the conversion heap

A list with an ignored field containing a sealed view of 50,000 values failed with 256 KiB of additional heap even though the JSON result was `[1]`. [The regression](../crates-engine/runvil-lua/src/data-tests.rs) checks this case, a marked list and a visible sibling view. [PlainCopy](Runvil/crates-engine/runvil-lua/src/data/PlainCopy.lean) checks that ignored subtrees incur their walk charges without triggering table copies.

## Fixed — a real glob result could point to a different file

On Unix, a literal `a\b` and nested `a/b` can coexist. Glob returned the first spelling, but reading it opened the second file. [The regression](../crates/runvil-vfs/src/real/tests/semantics.rs) covers both files. Listing and globbing now refuse a literal backslash in a visited directory even on nonmatches. [RealName](Runvil/crates/runvil-vfs/src/real/RealName.lean) checks rejection and canonical spelling under ordinary OS component rules.

## Fixed — a completed cancellation future retained callbacks

The old poll registered at every ancestor and left all registrations until the future itself was dropped, even for a flag already set. [Two regressions](../crates-engine/runvil-engine-types/src/cancel-tests.rs) failed with a callback still held after Ready. The future now releases the waiter on completion. [Waiters](Runvil/crates-engine/runvil-engine-types/src/cancel/Waiters.lean) checks cleanup under serialized registry operations and distinct live keys. Already detached callbacks can still run.

## Fixed — recursive policy checks rebuilt every child path

The walk now restores one scratch buffer across siblings and sorts the retained paths in place. [DescendantWalk](Runvil/crates/runvil-vfs/src/handle/DescendantWalk.lean) checks path writes, order and multiplicity. [Windows measurements](Runvil/crates/runvil-vfs/src/handle/descendant_alloc.rs) for recursive removal of 8,192 files went from 24,581 allocations and 8,214 reallocations to 16,389 and 23. These counts cover the operation on the memory backend, excluding setup. They do not measure peak memory.

## Fixed — tasks.join rebuilt the entire pending array

Every delivered member copied all remaining IDs into another table. [The regression](../crates-engine/runvil-lua/src/coro.rs) detected the change in table identity with padded and duplicate members. [JoinKeys](Runvil/crates-engine/runvil-lua/src/__impl_tasks/JoinKeys.lean) connects ordered in-place removal to the first raw spelling and all corresponding result slots. This saves one table per completed member. Selection, shifting and result slot scans still take quadratic work in the worst case.

## Fixed — fanout rebuilt its wait list per delivery

Each of n successful joins constructed a replacement Lua table, copying n(n−1)/2 survivor references in total. [The regression](../crates-engine/runvil-lua/src/coro.rs) failed on the second yield and now checks stable table identity and spawn order. [WaitList](Runvil/crates-engine/runvil-lua/src/coro/WaitList.lean) proves ordered removal. In-place deletion still shifts a suffix, so total work remains quadratic.

## Fixed — join could consume a padded task ID twice

The Engine parsed `0.00` as `0.0`, but Lua compared the original spelling to the delivered ID and waited again. [The regression](../crates-engine/runvil-runtime/src/execute/tests/waits.rs) reproduced `TaskConsumed`. [JoinKeys](Runvil/crates-engine/runvil-lua/src/__impl_tasks/JoinKeys.lean) checks the matching rule, including duplicate positions and malformed names. The first raw spelling is retained for validation.

## Fixed — ambiguous descendant names reached policy checks

A literal Unix backslash in a file name triggered a debug assertion during a recursive policy walk. In release the directory rename succeeded with a noncanonical path. [The regression](../crates/runvil-vfs/src/real/tests/semantics.rs) checks rejection before rename or recursive removal and preservation of the file. [DescendantPath](Runvil/crates/runvil-vfs/src/handle/DescendantPath.lean) proves that accepted names add exactly one unchanged component to a canonical parent.

## Fixed — ended file access could open a mount

After access ended, recursive removal or rename could surface a backend error instead of `ScopeEnded`. A refusing lazy mount reproduced it. [The regression](../crates/runvil-vfs/src/handle/tests/refusals.rs) checks both endings and zero backend calls. [ModePolicy](Runvil/crates/runvil-vfs/src/lib/ModePolicy.lean) checks refusal before descendant inspection, after earlier path and policy gates. The final admission check stays in place. Concurrent closure during a walk is outside this proof.

## Fixed — Chat staged all call references and resolved each tool twice

[Chat acceptance](../crates-engine/runvil-runtime/src/execute/scheduler/chat.rs) collected a temporary vector, built the event and resolved the same names again. It now remembers the first unknown call during reporting and checks remaining calls if a refused stamp skips reporting. [BatchReport](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chat/BatchReport.lean) relates both paths to the ordered client calls.

A release probe on 4,096 known client calls measured 8,192 binding queries falling to 4,096 and 11 allocator requests for 65,504 bytes falling to zero. This isolates iteration and a counted name predicate, excluding event construction, binding internals and the final reply.

## Fixed — Releasing a deep cancellation chain aborted the process

[CancelHandle](../crates-engine/runvil-engine-types/src/cancel.rs) allows arbitrary nesting. A release build on Linux created and polled a 100,000-link chain on a 256 KiB thread stack, then aborted with stack overflow on dropping the leaf. The same program passed after making cleanup iterative.

[Release](Runvil/crates-engine/runvil-engine-types/src/cancel/Release.lean) checks detachment before each unique parent drops, termination, preservation of shared ancestors and a bound of two active node destructors along parent edges. This excludes reentrant callbacks and makes no byte-level stack claim.

## Fixed — Counter seeding cloned live and frozen tool IDs

[The scheduler](../crates-engine/runvil-runtime/src/execute/scheduler/tool_call.rs) cloned every offered ID into temporary vectors and cloned matching adhoc bindings for membership tests. It now streams live references and gathers frozen references before updating counters, so a lookup failure cannot commit a partial selection. [CountSeeds](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tool_call/CountSeeds.lean) checks order, filtering, cache behavior and counter preservation.

An isolated release probe with 4,096 eligible three-segment IDs measured 16,385 allocation requests dropping to zero for live staging and 16,386 dropping to one 32,768-byte reference vector for frozen staging. This excludes eligibility checks, offer expansion and final map construction.

## Fixed — Offer registration allocated a lookup string per tool

[Offer registration](../crates-engine/runvil-lua/src/tools.rs) formatted each visited tool ID into a new string even when an earlier offer had already seeded it. [OfferKeys](Runvil/crates-engine/runvil-lua/src/tools/OfferKeys.lean) proves counter preservation, one retained key per new ID and a bound on rows that can require growth of a shared lookup buffer. It assumes normal String capacity behavior and canonical formatting.

A Windows release probe of the formatting and ensure loop over 4,096 three-segment IDs reduced allocator requests from 12,278 to 3 for preseeded counters and from 17,009 to 4,734 for an empty map. This excludes Lua, target discovery and fixture creation.

## Fixed — Batch readiness repeatedly scanned completed replies

For `n` calls answered in order, dispatch and completion checks visited `n(n+3)/2` slots. At 1,000 replies this was 501,500 probes before final collection. [Tool calls](../crates-engine/runvil-runtime/src/execute/scheduler/tool_call.rs) now store a pending count alongside the fixed slots. [BatchCompletion](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tool_call/BatchCompletion.lean) proves 1,001 readiness comparisons for that batch in any reply order. The count excludes guarded slot access, shrinking a partially issued batch, allocation and collecting the final result.

## Fixed — One real filesystem session could publish another writer’s bytes

After one session closed its staged file but before rename, a second session could read it, replace it or remove it using a legitimate destination name. On Windows, a paused write of A and a second write of B both succeeded, yet the first destination contained B and the second was gone. Exclusive file creation alone did not protect the interval.

[RealBackend](../crates/runvil-vfs/src/real.rs) now shares a reader-writer lock across acquired sessions and clones. Mutations serialize, even on distinct paths. [StageGate](Runvil/crates/runvil-vfs/src/real/StageGate.lean) composes guard coverage with publication and demonstrates the collision across independent locks. Independently created backends and external processes remain outside the guarantee. The default read-then-write replacement still consists of two operations.

## Fixed — Task start lost an explicit null item

A real `tasks.spawn` with `item = json.null` produced a [TaskStarted](../crates-engine/runvil-engine-types/src/event.rs) event whose item changed from `Some(Null)` to `None` after a JSON round trip. Both inputs previously wrote the same null field. The event now omits absent items and wraps every supplied value, including null. Old null fields are inherently ambiguous and now mean a supplied null.

[Wire](Runvil/crates-engine/runvil-engine-types/src/event/Wire.lean) and [Decode](Runvil/crates-engine/runvil-engine-types/src/event/Decode.lean) check the two representations and recovery assuming faithful JSON value transport. The [end-to-end test](../crates-engine/runvil-runtime/src/execute/tests/suite/args_surface-chains.rs) reproduced the loss before the fix and now passes.

## Fixed — Reading tool statistics rebuilt every ID

[Visibility checks](../crates-engine/runvil-lua/src/tools.rs) allocated a parsed ID for each row, including hidden rows. Matching borrowed Pack and full descriptor names keeps catalog precedence and avoids consulting a poisoned registry on invalid keys. [StatVisibility](Runvil/crates-engine/runvil-lua/src/tools/StatVisibility.lean) checks equivalence under canonical descriptor fields.

A release probe scanning 1,024 three-segment catalog keys reported 4,096 allocations and 112,394 requested bytes before the change and zero after. Both selected 1,024 tools. This measures only the catalog predicate, excluding key generation, Lua and error messages.

## Fixed — Catalog construction duplicated every parsed ID

[ToolCatalog::new](../crates-engine/runvil-engine-types/src/tools.rs) cloned each parsed ID and its segment strings into a temporary set while retaining another copy for output. One insertion-ordered map now owns the parsed keys through duplicate checking and moves them into the shared result. [Catalog](Runvil/crates-engine/runvil-engine-types/src/tools/Catalog.lean) proves transfer order and the exact suffix left unread on refusal. It assumes ordinary map, hashing and iterator semantics.

A release allocator probe comparing the successful construction loops on 4,096 four-segment tools measured 57,991 versus 36,889 allocations and 2,191,068 versus 1,739,706 peak live bytes above the input baseline. This includes parsing and output storage. It excludes fixture creation and allocator metadata.

## Fixed — Pack scans copied names for comparisons

[Offer expansion](../crates-engine/runvil-lua/src/vm.rs), [count seeding](../crates-engine/runvil-lua/src/tools.rs) and [render grouping and layout](../crates-engine/runvil-runtime/src/execute/scope.rs) constructed temporary Pack IDs. [Membership](Runvil/crates/runvil-types/src/tool/definition/ids/Membership.lean) proves borrowed comparison equivalent. [CatalogPacks](Runvil/crates-engine/runvil-lua/src/vm/CatalogPacks.lean) and [Grouping](Runvil/crates-engine/runvil-runtime/src/execute/scope/Grouping.lean) separate output ownership from probes.

A release allocator probe over 4,096 tools cycling through 128 eight-byte Pack names counted 524,288 allocations (4,194,304 bytes) for full scans and 264,192 (2,113,536 bytes) for first-match scans. Borrowing reduced both to zero with identical match counts and position sums. These figures isolate comparisons and exclude setup and output storage.

## Fixed - canonical paths were built twice

[Canonicalization](../crates/runvil-vfs/src/path.rs) collected borrowed segments and staged a string even when the virtual path already had its final spelling. [Path](Runvil/crates/runvil-vfs/src/Path.lean) proves direct Arc construction agrees with normalization, including refusal paths. An isolated Windows release probe of a canonical 4 KiB path went from 11 allocations requesting 40,913 bytes to one requesting 4,112. Old and new results agreed on all 390,625 eight-character paths over slash, backslash, dot, ASCII and a multibyte name character.

## Fixed - join-any allocated an intermediate result vector

[Delivery rendering](../crates-engine/runvil-lua/src/protocol.rs) allocated three slots and immediately moved all three into the four-slot reply. The [proof](Runvil/crates-engine/runvil-lua/src/protocol/DeliveryEnvelope.lean) checks a single explicit vector and the original failure table after switching the three fields to an inline array. Lua conversion and allocator internals are outside this count.

## Fixed - numeric probes allocated discarded bound diagnostics

[Numeric checks](../crates-engine/runvil-runtime/src/schema.rs) eagerly formatted every failed bound before the collector could discard it. [NumericBounds](Runvil/crates-engine/runvil-runtime/src/schema/NumericBounds.lean) now checks that the collector renders at most the remaining report slots and no speculative text. An isolated Windows release probe of four simultaneous failures inside `anyOf` followed by a successful alternative fell from four allocations requesting 84 bytes to zero.

## Fixed - native JSON duplicated the serialized payload

[Native JSON](../crates-engine/runvil-lua/src/prelude/native.rs) retained its serialized string while making another Rust copy for the slot. It now drops the JSON tree, shrinks the output buffer before creating the Lua string and moves that buffer into the slot. [NativeJson](Runvil/crates-engine/runvil-lua/src/prelude/native/NativeJson.lean) allows one relocation when shrinking. In a standalone Linux allocator probe on 4 MiB of ASCII, peak additional live requested bytes fell from 20,971,533 to 12,582,930. Shrinking happened in place on that allocator.

## Fixed - reading an adhoc Pack copied all its bindings

[Pack reads](../crates-engine/runvil-lua/src/packs.rs) cloned aliases and segmented ids, then built a second vector of rendered keys. [LiveIds](Runvil/crates-engine/runvil-lua/src/packs/LiveIds.lean) checks that sorted shared descriptors and a single reusable key produce the same ordered registry lookups. In an isolated Windows release measurement with 1,024 tools, preparing keys and equal-sized result vectors fell from 6,147 allocations requesting 191,488 bytes to 3 requesting 16,397 bytes. The probe hashed the keys instead of calling Lua.

## Fixed - speculative string checks compiled unused patterns and rendered discarded failures

A failed length check inside `anyOf` still triggered regex compilation and diagnostic formatting. [String checks](../crates-engine/runvil-runtime/src/schema.rs) now skip the regex after a failed probe and borrow formatting arguments until a message is retained. [StringChecks](Runvil/crates-engine/runvil-runtime/src/schema/StringChecks.lean) proves verdict agreement, ordered reporting and the call bounds. An isolated Windows release probe of a failed two-scalar minimum with a 2,048-letter anchored pattern and a succeeding alternative fell from 2,199 allocations requesting 1,373,495 bytes to zero. A pattern needed for the verdict still incurs regex costs.

## Fixed - stale VFS contexts corrupted the live count

A backend could save a child's acquisition context, reopen it after the last reference closed, and then decrement the live count a second time. This prematurely ended a parent session in a [regression test](../crates/runvil-vfs/src/handle/tests/refusals.rs). [Release](../crates/runvil-vfs/src/handle/scope.rs) now closes the identity under the attachment lock. A late join can still read the clock. [References](Runvil/crates/runvil-vfs/src/handle/scope/References.lean) checks both lock orders and rollback.

## Fixed — estimating a conversation cloned its projected messages

[Compaction](../crates-engine/runvil-lua/src/compactors.rs) built the entire outgoing history just to estimate its size. Both consumers now share [borrowed turns](../crates-engine/runvil-lua/src/projection.rs). [Estimate](Runvil/crates-engine/runvil-lua/src/compactors/Estimate.lean) checks equivalent totals and fallback under its codec assumptions. In isolated Linux allocation measurements four 1 MiB text records went from 15,729,760 bytes requested to zero, four replay items from 4,195,424 to zero, and a 1 MiB argument plus 1 MiB reply from 2,099,311 to 200. These totals exclude input setup and do not measure peak memory.

## Fixed — mounted operations rebuilt canonical paths

[Routing](../crates/runvil-vfs/src/router.rs) repeated canonicalization even when the backend needed the original path. [Mount paths](Runvil/crates/runvil-vfs/src/router/MountPaths.lean) checks root reuse and the shorter suffix for nested mounts, including both arguments to copy and rename. A pointer identity regression failed before the fix. Debug builds still validate newly owned suffixes.

## Fixed — formatting a section address duplicated every escaped title

[Section paths](../crates-engine/runvil-runtime/src/section_path.rs) built a temporary string for every name and copied it into the result. The [canonical path proof](Runvil/crates-engine/runvil-runtime/src/section_path/Canonical.lean) checks direct output sizing and title boundaries. With the destination preallocated, a release probe over six 4 KiB titles went from six temporary allocations requesting 26,625 bytes to zero, with identical output.

## Fixed — direct tool calls could bypass an unavailable Pack

An Engine caller could supply an undeclared Pack marked unavailable alongside its catalog tools. Named offers refused it, but lookup exposed its object and a direct call emitted a tool request. [Requirements](Runvil/crates-engine/runvil-runtime/src/execute/context/Requirements.lean) now rejects this conflict at startup. An absent roster entry remains distinct from explicit unavailability. [Pack objects](Runvil/crates-engine/runvil-lua/src/packs/Objects.lean) assumes the VM uses the checked inputs for the run.

## Fixed — walking a view copied and discarded its refusal label

[View lookup](../crates-engine/runvil-lua/src/proxy.rs) converted a function-backed view’s label to a Rust string even when a traversal needed only the table. [Views](Runvil/crates-engine/runvil-lua/src/proxy/Views.lean) checks zero label conversions over repeated walks. A diagnostic still converts the label once.

## Fixed — lazy prose could deadlock on a global lookup

[Rendering](../crates-engine/runvil-lua/src/prose.rs) held the live `sys` lock across Lua lookup. A metamethod reading `sys` or an indirect read of `prose` could wait on its own lock. Both hangs reproduced. The [callback proof](Runvil/crates-engine/runvil-lua/src/prose/Memo.lean) checks that the guard drops before rendering, with no publication on failure. The shared snapshot splits only on a changed model field during model selection.

## Fixed — native cancellation ignored the first handle

[SectionVm](../crates-engine/runvil-lua/src/vm.rs) promised first install wins. A second install replaced the handle visible to [native callbacks](../crates-engine/runvil-lua/src/prelude/native.rs) alone. Both missed and spurious cancellations reproduced. [Shared polling](Runvil/crates-engine/runvil-lua/src/hardening/Cancellation.lean) now uses one slot for native, main and coroutine checks.

## Fixed — live Lua walks copied string keys on every scan

[Iteration](../crates-engine/runvil-lua/src/iteration.rs) copied every key into a position on every `next` call, plus each non-nil cursor. [LiveNext](Runvil/crates-engine/runvil-lua/src/iteration/Next.lean) counts `(n + 2) × total key bytes` for a fixed table and zero position bytes after borrowing. A warmed release allocator probe over 128 held 4 KiB keys measured 16,640 allocations requesting 65 MiB versus zero for classification and comparisons. The walk still scans the table on every call.

## Fixed — failed Lua library transfer stranded an active load

The [loader](../crates-engine/runvil-lua/src/require.rs) incremented depth before mlua converted the returned vectors. A memory error could skip the Lua guard, leave a started load without an outcome and block later jumps. The [regression](../crates-engine/runvil-lua/src/tests/require/reports.rs) exposed an unmatched start with 34,816 bytes of headroom. Rust now builds the three Lua tables directly and arms the [guard](../crates-engine/runvil-lua/src/__impl_require.lua) before returning. [Lean](Runvil/crates-engine/runvil-lua/src/require/Load.lean) checks the activation boundary and restoration under successful Lua cleanup. Retry and a later jump pass.

## Fixed — a bounded read of every line duplicated the file

[Line selection](../crates/runvil-vfs/src/handle.rs) copied a trimmed slice even when it owned the entire selected file. A bounded plain read spanning the file now truncates in place. A partial read still owns only the excerpt. The [regression](../crates/runvil-vfs/src/handle/tests/perform.rs) checks buffer identity and CRLF. [Lean](Runvil/crates/runvil-vfs/src/handle/PlainLines.lean) checks the selected text and explicit payload copies given valid range boundaries.

## Fixed — unchanged Lua failures copied all their text before returning it

[Address normalization](../crates-engine/runvil-lua/src/error.rs) built an output even when returning the original. Runtime labels could trigger another copy. The same borrowed iterator now sizes the result first and writes only on a change. [Lean](Runvil/crates-engine/runvil-lua/src/error/Rendering.lean) rejects both an unchanged-path allocation and omitting the label from the reservation. With 1 MB of unchanged text the isolated release scan requested zero bytes, down from 1 MB. With 50,000 address-bearing parts it requested 1,550,004 bytes once, down from 4,194,280 over 18 allocations. Changed text is scanned twice.

## Fixed — compaction grouped the same conversation three times

The [planner](../crates-engine/runvil-lua/src/compactors.rs) grouped records to discard, grouped the survivors, then grouped the input again to check whether anything changed. It also cloned entire batches to build rewrite candidates. [Discard](../crates-engine/runvil-lua/src/compactors/prune.rs) now takes one reference per survivor from borrowed slices. The [proof](Runvil/crates-engine/runvil-lua/src/compactors/Discard.lean) checks the ordered result, including newly adjacent stray tools. Extra references and lost results break the proof. For 10,000 two-record exchanges, a release probe of grouping requested 946,336 bytes over 10,013 allocations instead of 2,444,256 over 30,017 with everything kept. With everything discarded it requested zero bytes instead of 1,280,000. These counts exclude estimation and later passes.

## Fixed — a missing mounted file could name an existing file elsewhere

Reading `/m/sub/missing` through two mounts reported `/missing` even when the latter existed. The [router](../crates/runvil-vfs/src/router.rs) now restores each prefix on the backend's absolute error path, including the mount root. It keeps the error kind, payload and free-form detail. The [regression](../crates/runvil-vfs/src/router-tests.rs) failed before the change. [Lean](Runvil/crates/runvil-vfs/src/router/MountedError.lean) checks operation errors through cached and new sessions, nested paths and canonical round trips. A missing prefix fails the proof.

## Fixed — returning a store error allocated another path

[Store access](../crates/runvil-vfs/src/handle.rs) owned the backend error but constructed a new path on all 19 path-bearing variants. Removing the leading slash in place reuses that allocation. The [regression](../crates/runvil-vfs/src/handle/tests/store.rs) failed on the previous code. [Lean](Runvil/crates/runvil-vfs/src/handle/RelativeError.lean) checks the existing error semantics, buffer identity and the six detail or reason cases. Rooted details can still allocate during replacement.

## Fixed — JSON sorting duplicated each string key before checking output size

[Table traversal](../crates-engine/runvil-lua/src/json.rs) stored owned sort positions alongside retained keys. Every string key copied its bytes before output encoding. Sorting the retained keys directly shares [the same ordering](../crates-engine/runvil-lua/src/order.rs), including invalid UTF-8. [Lean](Runvil/crates-engine/runvil-lua/src/json/Keys.lean) checks the explicit copy count, ordering and reference limit. Sorting now classifies each compared key on demand. CPU time and Lua reference operations remain outside the bound.

## Fixed — merging fragments copied discarded metadata and retained text twice

[Projection](../crates-engine/runvil-lua/src/projection.rs) cloned the first record when merging a turn and copied its contents again into wire blocks. One turn now builds outgoing blocks directly and moves the text prefix. [Lean](Runvil/crates-engine/runvil-lua/src/projection/Fragments.lean) checks ordering and explicit byte copies. Charging a second prefix copy fails the proof. A release comparison of 100,000 five-record histories matched. A 1 MB text plus 1 MB URL case with 8 KB local metadata requested 2,001,122 bytes across five allocations, down from 4,009,004 across eleven. These counts exclude input construction and measure allocation requests, not peak residency.

## Fixed — repeated linear scans of the waiting spawn queue

[Admission](../crates-engine/runvil-runtime/src/execute/scheduler/admission.rs) searched every queued spawn for each missing holder. [SpawnOrder](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/SpawnOrder.lean) checks the sortedness needed for binary search without an auxiliary index. In an isolated release probe, 10,000 absent queries against 10,000 queued IDs took 47.2 ms before and 0.225 ms afterward. This measures membership alone.

## Fixed — failed Windows rename changed an empty destination

[The Windows backend](../crates/runvil-vfs/src/real/windows.rs) removed the destination before renaming and attempted to recreate it on failure. With the source locked, the original modification time was lost. [RealAccess](../crates/runvil-vfs/src/real.rs) now requests [one host rename](Runvil/crates/runvil-vfs/src/real/RealRename.lean). Windows regression tests check unchanged metadata on refusal and replacement after unlocking. Host filesystem guarantees remain external.

## Fixed — rebuilding both vectors for each pruning pass

[The pruning passes](../crates-engine/runvil-lua/src/compactors/prune.rs) cloned the unit vector and every nested batch even with no changes. In two passes over 10,000 short exchanges the release probe saw 20,002 allocations and 800,000 bytes before and zero after. [TrimBatches](Runvil/crates-engine/runvil-lua/src/compactors/TrimBatches.lean) checks the exact visits and change signal. Changed records still need separate ownership from the source.

## Fixed — serializing whole messages into temporary strings for short excerpts

[The summary encoder](../crates-engine/runvil-lua/src/compactors/prompt.rs) copied unmodified text and built a full JSON string before truncating. [Encoding](Runvil/crates-engine/runvil-lua/src/compactors/Encoding.lean) checks the retained prefix bound across arbitrary writes. The encoder still finishes serialization so a later error keeps the previous fallback behavior.

## Fixed — completed native iterators retained Lua tables

[Table walks](../crates-engine/runvil-lua/src/prelude/native.rs) pinned the data and key snapshot after exhaustion. After 100 completed walks of 1,000 integers, a release probe measured 908,928 additional Lua bytes after GC before the change and no growth afterward. [IteratorSnapshot](Runvil/crates-engine/runvil-lua/src/prelude/native/IteratorSnapshot.lean) checks reference release. A fixed-size token entry remains for repeated end checks.

## Fixed — nested reasoning tags exposed hidden summary text

[Summary filtering](../crates-engine/runvil-lua/src/compactors/prompt.rs) stopped at the first closing tag, exposing the rest of an outer block. The [scan proof](Runvil/crates-engine/runvil-lua/src/compactors/Sanitize.lean) tracks both tag depths and permits emission only outside both blocks. Unclosed blocks hide the remaining text.

## Fixed — quadratic removal of answered tool IDs

[Projection](../crates-engine/runvil-lua/src/projection.rs) searched and retained a shrinking vector for each tool result. Reversing 10,000 replies in a release probe took 313–417 ms before and 4–5 ms after, with 502,720 and 356,048 bytes allocated respectively. [Pairing](Runvil/crates-engine/runvil-lua/src/projection/Pairing.lean) checks reply order independence and a linear bound on map probes. Each unique borrowed key now carries a flag.

## Fixed — a stale Lua mark could release another call’s handles

[Native frames](../crates-engine/runvil-lua/src/prelude/native.rs) reused generations. A prior call’s mark released a later string. [ArenaTokens](Runvil/crates-engine/runvil-lua/src/prelude/native/ArenaTokens.lean) checks ordered IDs, mark separation, prefix validity and refusal. The regression now gets ErrMisuse and can still read the current string. Tokens are opaque and vary with issuance order. One loaded Engine image has 2⁶³ − 1 tokens and refuses further issuance on exhaustion.

## Fixed — quadratic transcript sizing during progressive compaction

[Summary planning](../crates-engine/runvil-lua/src/compactors/prompt.rs) formatted every unit after changing just one. For n positive units and no fit, it could make 3n² measurements. [Shrink](Runvil/crates-engine/runvil-lua/src/compactors/Shrink.lean) checks at most 4n − 1 measurements with one cached size per unit, assuming representable sums. Final rendering is separate.

## Fixed — parent preparation could step above a mount

[Parent creation](../crates/runvil-vfs/src/real.rs) followed virtual depth after resolving a shorter real path. A test simulating a vanished mount reproduced directory creation above it. All five callers now supply the root. [Parents](Runvil/crates/runvil-vfs/src/real/Parents.lean) checks that probes, creation and rollback are limited to proper descendants. This does not close races with concurrent filesystem changes.

## Fixed — discarded original argument copies during successful elision

[Pruning](../crates-engine/runvil-lua/src/compactors/prune.rs) cloned a complete message and its output before replacing the old arguments. [ClientBlocks](Runvil/crates-engine/runvil-lua/src/compactors/ClientBlocks.lean) checks the new ordered handoff across messages. A release probe of a single 3 MB call without provider output fell from 3,001,672 allocated bytes to 947. Separate owned Lua and provider views still require their own final payloads.

## Fixed — native field keys retained for an entire call

[Named field operations](../crates-engine/runvil-lua/src/prelude/native.rs) pushed intermediate keys to the handle arena. In a release probe, 10,000 missing reads and 10,000 scalar writes grew one live slot to 20,001. The same operations now keep one slot. [FieldKeys](Runvil/crates-engine/runvil-lua/src/prelude/native/FieldKeys.lean) bounds retained results and their cached bytes.

## Fixed — speculative tool argument copies on unchanged batches

[Elision](../crates-engine/runvil-lua/src/compactors/prune.rs) rebuilt every eligible JSON argument before deciding to keep the original. A protected 3 MB string took 3,000,754 allocated bytes before and 32 after in the release probe. [The proof](Runvil/crates-engine/runvil-lua/src/compactors/Elision.lean) checks exact agreement of the scan and builder, including nested protected keys. This covers unchanged calls.

## Fixed — native field operations and callable objects received nil

[The Lua Host](../crates-engine/runvil-lua/src/prelude/native.rs) evaluated helper chunks before supplying arguments. Userdata reads and writes and calls to tables and userdata failed in a release reproduction. Direct mlua operations now receive the resolved target and arguments. [NativeDispatch](Runvil/crates-engine/runvil-lua/src/prelude/native/NativeDispatch.lean) checks the handoff and return count.

## Fixed — copying tool text just to replace it

[Pruning](../crates-engine/runvil-lua/src/compactors/prune.rs) cloned the entire record before replacing its content. A release probe of the same 3,000,000-byte result measured 3,002,643 bytes allocated before and 2,643 after, with identical output. [Clip](Runvil/crates-engine/runvil-lua/src/compactors/Clip.lean) checks that the original content is absent from the clone sources.

## Fixed — discarded set of child lists on successful Markdown lookups

[Section selection](../crates-engine/runvil-lua/src/markdown.rs) built a hash set of child pointers even after the last step. [The loop proof](Runvil/crates-engine/runvil-lua/src/markdown/Sections.lean) now requires exactly one fewer set than successful path steps, and checks which pointers reach the next step.

## Fixed — staging exposed the destination before rename

[The real backend](../crates/runvil-vfs/src/real.rs) could open the requested destination itself for staging if its missing leaf matched the next temporary name. A regression observed the file before rename. [Staging](Runvil/crates/runvil-vfs/src/real/Staging.lean) now checks a different leading dot count for every suffix. Unusual filesystem aliases and concurrent replacement remain outside this proof.

## Fixed — rebuilding every statistics key for one lookup

[Stats](../crates-engine/runvil-lua/src/tools.rs) copied the whole view per read and iterator step. Lookups now borrow keys and each hit in a walk owns only its result key. An isolated 10,000-counter Pack sum used 10,001 allocations before and zero after. [Proof](Runvil/crates-engine/runvil-lua/src/tools/Stats.lean) covers ordering and distinct result keys. Pack iteration may still scan all counters per step. Parsing, Lua and error messages are separate costs.

## Fixed — Lua diagnostics missed the last representable line

[Chunk line translation](../crates-engine/runvil-lua/src/program.rs)
overflowed before subtracting one. A public compile probe with a
second-line error starting at 4,294,967,294 reported that first line.
The [proof](Runvil/crates-engine/runvil-lua/src/program/AbsoluteLine.lean)
checks every positive start, including a valid result of 4,294,967,295.

## Fixed — discarded keys on seeded counter updates

[Tool call counters](../crates-engine/runvil-lua/src/bindings.rs)
allocated an owned ID even on a hit. The
[proof](Runvil/crates-engine/runvil-lua/src/bindings/Counts.lean)
counts one ID copy on first use and none on reseeding or increments.
An allocation probe of 10,000 calls on an existing `web/fetch` key
dropped from 90,000 requested bytes to zero for each operation.

## Fixed — retaining every converted JSON line

[The encoder](../crates-engine/runvil-lua/src/json.rs) kept every JSON
tree while writing a second representation. The
[proof](Runvil/crates-engine/runvil-lua/src/json/EncodeLines.lean)
bounds complete rows held by the visitor and checks failure precedence.
An isolated optimized probe with 10,000 four-field rows and stubbed error
wrappers reduced peak additional Rust allocation from 7,729,070 to
1,688,592 bytes. Sorting keys still sets the peak for integer rows.

## Fixed — prompt body errors used byte columns

[Body locations](../crates-engine/runvil-prompt/src/error.rs) reported
column 7 for the exclusive end of `## 猫` at EOF. The
[public contract](../crates/runvil-types/src/error.rs) requires 5.
[The proof](Runvil/crates-engine/runvil-prompt/src/error/BodySpan.lean)
relates arbitrary UTF-8 boundary offsets to scalar counts and checks
overflow. The regression reproduced the mismatch through `Prompt::parse`.

## Fixed — a temporary vector for each type-list check

[Schema validation](../crates-engine/runvil-runtime/src/schema.rs) collected
all type names before looking for a match. The
[proof](Runvil/crates-engine/runvil-runtime/src/schema/TypeList.lean)
checks early success, refusal wording and probe behavior. An optimized
probe on 10,000 integers with type list `["integer", "null"]` went from
10,001 allocations totaling 640,007 bytes to one seven-byte path buffer.
The same held with a late match.

## Fixed — a diagnostic path allocation per array element

[Schema validation](../crates-engine/runvil-runtime/src/schema.rs) built
a new path even for valid items. The
[proof](Runvil/crates-engine/runvil-runtime/src/schema/ArrayPaths.lean)
checks reuse against fresh formatting. An optimized probe of 10,000 valid
integers dropped from 10,000 allocations requesting 80,000 bytes to one
request for seven bytes. This excludes construction of the JSON input.

## Fixed — redundant ordered glob readers

[Claim pruning](../crates/runvil-vfs/src/handle/claims.rs) skipped
glob patterns. The regression reached the real pruning threshold and kept
three readers where two sufficed. It now keeps unseen readers plus one
ordered representative per scope and pattern. The
[proof](Runvil/crates/runvil-vfs/src/handle/claims/PatternReaders.lean)
preserves conflict selection against competing writes. Spare map capacity
is outside the bound.

## Fixed — temporary task and store selector strings

[Request parsing](../crates-engine/runvil-lua/src/protocol/parse.rs)
now borrows the Lua text until a field needs ownership. The
[proof](Runvil/crates-engine/runvil-lua/src/protocol/parse/RequestText.lean)
checks task ID handoff and all eight store routes. Warmed release probes
saved one allocation per request, including invalid IDs and operations.

## Fixed — temporary name segments on the Pack reference path

[Pack references](../crates-engine/runvil-engine-types/src/packs.rs)
built an owned global name before checking its shape and copying its
parts again. [Borrowed validation](Runvil/crates-engine/runvil-engine-types/src/names/GlobalName.lean)
preserves the first invalid field. A release Serde JSON probe of
`acme/web` went from five allocations to two. A 20 KB input of repeated
`a/` ending in an empty field went from 10,019 to six, including errors.

## Fixed — extra title copy during Markdown level shifts

[Rendering](../crates-engine/runvil-markdown/src/render.rs) now borrows
ATX titles, fallbacks and single-part setext titles. The
[proof](Runvil/crates-engine/runvil-markdown/src/render/Shifted.lean)
counts one content write to the output in these cases. Joining several
parts still requires a buffer.

## Fixed — temporary vectors for single Lua values

[Protocol parsing](../crates-engine/runvil-lua/src/protocol/parse.rs)
wrapped one value in a vector only to take its first item. The
[proof](Runvil/crates-engine/runvil-lua/src/protocol/parse/ScalarReturn.lean)
preserves the distinction between argument and return failures. In a
warmed release probe each operation dropped one 40-byte allocation for
both nil and integer input.

## Fixed — deep copies while recording model decisions

[Recording](../crates-engine/runvil-engine-types/src/model_checks.rs)
reserialized the already owned requested options and details into a new
JSON tree. The [test](../crates-engine/runvil-runtime/src/execute/tests/model_decisions.rs)
caught a different pointer for nested text. [Lean](Runvil/crates-engine/runvil-engine-types/src/model_checks/Decision.lean)
checks direct moves, bypass without history and invalid-outcome reporting.
The recorder owns its own replay policy.

## Fixed — copying seed text before checking it

[The seed decoder](../crates-engine/runvil-engine-types/src/seed.rs)
requested an owned string. With unescaped JSON, a release allocation probe
measured 64 bytes for a valid input and 1,000,221 for a million-digit
refusal. Borrowed decoding reduced these totals to zero and 261 bytes.
[Lean](Runvil/crates-engine/runvil-engine-types/src/seed/Wire.lean)
checks the wire contract and visitor input copies. The parser may need
scratch storage for escapes.

## Fixed — quadratic enum declaration scans

[The declaration loop](../crates-engine/runvil-prompt/src/args.rs)
compared 49,995,000 pairs for 10,000 distinct choices. In a local release
membership probe with equal-length strings, five-run medians were 193 ms
for scanning and 0.38 ms for an ordered index. For four choices scanning
took 32 ns and the index 247 ns. [Lean](Runvil/crates-engine/runvil-prompt/src/args/Choices.lean)
checks a maximum of 120 linear candidates for up to 16 choices. Larger
lists use a temporary ordered index and move the values into the result.

## Fixed — cloned every decoded enum string

[Argument declarations](../crates-engine/runvil-prompt/src/args.rs)
borrowed the list only to clone each string and drop the originals.
The [buffer regression](../crates-engine/runvil-prompt/src/args-tests.rs)
now passes in declaration order. [Lean](Runvil/crates-engine/runvil-prompt/src/args/Choices.lean)
checks the owned handoff and the first refusal, assuming typed scalar projection.

## Fixed — copied each required name during argument declaration

[The required set](../crates-engine/runvil-prompt/src/args.rs) cloned
every name before dropping the input. The [regression](../crates-engine/runvil-prompt/src/args-tests.rs)
observed a different buffer. Moving the name into the set returns an
equal displaced key for the duplicate error. [Lean](Runvil/crates-engine/runvil-prompt/src/args/Schema.lean)
checks ownership on successful and refused declarations.

## Fixed — copying an owned tool result before dispatch

[Lua dispatch](../crates-engine/runvil-lua/src/dispatch.rs) cloned
owned tool output on every success. On a 65,536-byte result each script
path dropped from 13 allocations requesting 132,709 bytes to 12 requesting
67,173. [Lean](Runvil/crates-engine/runvil-lua/src/Dispatch.lean)
checks ownership and trust with the existing disabled envelope policy.
A granted script event still needs its own payload.

## Fixed — enum refusal built a temporary list of strings

[Argument validation](../crates-engine/runvil-prompt/src/args.rs)
formatted each allowed value separately, collected those strings and
joined them into another string. The [scalar proofs](Runvil/crates-engine/runvil-prompt/src/args/Scalars.lean)
now check direct writes against the joined spelling and count zero
intermediate choice strings. The caller still receives every choice in order.

## Fixed — real glob matched a parent instead of requiring a descendant

[Real traversal](../crates/runvil-vfs/src/real.rs) returned `/a`
for `/*/**` even when `/a` was a file. The memory backend excluded it.
Only interior recursive wildcards may skip the slash without consuming
a component. [Lean](Runvil/crates/runvil-vfs/src/real/Reachable.lean)
checks component transitions and agreement with the byte matcher for
that pattern. A local three-level tree probe agreed across 1,168 comparisons.

## Measured — registration costs (historical)

The former `runvil-plugin` registry scanned installed IDs in order to
reject conflicts, including unavailable Packs. The retired Lean models
counted 49,995,000 ID comparisons to install 10,000 distinct Packs from
empty, and a local release probe took about 459 ms for 10,000 prepared
descriptors and 18 μs for 20. Declaration conversion also copied text
before refusal: with two 65,536-byte fields, duplicate registration
requested 131,678 bytes from a declaration or 518 from a prepared
descriptor. Registration now lives in
[host-plugins](../crates-plugin-runtime/host-plugins/src/set.rs), outside the
`runvil-plugin` Lean extraction set.

## Fixed — retaining discarded branch diagnostics

[anyOf and oneOf](../crates-engine/runvil-runtime/src/schema.rs) built
lists of messages just to test whether each was empty. A failing branch
reserved four slots before the fix and zero afterward. The
[collector](Runvil/crates-engine/runvil-runtime/src/schema/Validation.lean)
keeps a failure bit, and the [decision proof](Runvil/crates-engine/runvil-runtime/src/schema/Branches.lean)
preserves the verdict and exact match count assuming the same prefix of
checks. Individual reasons can still be formatted before the push.

## Fixed — undeclared keys broke diagnostic limits

[Schema errors](../crates-engine/runvil-runtime/src/schema.rs) repeated
arbitrary undeclared keys, including line breaks, in ad-hoc tool replies.
A key with controls and 4,096 Unicode letters reproduced it. Both rejecting
and recursively validating additional properties now use an escaped preview
of 40 source characters. [Lean](Runvil/crates-engine/runvil-runtime/src/schema/ExtraField.lean)
bounds the key contribution assuming Rust debug escapes, checked by
[exhaustive test](../crates-engine/runvil-runtime/src/schema-tests.rs).
The full key is still used to validate the value.

## Fixed — duplicating decoded path steps

[Step construction](../crates-engine/runvil-markdown/src/path.rs)
copied an already decoded title. For a 5,000-byte name, release allocation
counts fell from three to two. Reuse retained 8,192 bytes instead of
5,000. [Lean](Runvil/crates-engine/runvil-markdown/src/path/FinishTitle.lean)
bounds retained capacity in the String model. A one-byte title followed
by a 5,000-digit index retained just one byte in the probe.

## Fixed — intermediate escaped title

[Path spelling](../crates-engine/runvil-markdown/src/path.rs) chained
two replacements. For a 5,000-byte ASCII title a release allocation probe
counted two allocations requesting 10,000 bytes in total, now one requesting
5,000. [Lean](Runvil/crates-engine/runvil-markdown/src/path/EscapeTitle.lean)
checks requested size and round trips for nonempty trimmed titles.

## Fixed — sorting ignored JSON keys

[Object validation](../crates-engine/runvil-runtime/src/schema.rs)
collected and sorted unknown keys even for `additionalProperties: true`.
The regression observed four temporary slots before the fix and zero
afterward. [Lean](Runvil/crates-engine/runvil-runtime/src/schema/AdditionalKeys.lean)
checks the work bound and the exact keys for rules that inspect them.

## Fixed — intermediate strings per substitution

[Prose substitution](../crates-engine/runvil-runtime/src/subst.rs)
rendered each value into a new string and copied it again. The
[adapter](Runvil/crates-engine/runvil-runtime/src/subst/extract_replacement.py)
rejects the former Rust body. The new [writer](Runvil/crates-engine/runvil-lua/src/collection/Append.lean)
writes into the destination. [Lean](Runvil/crates-engine/runvil-runtime/src/subst/Replacement.lean)
checks the bytes and explicit scratch cost across arbitrary successful lookups.

## Fixed — reallocation for relative glob names

[Handle](../crates/runvil-vfs/src/handle.rs) copied a rooted result
to remove its first slash. The buffer identity test caught this separately
from root mount routing. [Lean](Runvil/crates/runvil-vfs/src/handle/RelativeGlob.lean)
accounts for the in-place suffix shift and checks that only one slash is removed.

## Fixed — copied schemas during render validation

[Render validation](../crates-engine/runvil-runtime/src/execute/scope.rs)
regrouped the offers by cloning each descriptor and its schema. A pointer
identity test failed on that path. [Lean](Runvil/crates-engine/runvil-runtime/src/execute/scope/Grouping.lean)
checks identical ordering with no descriptor clones during validation.
The outgoing request still needs to own its descriptors.

## Fixed — mount key copied on every lookup

[Routing access](../crates/runvil-vfs/src/router.rs) now borrows
the prefix on lookup and only clones it to cache an acquired session.
First success costs a second map lookup. [Lean](Runvil/crates/runvil-vfs/src/router/MountCache.lean)
bounds the per-key copy cost until close. The [Rust probe](Runvil/crates/runvil-vfs/src/router/mount_alloc.rs)
observed one 65,537-byte request on each of refusal, retry and hit before
the fix. Only the successful retry made one afterward.

## Fixed — rebuilding root mount glob results

[Routing](../crates/runvil-vfs/src/router.rs) rejoined the root
prefix even though the paths were already correct. [Lean](Runvil/crates/runvil-vfs/src/router/RootGlob.lean)
checks unchanged paths and buffer identity. The [regression](../crates/runvil-vfs/src/router-tests.rs)
failed on both result pointers before the fix. Nested mounts still need prefix translation.

## Fixed — Markdown line overflow at a caller-supplied starting line

[`parse_body`](../crates-engine/runvil-markdown/src/parse.rs) could panic
in debug or wrap a line number in release. The [regression](../crates-engine/runvil-markdown/src/parse-tests.rs)
uses `usize::MAX` and two lines below it. [Lean](Runvil/crates-engine/runvil-markdown/src/parse/BodyLines.lean)
checks saturation at the maximum with exact positions up to that point.
The ordinary parser starts at line one.

## Fixed — temporary tool references on Chat replay

[Chat admission](../crates-engine/runvil-runtime/src/execute/scheduler/chat.rs)
collected a temporary tool-reference vector. It now serializes the offered
slice in place. [Lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chat/ReplayInput.lean)
checks sequence and failure behavior for both replay inputs, assuming
standard Serde delegation. The [regression](../crates-engine/runvil-runtime/src/execute/scheduler/chat-tests.rs)
includes empty and repeated offers.

## Fixed — temporary message references on replay

[MessageList](../crates-engine/runvil-lua/src/messages.rs) built another
vector of references to the entire history for each replay check. Serde
now reads the existing vector directly. [Lean](Runvil/crates-engine/runvil-lua/src/messages/Replay.lean)
checks the same element sequence and zero temporary reference slots,
including across growing histories. The old compiled path fails the bound.

## Fixed — argument guide accepted null for a required default

The [guide](../help/reference/args.md) incorrectly said explicit null always
takes the default. [Lean](Runvil/crates-engine/runvil-prompt/src/args/Traversal.lean)
and the [Rust cases](../crates-engine/runvil-prompt/src/frontmatter-tests-args-check.rs)
agree that required fields reject explicit null. A missing required field
can take its default. Runtime behavior was already correct.

## Fixed — quadratic sibling title checks

[Section construction](../crates-engine/runvil-prompt/src/sections.rs)
scanned all earlier siblings for each distinct name. A map now borrows
titles for the duration of one level. [Lean](Runvil/crates-engine/runvil-prompt/src/sections/Siblings.lean)
checks one insertion per reached title and the first duplicate’s two lines.
The 10,000-section release probe below fell from 228 to 14.2 ms median.
This trades a vector for hash buckets. Hash probe costs remain outside the proof.

## Fixed — repeated line counting from the start of the prompt

[Headings](../crates-engine/runvil-prompt/src/sections.rs) and
[blocks](../crates-engine/runvil-prompt/src/fence.rs) rescanned earlier
text for source positions. Ordered cursors now count just the intervening
bytes. The [proof](Runvil/crates-engine/runvil-prompt/src/sections/Lines.lean)
covers advances and extra prose queries. A release probe on 10,000 short
flat sections fell from 2,656 to 228 ms median across nine warm runs.
This measures that input only. This run predates the sibling fix.

## Fixed — Pack prelude text copied into every declaring prompt

[Prelude](../crates-engine/runvil-engine-types/src/packs.rs) now keeps the
Pack ID and Lua text together in one shared allocation. A Windows x64 debug
probe with 32 clones of 1 MiB and a three-byte ID went from 64 allocations to
zero during cloning. Creation added one 56-byte allocation in this build
and retains the original string capacity. [Lean](Runvil/crates-engine/runvil-engine-types/src/packs/Prelude.lean)
tracks ordering and copied payload, excluding Lua compilation.

## Fixed — Pack roster cloned for every linked prompt

[Startup](../crates-engine/runvil-runtime/src/execute/context.rs) duplicated
the entire roster and its vendor and refusal strings for the main prompt
and every linked prompt. Each now takes one shared reference when a roster
exists. The [proof](Runvil/crates-engine/runvil-runtime/src/execute/context/Roster.lean)
tracks identity and reference counts. The [regression](../crates-engine/runvil-runtime/src/execute/context-tests.rs)
failed on the old implementation even with no declared Packs.

## Fixed — full scratch copy during path normalization

[`canonicalize`](../crates/runvil-vfs/src/path.rs) replaced every
backslash before splitting, copying even slash-only input. It now splits
directly on either separator. [Lean](Runvil/crates/runvil-vfs/src/Path.lean)
checks equivalent segments and no scratch copy. Invalid paths still need
their original text for diagnostics. A mixed-separator regression covers both outcomes.

## Fixed — copying an origin for a rejected store view

[`Store::view`](../crates/runvil-vfs/src/handle.rs) copied the caller's
label and file before scope and backend approval. It now defers the copy until
both accept. The [proof](Runvil/crates/runvil-vfs/src/handle/StoreView.lean)
counts the UTF-8 payload bytes on each path. The [regression](../crates/runvil-vfs/src/handle/tests/refusals.rs)
checks both refusals and successful origin transfer.

## Fixed — collecting every pending call for an existence check

[Chat and inference](../crates-engine/runvil-runtime/src/execute/scheduler/chat.rs) used to collect all pending references
before checking emptiness. The [borrowed iterator](../crates/runvil-types/src/inference/exchange.rs)
keeps client calls in provider order. [Lean](Runvil/crates/runvil-types/src/inference/Exchange.lean)
checks that the probe stops at the first client call or visits every block
once if there is none. Result exchange, name collection and Lua record
construction also consume the iterator directly.

## Fixed — tool-call report cloned the whole event batch

[Chat reporting](../crates-engine/runvil-runtime/src/execute/scheduler/chat.rs) built an owned batch, then
[the emitter](../crates-engine/runvil-engine-types/src/emitter.rs) deep-copied it and discarded the original.
Rust tests check the vector and nested JSON buffer addresses and skip the
builder on refusal. [Lean](Runvil/crates-engine/runvil-engine-types/src/emitter/ToolCalls.lean) checks one
argument clone per call on success, retained separately by the original
completion and the report. Refusals build no event batch.

## Fixed — discarded model-turn strings

[Model reporting](../crates-engine/runvil-runtime/src/execute/scheduler/chat.rs) cloned the entire assembled reasoning
string for a thinking event and allocated a temporary finish label. The
event now takes the original buffer. [The Rust pointer test](../crates-engine/runvil-engine-types/src/emitter.rs)
failed on the borrowed path and passed after transfer. [Lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chat/ModelTurn.lean)
counts zero extra reasoning copies on ordinary success and one for a
successful debug response. Finish labels are copied only for emitted fields.
This excludes assembling the initial strings.

## Fixed — library paths copied for refused events

[Library reporting](../crates-engine/runvil-engine-types/src/emitter.rs) used to copy the path before the sink
granted a stamp. [The standalone allocation test](Runvil/crates-engine/runvil-engine-types/src/emitter/library_alloc.rs)
observed one path-sized allocation at exhaustion and one after closure.
Both fell to zero. [Lean](Runvil/crates-engine/runvil-engine-types/src/emitter/LibraryLoad.lean) checks the three phases
and the one required copy on success. The test file includes build instructions.

## Fixed — unused labels for prose sections

[Section parsing](../crates-engine/runvil-prompt/src/sections.rs) scanned headings and allocated a Lua
diagnostic label even for pure prose. [The location proof](Runvil/crates-engine/runvil-prompt/src/Location.lean)
now counts no such work for prose. With n distinct headings and k sections
containing Lua, the label search performs k × n comparisons and k formats.
This remains quadratic when every heading needs a label. The count excludes
sibling checks, line offsets and the Lua compiler. In matched debug builds,
parsing 1,000 prose sections with distinct 13-byte titles went from 6,110
allocation requests to 4,110. This counts reallocation as a new request.

## Fixed — unused live-task IDs during cleanup

[Task settlement](../crates-engine/runvil-runtime/src/execute/scheduler/tasks.rs) built a second vector of child
IDs even when callers discarded it. [The cost proof](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/Settlement.lean)
now checks zero diagnostic pushes on failure, abandonment and shutdown.
A successful owner still reports every qualifying ID in order. The count
excludes the arena snapshot and the IDs cloned into events.

## Fixed — file cloned before destination validation

[The memory backend](../crates/runvil-vfs/src/memory.rs) cloned a
source file before discovering a directory or file ancestor at the destination.
[The copy proof](Runvil/crates/runvil-vfs/src/Memory.lean) now requires exactly one payload clone
on successful distinct copies and none on refusals or self-copies. In a
Windows debug run, four rejected copies of a 64 MiB file raised the peak
working set above its seeded level by about 64 MiB before the fix and
12 KiB afterward. This measurement illustrates one workload. The proof
counts explicit payload clones and excludes path strings and allocator costs.

## Fixed — second message buffer during shutdown

When a run ended without a main queue, [inbox handling](../crates-engine/runvil-runtime/src/execute/scheduler/inbox.rs)
moved each late message into a new deque. At the last push it held at least
twice the batch length in string slots. The text bytes were never cloned.
[The transfer proof](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/Staged.lean) checks reuse of the staged
buffer under Rust's vector-to-deque conversion contract. The pointer
regression failed before the fix and passed afterward. An existing queue
may still grow. The proof excludes tree nodes and allocator overhead.

## Fixed — repeated replay keys at the per-task limit

The original emitter saturated its 32-bit counter. In a release build,
calls 4,294,967,296 and 4,294,967,297 on a single root emitter both
returned task 0, sequence 4,294,967,295. Lean identified the collision
in [the raw allocation rule](Runvil/crates-engine/runvil-engine-types/src/Emitter.lean).
The [public Rust regression](Runvil/crates-engine/runvil-engine-types/src/replay_limit.rs) now checks every
ordinary position from zero, the single terminal report and refusal of
further stamps. It passed without seeding the counter.

The [shared sink](../crates-engine/runvil-engine-types/src/emitter.rs)
allows 4,294,967,295 ordinary events and effects combined per task.
The next request closes emission for the entire run. Only the root's
failure gets a key, using the reserved position if necessary. The run
returns `stamp_limit_exceeded` (706) after outstanding withdrawals have
been answered. Rejected deliveries are returned unread.

[The refinement proof](Runvil/crates-engine/runvil-engine-types/src/emitter/Limit.lean) relates every finite
sequence of extracted Rust grant decisions to this stop rule. No key
repeats, even during shutdown. The [result gate](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Finished.lean)
preserves the failure code. This assumes serialized calls, the root
task at path 0 and the sink publishing each granted key as specified.
Mutex behavior, Lua interruption, scheduler teardown and the Harness
are outside the proof. [Run tests](../crates-engine/runvil-runtime/src/execute/tests/provenance-exhaustion.rs)
exercise the boundary with injected counters.

## Effect and round ID limits

**Conditional proof. No observed failure.** From zero, each successful
effect issue spends a distinct ordinary stamp. With a stable emitter task
per chain, the arena and stamp limits give at most (2³² − 1)² issues,
even with shared tasks. Successful model requests pay for their own round.
A [live Render reply](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Rounds.lean) can spend the earlier issue only once.
[Both writers](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/EffectSources.lean)
use chain emitters. [RoundGuard](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/RoundGuard.lean)
derives at most one unpaired direct attempt and space for both next increments.
[GrowingArena](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/GrowingArena.lean)
links completed writes to their stamps as chains are added. It assumes
sink order, fixed emitter identities outside pushes, genuine Render receipts,
accurate callback attribution and sticky cancellation visible after refusal.
The [isolated table](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Issue.lean)
has no guard at `u64::MAX`.

## Cancellation waiter identity requires a fresh key

[Waiter registration](../crates-engine/runvil-engine-types/src/cancel.rs)
uses a 64-bit incrementing key. An outstanding registration spanning a
full cycle of 2^64 creations can lose its callback to a new waiter.
[Waiters.lean](Runvil/crates-engine/runvil-engine-types/src/cancel/Waiters.lean) proves the exact period and
models the displacement. No runtime collision was observed. The wake
guarantee assumes distinct live keys.

## Fixed — store ownership before a refused stamp

[Store dispatch](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/StoreDispatch.lean)
now opens the view before requesting a stamp, preserving error precedence.
At the limit the local view drops without copying the owner path, allocating
an Arc or publishing an effect. A granted request still owns both.
The [regression](../crates-engine/runvil-runtime/src/execute/tests/provenance-exhaustion.rs)
checks access error priority and the granted and refused paths.

## Observations that do not establish defects

* A failed [delivery batch](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/Messages.lean)
  still attempts later messages. It reports the first error and retains
  the resulting state. Retrying the whole batch could repeat work.
* The message event returned to the caller and the queued message both
  own text. [The delivery proof](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/Deliver.lean)
  counts one explicit clone per accepted body, independent of the backlog.
  A refused body moves to unread recovery without a payload clone.
  This serves two lifetimes. Allocation counts and peak memory remain unmeasured.
* Unsupported translations, opaque callbacks and unproved code are
  [coverage gaps](README.md). They provide no evidence of a runtime failure.

## Run the full counter regression

The [Rust regression](Runvil/crates-engine/runvil-engine-types/src/replay_limit.rs)
uses the public root emitter. It drops each stamp after checking it.
This optional test takes several minutes and runs outside the normal suite.
From the worktree root in Bash, use a temporary Cargo package.

```sh
mkdir -p lean/.tools
d=$(mktemp -d lean/.tools/replay.XXXXXXXX)
cp Cargo.lock "$d/"
cat > "$d/Cargo.toml" <<'EOF'
[workspace]
[package]
name = "replay-limit"
version = "0.1.0"
edition = "2024"
[dependencies]
runvil-engine-types = { path = "../../../crates-engine/runvil-engine-types" }
[[bin]]
name = "replay-limit"
path = "../../Runvil/crates-engine/runvil-engine-types/src/replay_limit.rs"
EOF
cargo run --release --manifest-path "$d/Cargo.toml"
```
