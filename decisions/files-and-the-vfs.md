# Files and the VFS: design decisions

## Why a prompt has files

Sections discard their Lua VMs. Passing JSON through `var` works for structured values, but a pipeline often wants to inspect both the Markdown evidence and the result derived from it. Writing each stage to a new file makes both visible at one breakpoint. This is a convention, not a prohibition on overwrites.

Keep the [store primitives](../docs/engine/store.md) composable. Timestamps would introduce nondeterminism. A unique anchor lets a model edit without computing offsets, and inclusive line bounds avoid off-by-one errors from translating an end line into a count. Reject ambiguous path spellings before a backend can interpret them as a different file.

## Authority and identity

The Host chooses mounts for tools. The Engine reuses the same filesystem machinery for prompt memory because it needs the same identity and claims logic. Holding a `Store` gives authority over it; holding a `ScopeHandle` controls access lifetimes. Both stay outside the facades so the scheduler alone manages that authority.

### A store call is one `Access` call on a view of the calling chain's store

For each `store` call the Engine derives a store view from the calling chain's store and the calling chain's `Access`. The view is the only way into a store. It is a second `Access` with the chain's identity and scope, and its operations reach that store alone. It checks each path against the store's path rules and gives error paths back in the form the caller wrote.

The store follows this rule: it offers a subset of the operations of the VFS. A store is a value of its own, where it could have been a mount of a handle, because one scope has to hold many stores. A child prompt that `execute` runs gets a store of its own, and it runs in its caller's scope under its caller's identity. The owner's rule: "prompts passed to execute or execute_async should get their own store which is completely isolated from the caller's store. they cannot see each others' paths or claims."

### One vocabulary for the record

Store operations and tool requests both become file effects. Use bytes at the common boundary so binary tool writes and text writes share one implementation. Keep idempotent deletion distinct from strict removal: a replay must know whether a missing target was supposed to fail. Closed operation and outcome enums force recording and execution to change together.

### Virtual paths have one POSIX form on every operating system

A virtual path is rooted and uses forward slashes on every operating system. An `Access` canonicalizes each path when it receives it, so the policy, the claims table, and the backend see one spelling. A path without a leading `/` is relative to `/`.

A glob pattern can use 1,024 bytes as written. A slash the caller writes counts toward that limit. The root slash that the VFS adds to a relative pattern does not, so a relative name at the limit still matches itself.

With one canonical form, only `RealBackend` translates a path to the operating system's form. Case is significant. A claims table has an exception: below a rooted real mount on Windows and macOS it compares paths in lowercase, because a false conflict fails safe. That exception is unused while the Host's files are unchecked, because a store is memory (see Identities and conflicts).

### Mounts stay fixed

Immutable routing makes a handle cheap to clone. The longest matching prefix selects storage. Expose the directories above a mount so callers can discover it, and restore its prefix on errors so callers see their own paths. A glob stays on the selected mount.

The synchronous boundary reflects the underlying file and memory operations, not a limitation of Lua. Keep bytes at the backend and text operations above it.

## Isolation without an extra namespace

The owner's reason: "Every prompt starts with a, a memory store that's completely empty. And that's the only type of store there is. And it doesn't map to any file system path in the virtual file system." With the store closed to the outside, a run's result depends only on its prompt, its arguments, and the answers to its effects.

The owner holds the parts of this rule with different confidence. Data enters a run as its arguments and leaves as its result, and the owner is sure of that: "we don't want to use the store as a way of getting data in and out of the prompt from the host", and "Using the argument list and using the return value instead of the input and output files, that was definitely the right move." Keeping the store out of reach of a model's file tools is less certain. The owner made that choice for `execute`: "The problem with execute is that the prompt that we're calling needs to map itself into the virtual file system, and I couldn't think of a place to put it." The owner's view of the choice: "it was a big simplification that was useful for execute. I'm not sure that it was the right one." A prompt can give a model access to its store today with an adhoc tool whose handler calls a `store` function ([Tools and Packs](tools-and-packs.md)). That keeps to the rule that a tool's files are the files of the handle: the handler is the prompt's own Lua and makes an ordinary `store` call on its chain's store, where the file access of a Pack tool reaches the handle alone. The owner does not want that to become the way a model reaches the store, and is against a second set of tools for it: "There's no reason to make a separate set of store tools. That just burdens the model." The owner's rule is that a model that reaches the store uses the file tools it already has, because "We want as few tools as possible" and "Models already know how to use Bash." That would put the store inside the file system that a tool sees, which the design in this section rules out, so it is a change that is still to be designed.

Each `execute` gets fresh memory and claims even when two fanout arms invoke the same prompt. They can write the same relative name without conflicting. Calls and tasks inside one execution share its store. Isolation stops at the store: Pack tools still reach the run's mounts.

### Protect publication and link identity

Rooted content operations confine resolved targets to the chosen directory. Removing a link must act on the link itself or it would delete the target. Publishing through a temporary sibling and rename keeps a failed write from truncating the original.

Sessions acquired from the same real backend, including its clones, can read concurrently. A mutation has exclusive access until it finishes, including publication and cleanup. This keeps another session from seeing a temporary file or replacing it with its own data. Independently created backends and programs that access the directory directly do not share this protection.

### A mount is for storage that answers quickly, and a remote system is a tool's job

A Host may mount any backend, a slow one included. Every file operation holds its run until the backend returns, so a run that works on a network drive, or in a folder that a cloud service syncs, waits for that storage, and its stop and its cancel wait with it. A feature that needs a timeout, a retry, a sign-in, or a rule for storage that goes away is a Pack's tool, which the Harness can drop while it waits ([Tools and Packs](tools-and-packs.md)).

The owner's rule for slow storage: "we should allow it, but if the performance suffers, then it suffers." For a remote system: "If you want to access those remote systems, then you need to do it through MCP". The tool then decides, in the owner's words, "what do you do if the volume goes offline, like in the middle of it".

## What a run may read and write

### Each handle has one policy, which answers Allow, Deny, or Ask

Ask about canonical paths before admission and stop at the first refusal. An editor mode is one policy implementation, not part of the storage machinery. It governs the Host's handle, not prompt memory.

A copy and a rename are asked as what they are made of. Each asks about its source and then about its destination under its own kind, `Op::Copy` or `Op::Rename`, and then about its source as `Op::Read` and about its destination as `Op::Write`. The first refusal ends the operation with the source and the destination as they were. A policy that refuses reads under a path is the plain way for a Host to keep a model from a file, and a copy or a rename out of that path would otherwise hand the content over. The same holds for a policy that refuses writes under a path and a copy or a rename into it. The questions under the operation's own kind come first, so a policy that treats a copy or a rename as one kind of change, as `ModePolicy` does, gives its own verdict and its own reason for it. The questions about the source of a rename leave `Op::Delete` out, so a policy that refuses deletes so that every file is kept can still allow a move. The questions name the two paths of the operation alone, whatever is under them: a rename of a directory moves everything in it, so a policy that guards a path must also refuse a rename of each directory above that path. `StrReplace`, the replacement of a text in a file, is asked the same way: about its path as `Op::Write`, and then as `Op::Read`, because it reads the file and its failure tells how many times the text occurs. A policy that refuses reads under a path therefore refuses a replacement there, and the failure is that refusal in place of a count. A policy is asked about the canonical path of each operation as written, preserving its letter case and whatever a link on that path leads to. Where a backend follows a link, as `RealBackend` does for a target inside its root, an operation through a link under an allowed path reaches a file under a guarded one. On case-folding file systems (Windows and macOS), a denylist policy guarding paths below a `RealBackend` mount therefore compares paths case-insensitively so an alternate spelling does not bypass the rule.

The model reads the `Deny` text, and a person would read the `Ask` text. A tool of a library Plugin receives both answers as one file error of the C contract, of kind `RV_FILE_ERROR_DENIED`, with the policy's text. One policy for a handle is enough, because a Host that needs a richer system can combine its rules inside a single `Policy` object. A Host's policy ends at its handle, because a policy decides what a run's tools may do to the files of the handle, and the store is the run's own memory, outside every handle.

### An operation sink observes every admitted operation of its handle

A Host installs a callback, the operation sink, with `VfsRefBuilder::on_op`. The handle calls it once for each path of an operation that it admitted: one that its own policy allowed in every question, from a run and a tool call that are both still under way. A handle that is mounted inside it can still refuse the operation afterward. Each call has the operation kind, the canonical path, and the `Origin` of the access, a label with a file and line. A copy or a rename has two paths, so two calls under its own kind are one copy or one rename, and the policy may have allowed more questions than the sink shows. A store is outside the handle, so the sink observes the file operations of tool calls, and a `store` call passes it by.

Each store operation is an effect instead: the Harness sees it before it runs, and the run's record holds it.

## Identities and conflicts

### Each operation belongs to an identity, and a conflict in a store ends the run

Every `Access` has an `ExecId`, the identity of one serial thread of execution: the main walk, a task, or a tool call. Each store has a claims table, which records which identity read or wrote which path of that store. When two identities use one store path, at least one of them writes, and the two are unordered, the second operation fails with `VfsError::Conflict`. The Engine then ends the run with the error code `determinism` and abandons the suspended chain, together with any `pcall` around the call.

A lock on the backend makes such a pair of accesses memory-safe, and the claims table refuses the second one all the same. The owner's reason: "It's safe, but it's not correct because that's non-deterministic behavior. That means replay is not going to work right."

### The claims check applies to a store alone, and the Host's files are unchecked

The claims check belongs to a store alone, so an operation on the files of the run's handle runs whatever the other identities have read or written, and whoever asked for it: a model's tool call, or the prompt's own `tools.call`. Two tasks that work on one file both succeed. A writer in one task goes ahead beside a reader in another, and the later write is the content. That holds for every handle that a Host builds, so two runs over one handle, and the Host's own access beside them, share its files in the same way.

The owner's reason: "maybe the determinism error should only apply to store operations? and we should otherwise try to behave like regular harnesses, so that two subagents which conflict on file access can just work it out". On the prompt's own `tools.call`, the owner's words: "I think I am ok with Lua's own tools.call on Host files being unchecked. We can always put it back in later." The store is the prompt's own memory, and every party in it is the prompt's Lua, so the check stays there. The Host's files are the outside world: with a real folder mounted, another program can change a file, and a claims table knows the run's own identities alone.

The record of a run stays whole all the same, because each operation that a tool asks for through the files of its call is a recorded effect that the Harness performs in order (see the entry on a tool's file request). A gap is known. A tool that edits a file as a read followed by a write can lose an edit that another task makes between the two ([runvil-plugin-std issue 4](https://github.com/cppalliance/runvil-plugin-std/issues/4)). The list of operations has `StrReplace`, which replaces a text in one step, and a Rust Pack can ask for it. The C contract lacks a function for it, so it is out of reach of the tools of `std` and `bash`.

The claims code stays in `runvil-vfs` with its tests, and only that crate can make a handle check claims, which a store does. A check on the Host's files can therefore be added in that crate.

### Happens-before order decides whether two accesses to a store conflict

Each identity has a vector clock. Fork and join are methods of `ScopeHandle`, which `runvil-vfs` exposes only through its internal helper module for the Engine scheduler (`acquire_scope` and `ScopeHandle` are omitted from the three public facades, beside `Store`). `ScopeHandle::spawn` forks a child identity, and the fork orders everything the parent did before it ahead of the child's first operation. `ScopeHandle::join` merges a child's clock into its owner's, and the owner may then read what the child wrote to the store. The Engine forks at each task spawn and joins at each delivery of a task's result ([Tasks and fanout](tasks-and-fanout.md)).

The ordering test is the one that the FastTrack race detector uses, and with it a verdict depends only on the structure of the program. A claim that lasted for the life of its identity would make the verdict depend on which model call returns first.

### A read claims the whole region it observes

Where claims are checked, `read` and `exists` claim a path, `glob` claims its pattern, and `list` claims a directory's children. A write claims its path and each parent directory it may create. A `glob` therefore conflicts with an unordered write of a matching file, whichever runs second. Two unordered writes below one new directory pass.

A rename claims both the source and destination trees and the parents it may create at the destination. A reader can observe a moved file under either name, so a store view checks all these claims before recording any of them.

A `glob` or an `exists` that runs before a sibling task creates a matching file has to conflict as well, because its result would otherwise depend on timing. The claims are stricter than some cases need. That extra strictness is deterministic, and a missed conflict would be nondeterministic.

### A scope is one acquire and its forks, and the run closes its scope at `Done`

`VfsRef::acquire` starts a scope: a new identity plus every identity later forked from it. Accesses in two live scopes are always unordered, so in one store a write in one scope conflicts with an overlapping access in the other. A backend that wraps another backend passes the `AcquireContext` of `Vfs::acquire` on as it received it, so a wrapped `VfsRef` joins the caller's scope.

A run is one scope, which the Engine starts through the internal `acquire_scope` helper on the run's handle. A store view joins the scope of the `Access` it comes from and records its claims in the store's own claims table, so the forks, joins, and ends of the scope order store operations. Each store's claims are its own, even under one identity, and every claim of a run is in a store. The Engine closes the run's scope when the run ends: each store's table then ignores the scope's claims, and an `Access` of the scope, a store view included, refuses each operation with `ScopeEnded`.

The scope bounds what a run can do: once it is closed, every access of the run refuses to change a file of the handle or of a store. A store view joins its caller's scope so that the identities of the run's chains order its `store` calls.

### A tool call works under its own identity, which the Engine ends with the call

The Engine forks an identity for each Pack tool call. The identity's `Access` is rooted at `/` of the run's handle and reaches the files of that handle alone, and every file operation of the call runs on it ([Tools and Packs](tools-and-packs.md)). The Engine holds the `Access` itself and passes it only in the `Vfs` effect that it issues for each request of the call, and the Harness performs the operation on it. A tool asks for each operation, through the Rust API or the C contract, and the `Access` stays with the Engine and the Harness. When the Harness answers the call or the Engine aborts it, `ScopeHandle::end_access` joins the identity into the calling chain, and every later operation through that `Access` fails with `ScopeEnded`. When the run's result is decided, the Engine abandons every task that is still live ([Tasks and fanout](tasks-and-fanout.md)), so a call that a task, or a `call` or `execute` chain under that task, still awaits ends as any aborted call does, with its identity ended at once. The Engine leaves the identity of every other open call to the close of the run's scope, as `Run::step` returns `Step::Done`: such a call is one that the main walk, or a `call` or `execute` chain under the main walk, still awaits. The Engine withdraws both kinds of call with every other outstanding effect, and the Harness skips or aborts each withdrawn effect and answers it `Dropped`. The Engine ends the identity because a file operation of a call that it aborted could otherwise still run.

The claims check belongs to a store alone, so each operation of a tool call runs whatever another access has read or written (see the entry on the claims check). A failure of one, such as a path that is absent or a policy's denial, goes to the tool alone, and its Pack decides how to answer the call. The Engine ends a run for a conflict only in the answer to a `store` call.

### A tool's file request is a `Vfs` effect, which the Harness performs and records

A tool asks for a file operation and waits for the outcome. A Rust Pack's tool asks through the files of its call, and a library Pack's tool asks through a file function of the C contract, which the loader passes on through the files of the call ([Tools and Packs](tools-and-packs.md)). The Harness reports the request to the Engine, the Engine issues a `Vfs` effect under the call's identity, the Harness performs and records it, and the tool goes on with the answer ([The Engine](engine.md)). A request is a tool's one way to the run's files, so the record holds every file operation of a tool. The owner's rule: "every VFS operation that's performed by a tool has to turn into an effect in the engine."

The reason is the record. The owner's questions about a tool that performs its file operations itself: "how's replay gonna work? How are we gonna do replay? How are we gonna handle debugging?" One ordered record of a run exists only if the Harness sees every effect and every answer ([The Harness and the Host API](harness-and-host.md)).

## Errors

### A failed `store` call raises a Lua error value of kind `store`

In that value, `err.kind` is `store`, `err.reason` is the variant's tag, and `err.path` is the path as the prompt wrote it. An anchor failure adds `anchor` and `count`, and an invalid path adds `rule`. A `pcall` catches the value, and an uncaught failure ends the run with the error code of its reason, such as `not_found`. A wrong argument type raises an error of kind `lua`.

An error has a form for each reader: Rust code matches the variant, Lua code branches on `err.reason` and the fields, and the model reads the message.

## Running a store call, and persistence

### Each `store` call is one `Vfs` effect, which the Harness performs inline

A `store` function yields its operation, and the Engine issues one `Effect::Vfs` for it ([The Engine](engine.md)). The Harness performs the effect at once, before it waits for any other effect. The Engine reports an event for each call, such as `VfsWriteSucceeded`, which names the section and omits the path and the store. The `Vfs` record names the store and the operation, and the answer records its outcome.

The Harness performs the call inline because file operations are synchronous by design: the storage underneath is synchronous, so a `Vfs` effect is one blocking call, and the run waits for the operation. The owner's reason: "all file I/O synchronizes the, the harness, and that's in line with our design." The Harness performs the operation through the effect's view and lets the view go once the effect is answered, so its way to the store lasts for that one effect. It answers every `Vfs` effect of a step this way and then steps the run once. VFS operations run one at a time, in the order the Engine issues them, whether a `store` call or a tool's request asked for each.

Store operations are effects for the owner's reason: "We want to be able to debug prompts and replay them and see how the contents of the store evolves". Replay repeats the calls against fresh memory stores and checks the answers, so later Lua code sees the rebuilt files.

The `store` functions stay in the Engine. Serving them from a tool would only restructure the code to make the Engine smaller, and in the owner's words, "This has nothing to do with capabilities." The owner's verdict on serving them from a tool: "That turned out to be not a good idea". Turning the store into a tool was more work, in the owner's words "to turn it into a tool and to create all the rigmarole", and the store is part of the language: "It just needs to be a language feature." The owner's rule is that a feature that is deeply part of the language stays in the Engine.

### A receipt is not a snapshot

A path may occur in several stores. Record the owning chain for a store operation and the enclosing effect id for a tool request, so the journal can associate each change with the right execution.

### Replay supplies tool receipts and inspection reconstructs known files

The journal saves the observed tool file result alongside the receipt. Replay keeps the enclosing call pending, reports its child requests to the Engine in order and supplies the recorded receipts, errors or drops. The saved tool answer settles the call. This skips the tool, external backend and file policy for the recorded work. A byte count alone cannot recover a file's contents.

`Journal::outputs` reads files saved at the end or clean pause. `Journal::materialize` applies confirmed changes through a chosen record count, even inside a call. Prompt stores start empty and are indexed by chain. Tool output is evidence of changes, not a copy of a mounted directory. For example, an append to an unknown existing file can leave its contents unavailable. New operations on a real mount see the files there now.

The journal checks confirmed store changes with the same path rules as the live store. It accepts only the line reader's exact reasons for `invalid_range` when restoring a recorded failure. Export to disk applies additional portable naming rules because the destination may interpret a virtual name as a device. For example, `CONIN$.txt` survives completion, inspection and abandonment, but export refuses it on every platform.
