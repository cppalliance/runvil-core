//! The C contract every Plugin entry point follows, library or linked.
//! `runvil_plugin.h` declares it for C and C++, and the `runvil-plugin-sys`
//! crate mirrors it for Rust; `cargo xtask header` writes the header from
//! the crate's source, comments included, so the two never disagree.
//!
//! A Plugin is one entry point, with the shape of `runvil_plugin`. A
//! library Plugin exports it under that name; a linked Plugin has the same
//! shape under any name.
//!
//! # The contract
//!
//! - Every call passes an [`RvCall`] that names a verb and carries
//!   `resources`: the Host's environment for this operation as UTF-8 JSON
//!   object text (defaulting to `{}`), lent only for the entry call. The
//!   Plugin copies what it keeps. Preparation captures `RV_PACK_NEW`'s
//!   snapshot and reuses it across `RV_PACK_PREPARE` polls; a tool call
//!   captures step 1's snapshot and reuses it across later steps.
//!   Teardown, help, restore, and replay receive `{}` without consulting
//!   live readers. Because resources can hold secrets, never log them or
//!   quote them in errors.
//! - The Plugin owns
//!   five opaque pointers: `plugin` for the load, `plugin_host` for one
//!   Host attachment, `plugin_run` for one execution, `pack_run` for one
//!   Pack in that execution and `tool_call` for one tool call. The Host
//!   stores and returns these pointers without reading through them.
//! - [`RvHost`] holds only what is true on every call: the contract version
//!   the Host speaks. Each function a Plugin may call back belongs to one
//!   verb and sits in that verb's arguments struct, behind `call->args`,
//!   beside the `ctx` pointer it takes first. The one exception is
//!   `wake`, which sits in the [`RvWaker`] of a tool call, beside the
//!   `ctx` of that waker, and takes that `ctx`.
//! - Strings are a pointer plus a length, UTF-8, not NUL-terminated. Each
//!   string a Plugin passes has a limit in bytes, which one of the
//!   `RV_MAX_` constants names, and a longer string is a misuse. The
//!   bytes a Plugin passes for a file have such a limit too.
//! - A struct, a string, or a run of bytes that one side passes to the
//!   other is valid only until the function it was passed to returns. The
//!   receiver copies what it keeps. The answer to a file request stays
//!   valid for the whole step that receives it, as the section on files
//!   says. What the `ctx` of a tool call's waker points at stays valid
//!   until the Plugin is unloaded, as the section on threads and lifetime
//!   says.
//! - Verb names follow `RV_<OBJECT>_<ACTION>`. Libraries open and close;
//!   Plugins load and unload.
//!
//! # Verbs
//!
//! - [`RV_PLUGIN_LOAD`] (1), with an [`RvLoadArgs`]: makes the Plugin
//!   instance and sets `call->plugin`, names the Plugin once with
//!   `describe_plugin`, and inserts each of the Plugin's Packs with
//!   `insert_pack`.
//! - [`RV_PLUGIN_UNLOAD`] (2), with no arguments: frees `call->plugin`.
//! - [`RV_PACK_NEW`] (3), with an [`RvPackNewArgs`]: makes one run's
//!   instance and sets `call->pack_run`. A static Pack lists its tools
//!   and returns [`RV_OK`]. A dynamic Pack returns [`RV_PENDING`] with a
//!   non-NULL instance and no tools or metadata.
//! - [`RV_PACK_PREPARE`] (14) uses the same arguments with empty Pack
//!   and preparation strings. The Host sends the first poll immediately,
//!   later polls after a wake, one at a time. The Plugin may wake during
//!   the poll. Only the final successful poll publishes tools and metadata.
//!   The Host may abandon preparation with [`RV_PACK_DELETE`] between
//!   polls. The Plugin then cancels outstanding work and frees the instance.
//! - [`RV_PACK_DELETE`] (4), with no arguments: frees `call->pack_run`.
//! - [`RV_TOOL_CALL`] (5), with an [`RvToolCallArgs`]: runs one step of a
//!   tool call on `call->pack_run`.
//! - [`RV_TOOL_CANCEL`] (6), with no arguments: frees `call->tool_call`,
//!   the state of a tool call the Host has abandoned.
//! - [`RV_PACK_OBSERVE_REPLAY`] (15), with an [`RvPackObserveReplayArgs`]:
//!   restores private state from one recorded tool answer after the Host
//!   has accepted it and before a live continuation can use that state.
//!   Only the owning catalog entry's `observe_replay` flag opts in. A
//!   render cannot opt in a new tool or alter a catalog tool's flag.
//!   Each matching answer is observed once per reconstruction, including
//!   errors and dropped calls. The Plugin validates and admits local work
//!   promptly, without waiting, doing I/O or calling the live tool. It
//!   returns [`RV_OK`] or refuses restoration. Any other status also stops
//!   replay. The saved answer never changes.
//! - [`RV_PACK_RENDER`] (7), with an [`RvPackRenderArgs`]: lends one run's
//!   instance of a Pack the tools a section offered from it and the model
//!   that will read them, and lists the tools the model is shown, with
//!   `add_tool`.
//! - [`RV_PACK_OPEN`] (8), with an [`RvPackOpenArgs`]: runs one Pack
//!   instance's native prelude in a section VM, setting globals on the
//!   prelude environment `env` through the [`RvLua`] table. A Pack with no
//!   native prelude answers [`RV_ERR_UNSUPPORTED`].
//! - [`RV_PACK_HELP`] (9), with an [`RvPackHelpArgs`]: queries only the
//!   loaded Plugin. An empty `tool` requests Pack Markdown via `set_help`
//!   and generic schemas via `add_tool`. A named tool requests only its
//!   authoring notes via `set_help`. A Plugin may answer [`RV_ERR_UNSUPPORTED`]
//!   or [`RV_OK`] with no callbacks when it has nothing to document.
//! - [`RV_HOST_ATTACH`] (10), with an [`RvAttachArgs`]: attaches one Host
//!   to the loaded Plugin and may set `call->plugin_host`.
//! - [`RV_HOST_DETACH`] (11), with no arguments: frees `call->plugin_host`.
//! - [`RV_RUN_BEGIN`] (12), with an [`RvRunBeginArgs`]: begins one execution
//!   on an attachment and may set `call->plugin_run`.
//! - [`RV_RUN_END`] (13), with no arguments: frees `call->plugin_run`.
//!
//! A Plugin answers a verb it does not know with [`RV_ERR_UNSUPPORTED`].
//! [`RV_PLUGIN_UNLOAD`], [`RV_HOST_DETACH`], [`RV_RUN_END`],
//! [`RV_PACK_DELETE`] and [`RV_TOOL_CANCEL`] return [`RV_OK`], and the
//! Host ignores their status.
//!
//! # Hosts and executions
//!
//! - A load can serve several Hosts, even with gaps between attachments.
//!   Each Host attaches once per Plugin, including one with zero Packs.
//!   It begins a run at the first eligible Pack of each execution. All
//!   that Plugin's Packs in the execution share this run. Concurrent
//!   executions of the same prompt get separate runs.
//! - Attach and begin return promptly. Each may decline via `refuse`.
//!   A rejected attachment affects only that Host. A rejected begin
//!   affects all that Plugin's Packs in this execution.
//! - The Host passes back the same attachment and run on Pack creation,
//!   render, open, tool steps, cancel and Pack deletion. Stateless Plugins
//!   return [`RV_OK`] with NULL pointers and still receive teardown calls.
//!
//! # Packs
//!
//! - A Plugin inserts each of its Packs once, while it loads, with an
//!   [`RvPackInfo`] that names the Pack, describes it, and optionally
//!   supplies `lua_prelude`, Lua source run in each section VM of a prompt
//!   that declares the Pack. The Host
//!   makes one instance of a Pack for each run that holds the Pack, with
//!   [`RV_PACK_NEW`], and frees the instance with [`RV_PACK_DELETE`] when
//!   the run ends.
//! - For each section VM of a prompt that declares a Pack under `uses:`,
//!   the Host sends [`RV_PACK_OPEN`] to the run's instance of the Pack,
//!   passing the Pack's prelude environment `env` and the [`RvLua`] table.
//!   When the Pack also has a `lua_prelude`, that Lua chunk runs after
//!   [`RV_PACK_OPEN`] in the same environment. Every field set on `env`
//!   becomes a global in the section VM once both finish.
//! - An instance's catalog tools are the ones it adds during
//!   [`RV_PACK_NEW`] or [`RV_PACK_PREPARE`], and they stay fixed for the run. A render may list
//!   other tools for a model, as the section on renders says. The Host
//!   forms each tool's id from the Pack's id, which is the second segment
//!   of the Pack's name, and the tool's name: the tool `fetch` of the Pack
//!   `acme/url` is `url/fetch`.
//! - [`RV_PACK_NEW`] runs while the Host prepares a run, so it returns
//!   promptly: it does not block and does no I/O. What is costly to make
//!   belongs in the Plugin instance, which every run shares.
//! - [`RV_PACK_HELP`] can run before any Host attaches. It needs only
//!   `call->plugin`, returns promptly, does no I/O and keeps nothing.
//!   Call `set_help` at most once with up to [`RV_MAX_HELP`] bytes of
//!   UTF-8 Markdown. Describe capabilities independently of the model.
//!   A dynamic Pack can explain its tools in prose. For generic schemas
//!   use `add_tool` with the same validation as [`RV_PACK_NEW`], which
//!   runs only for execution. Named tool notes supplement the schema.
//! - At render time a Plugin may shorten tool descriptions for a smaller
//!   context window or adapt metadata to the model. Keep the catalog
//!   schema for a retained name. Render-only names are model-specific.
//!   A render requires an offered catalog tool, which may be `model_only_call`.
//!
//! # Renders
//!
//! - A tool a Pack lists in [`RV_PACK_NEW`] is a catalog tool: the Host's
//!   scripts call it by its id, a prompt offers it by that id, and its
//!   input schema is the same for the whole run. A tool that only a render
//!   lists is a model-facing tool: only a model calls it, and no script
//!   can name it.
//! - When a section entry's first model round is about to advertise its
//!   tools, the Host sends [`RV_PACK_RENDER`] to the instance of each Pack
//!   the section offered tools from, so that the Pack can shape what the
//!   model sees for that model. The Host sends it once for each of the
//!   section's two sets of tools that holds a tool of the Pack, so up to
//!   twice for one section entry, with the same `entry` and `model`. What
//!   the Pack lists stays fixed for that section entry.
//! - `entry` is the section entry, the value a prompt's Lua reads as
//!   `sys.id`. `model` is the JSON text of an object that describes the
//!   model of the entry's first loop round, with the keys `server`, `name`,
//!   `description` and `thinking`, plus `context` (the window in tokens)
//!   and `provider` when known. `thinking` describes the model's capability
//!   (`"always"`, `"switchable"` or `"never"`). The Harness also uses
//!   `"never"` for unknown support. The prompt selects effort and thinking
//!   budget separately. A Plugin ignores unfamiliar keys.
//! - `offered` points at `offered_len` [`RvToolInfo`] values, one for each
//!   tool the section offered from this Pack in this set, in the order
//!   they were offered. Each `json` holds the JSON text of that tool's
//!   `ToolInfo` object, with `name` set to the tool's name within its
//!   Pack, `description` and `input_schema` set to the catalog's, and
//!   optional fields and execution flags included when set. Because the
//!   Host writes its own JSON text, spacing and key order can differ from
//!   the text the Plugin gave [`RV_PACK_NEW`].
//! - The Plugin answers by calling `add_tool` once for each tool the model
//!   is shown, in the order it is shown, and returning [`RV_OK`]. A tool
//!   the Plugin leaves out is one the model is not shown. Each tool it
//!   adds is checked as [`RV_PACK_NEW`] checks a tool.
//! - A tool added under the `name` of an offered tool is that catalog
//!   tool. It may change its `wire_name`, `description`, and other
//!   metadata, and its `input_schema` must equal the JSON object the Host
//!   lent, so a catalog tool's name always means one input schema. A tool
//!   added under any other name is a model-facing tool, with the flags the
//!   Plugin gives it, such as `changes_files`. A model-facing tool is the
//!   way to show a model another input schema than the catalog's: the
//!   Plugin lists it under a name of its own and answers its calls by that
//!   name. A name that is a catalog tool of the run which the section did
//!   not offer in this set is not free for a model-facing tool: the Host
//!   fails the round that asked for the render.
//! - A Plugin that does not render answers [`RV_ERR_UNSUPPORTED`], and the
//!   Host shows the model the offered tools as they are. A Plugin that
//!   cannot render declines with `refuse`, which returns
//!   [`RV_ERR_REFUSED`], at most once, with a UTF-8 reason of at most
//!   [`RV_MAX_LINE`] bytes. A refusal, a misuse, and any other status
//!   fail the render, and the round that asked for it fails with it.
//! - [`RV_PACK_RENDER`] returns promptly: it does not block and does no
//!   I/O. It keeps nothing: `entry`, `model`, and `offered` are valid for
//!   the call only, every tool it lists is copied by the Host as it is
//!   added, and there is nothing for the Plugin to free.
//!
//! # Tool calls
//!
//! - A tool call is a series of steps. The Host starts the call by sending
//!   [`RV_TOOL_CALL`] with `call->tool_call` NULL, and that step may set
//!   `call->tool_call` to state of its own. Each later step is an
//!   [`RV_TOOL_CALL`] with the same `caller`, `tool`, `arguments`,
//!   `resources`, `waker`, `section`, `entry`, and `model`, and with the
//!   `call->tool_call` the last step left.
//! - Every step is told who asked for the call and where, in its
//!   [`RvToolCallArgs`]: `caller` is [`RV_CALLER_MODEL`] when a model
//!   round asked for the call and [`RV_CALLER_SCRIPT`] when a section's
//!   Lua script called the tool; `section` is the name of that section;
//!   `entry` is the section entry, the value its Lua reads as `sys.id`, or
//!   empty when none is named; and `model` is the JSON text of an object
//!   that describes the model of the round that asked for the call, with
//!   the keys that `model` in [`RvPackRenderArgs`] holds, or empty when
//!   none is named, as when `caller` is [`RV_CALLER_SCRIPT`]. Like `tool`
//!   and `arguments`, each string is valid for the step.
//! - A step ends the call by calling `finish` once and returning
//!   [`RV_OK`]. Any return other than [`RV_PENDING`] ends the call, and a
//!   call that ends without a result fails.
//! - A step that returns [`RV_PENDING`] parks the call. The Host sends a
//!   parked call its next step after the Plugin wakes the call, which it
//!   does by calling `wake` in the call's [`RvWaker`] with that waker's
//!   `ctx`. A wake during a step counts, so a step that wants the next
//!   one right away calls `wake` and then returns [`RV_PENDING`]. Wakes
//!   do not add up: a wake asks for the next step that begins after it,
//!   however many wakes come before that step.
//! - After a step that returns [`RV_PENDING`] without a request,
//!   the Host owes the call no step until a wake. So a Plugin wakes the
//!   call before such a step returns, or has one of its threads wake the
//!   call later. A call that nothing wakes can stay parked until the Host
//!   abandons it.
//! - A step that made a file or permission request waits by returning
//!   [`RV_PENDING`]. The answer brings the
//!   call's next step, so such a step needs no wake, and a wake does not
//!   bring that step sooner.
//! - The Host may also send a step that no wake asked for, but never
//!   while a request waits for its answer. A step that finds nothing
//!   new to do returns [`RV_PENDING`] again.
//! - The Host may abandon a call between two steps, for example when its
//!   run is canceled. It then sends [`RV_TOOL_CANCEL`] once, with the
//!   `call->tool_call` the last step left, and no further step.
//! - A step does a bounded slice of work and returns. A step that works
//!   for long, or blocks, stalls its run, and a run can be canceled only
//!   between steps. A call that waits on something outside its run, such
//!   as a reply from the network or a timer, blocks no step for it: its
//!   step returns [`RV_PENDING`], and a thread of the Plugin wakes the
//!   call when the wait is over.
//! - Every step is lent the Host's resources as they were when the call
//!   started: `resources` in its [`RvCall`] is the JSON text of
//!   an object with one key for each resource the Host provides, such as
//!   `runvil/web-search`, and `{}` when it provides none. What a resource
//!   holds is between the Host and the Plugins that read it.
//! - A tool whose calls change files sets `"changes_files": true` in the
//!   `json` of its [`RvToolInfo`]. Of the calls that one reply of a model
//!   asks for, the Host runs a call of such a tool by itself: the call
//!   starts when every call the reply lists before it has ended, and the
//!   calls the reply lists after it start when it has ended. So two
//!   changes of one reply happen in the order the reply lists them. The
//!   calls of tools without `changes_files` may run at the same time.
//!
//! # Output and permission
//!
//! - Both optional functions use the open step's thread and `ctx`. The
//!   Plugin lends UTF-8 text only for the callback. The Host copies what
//!   it keeps, returns [`RV_OK`] promptly or [`RV_ERR_MISUSE`] on misuse.
//! - If `emit` is set, the Plugin can send plain text before `finish`,
//!   at most [`RV_MAX_TOOL_TEXT`] bytes total per step. The Host can
//!   discard updates. Only `finish` supplies the result.
//! - A NULL `request_permission` on the first step skips review for this
//!   call. Otherwise review stays enabled. The Plugin describes one
//!   attempt with a JSON object of at most [`RV_MAX_TOOL_JSON`] bytes.
//!   Exactly three fields are required: `action` (1 to 64 ASCII lowercase
//!   letters, digits, dots, underscores or hyphens), `target` (nonblank
//!   string), and `details` (ordered array of two-string arrays, each a
//!   nonblank label and its value). Use `[]` for empty details. Omit
//!   secrets. Labels are for display only. Access checks always apply.
//! - One step may request either one decision or one file operation,
//!   instead of finishing. Acceptance is not approval. The Host answers
//!   a permission request on the next step with [`RV_PERMISSION_ALLOW_ONCE`]
//!   or [`RV_PERMISSION_DENY`] and NULL `answer`. Every other step uses
//!   [`RV_PERMISSION_NONE`]. Only an explicit allow permits that attempt.
//!   On reviewer loss deny or cancel. Discard late replies on cancellation.
//!
//! # Files
//!
//! - A tool call reaches its run's files only through the nine file
//!   functions in its [`RvToolCallArgs`], so the run's policy applies to
//!   every operation. `file_stat`, `file_list`, and `file_read` read.
//!   `file_write`, `file_append`, `file_mkdir`, `file_remove`,
//!   `file_rename`, and `file_copy` change the files.
//! - A file function only takes a request. It returns [`RV_OK`] when the
//!   Host took the request and [`RV_ERR_MISUSE`] for a misuse, and it
//!   fills nothing. The call's next step receives the answer: `answer` in
//!   that step's [`RvToolCallArgs`] points to an [`RvFileAnswer`]. In a
//!   step that follows no request, `answer` is NULL.
//! - A call has one request outstanding at a time. A second request in
//!   one step is a misuse, and so is a request in a step that calls
//!   `finish`.
//! - A step that made a request returns [`RV_PENDING`]. The Host sends
//!   that call its next step when the answer is ready, and no step before
//!   then, even when the Plugin wakes the call.
//! - An answer's `status` is [`RV_OK`] or [`RV_ERR_FILE`]. With [`RV_OK`]
//!   the answer holds what the request asked for, in the one field its
//!   file function names. A function that changes the files names no
//!   field, so its answer holds a status alone. With [`RV_ERR_FILE`] the
//!   answer's `error` says what went wrong. Every other field of the
//!   answer is zero. An operation that fails does not fail the tool call:
//!   the tool decides what its result says.
//! - The answer, and what it points to, is valid for the step that
//!   receives it: the bytes, the entries and the names in them, and an
//!   error's text. All of it belongs to the Host. The Plugin copies what
//!   it keeps and frees none of it.
//! - The Host holds an answer in memory, so a Plugin reads a large file in
//!   ranges. `file_write` and `file_append` take at most [`RV_MAX_WRITE`]
//!   bytes, so a Plugin writes a longer file as one `file_write` and then
//!   one `file_append` for each further part.
//! - `file_write`, `file_append`, `file_rename`, and `file_copy` make each
//!   directory that is absent on the way to the path they write, and
//!   `file_mkdir` does when its `recursive` is 1.
//! - When the Host abandons a call, an operation it had taken either
//!   happened in full or did not happen.
//! - A path names a file of the run, with `/` between its segments, and is
//!   at most [`RV_MAX_PATH`] bytes long. Every path is taken from the run's
//!   root, whether or not it begins with `/`. An empty segment and a `.`
//!   segment change nothing, a `..` segment steps up one directory, and a
//!   `\` is read as `/`. An empty path, and a path that steps above the
//!   root, fail as file errors.
//! - The answer to `file_stat`, and each entry in the answer to
//!   `file_list`, describe a link and not what it leads to. `file_mkdir`,
//!   `file_remove`, and `file_rename` act on a link itself. Every other
//!   file function acts on what a link leads to.
//!
//! # Threads and lifetime
//!
//! - [`RV_PLUGIN_LOAD`] runs on the thread on which the Host loads the
//!   Plugin. Every other verb may come on any thread, and the steps of one
//!   tool call may come on different threads.
//! - Calls may run at the same time on different threads, with the
//!   following exceptions. No two steps of one tool call run at the same time, and
//!   [`RV_TOOL_CANCEL`] runs beside no step of its call.
//!   [`RV_PACK_OBSERVE_REPLAY`] calls for a run are serialized in answer order.
//!   [`RV_PACK_DELETE`] comes after every call, observation and render of
//!   its `pack_run` has ended, and runs beside no call that names it. So
//!   [`RV_PACK_RENDER`] may run beside tool calls of its `pack_run` and
//!   beside another render of it.
//!   [`RV_RUN_END`] follows all Pack deletions for its run. [`RV_HOST_DETACH`]
//!   follows all run ends for its attachment. Each waits for all calls
//!   on that scope, while other scopes can continue. [`RV_PLUGIN_UNLOAD`]
//!   follows every detach and runs beside no other call.
//! - The functions in a verb's arguments struct answer only while that
//!   call runs, only on its thread, and only for its `ctx`. Any other use
//!   returns [`RV_ERR_MISUSE`], and so does a function called against its
//!   own rules, such as `describe_plugin` called twice. A misuse on the
//!   call's own thread fails that call, whatever status the Plugin
//!   returns. A function called on another thread while its call runs
//!   returns [`RV_ERR_MISUSE`] and has no other effect.
//! - `wake` is the one function those rules do not bind. The Plugin may
//!   call the `wake` of a tool call's [`RvWaker`], with that waker's
//!   `ctx`, on any thread and any number of times, from the call's first
//!   step until [`RV_PLUGIN_UNLOAD`] returns: during a step, between two
//!   steps, during [`RV_TOOL_CANCEL`], and after the call has ended. It
//!   returns nothing. It only notes the wake and returns: it calls
//!   nothing of the Plugin's and does not block, so a Plugin may call it
//!   while it holds a lock.
//! - The Host keeps the `ctx` of a load valid while the Plugin is loaded,
//!   until [`RV_PLUGIN_UNLOAD`] returns, so a late call through it is
//!   answered [`RV_ERR_MISUSE`] instead of reaching freed memory. It
//!   keeps what the `ctx` of every waker points at valid until then too,
//!   so a late wake reaches no freed memory either: a wake after its call
//!   has ended does nothing for that call. The `ctx` of a load the Host
//!   rejects, and the `ctx` of every other call, is gone once the call
//!   returns, and the Plugin must not use it.
//! - [`RV_PLUGIN_UNLOAD`] must stop every thread the Plugin started and
//!   release everything it holds before it returns. A library Plugin's
//!   library closes right after, and a thread still running crashes the
//!   process. Every waker is gone once it returns, so the Plugin calls no
//!   `wake` after that.
//!
//! # What the Plugin frees
//!
//! - A load the Host rejects gets no [`RV_PLUGIN_UNLOAD`]: a refusal, a
//!   misuse, a status other than [`RV_OK`], or no description. The Plugin
//!   frees whatever it made before it returns on every such path. A load
//!   that succeeds is unloaded later, even if the Host then drops the
//!   Plugin, for example because its name repeats one already loaded.
//! - Each successful [`RV_HOST_ATTACH`] gets one [`RV_HOST_DETACH`] and
//!   each successful [`RV_RUN_BEGIN`] gets one [`RV_RUN_END`], even for
//!   NULL state or if all Pack creations fail. On refusal, misuse or a
//!   status other than [`RV_OK`], free the new state before returning;
//!   the Host sends the matching teardown only on success.
//! - An [`RV_PACK_NEW`] the Host rejects gets no [`RV_PACK_DELETE`]: a
//!   refusal, a misuse, or any status except [`RV_OK`] or [`RV_PENDING`]. The Plugin frees
//!   whatever it made before it returns on every such path. One that
//!   succeeds gets exactly one [`RV_PACK_DELETE`], even after a failed poll.
//! - An [`RV_PACK_RENDER`] leaves the instance as it was, whether it
//!   succeeds, is refused, or is rejected, so it gets no later verb. The
//!   Plugin frees whatever it made during the call before it returns.
//! - The step that ends a tool call frees the call's state before it
//!   returns. A call that is abandoned gets [`RV_TOOL_CANCEL`] instead,
//!   which frees the state; its `call->tool_call` is NULL when no step set
//!   it. Each call gets one or the other, never both.
//! - A waker belongs to the Host, with what its `ctx` points at. The
//!   Plugin copies the [`RvWaker`] it keeps and frees nothing of it.
//!
//! # Status codes
//!
//! - [`RV_OK`] (0) is success.
//! - [`RV_ERR_LUA`] (1) means Lua raised an error, which the call now
//!   holds. `clear_error` in [`RvLua`] catches it; returning the status
//!   from a Pack callback raises it unchanged.
//! - [`RV_ERR_FATAL`] (2) means the VM reached its memory limit or the
//!   run was canceled. It cannot be cleared, every later [`RvLua`] call
//!   with the same context returns it, and the Engine raises it when the
//!   Pack callback returns.
//! - [`RV_ERR_TYPE`] (3) means a value had the wrong [`RvKind`] or
//!   [`RvUserdataType`] for an [`RvLua`] call; nothing was raised in Lua.
//! - [`RV_ERR_MISUSE`] (4) means the caller broke the contract.
//! - [`RV_ERR_REFUSED`] (5) means the Plugin declined a load, attachment,
//!   run, Pack creation, render, prelude open or help query.
//! - [`RV_ERR_UNSUPPORTED`] (6) means the Plugin cannot answer the call: it
//!   does not know the verb, does not render for [`RV_PACK_RENDER`], has
//!   no native prelude for [`RV_PACK_OPEN`], the Host reports a version
//!   the Plugin was not built for, or a struct's `size` is smaller than
//!   the Plugin expects.
//! - [`RV_PENDING`] (7) means a tool call is parked: the Host sends its
//!   next step after the Plugin wakes the call, or when the answer to the
//!   step's request is ready. [`RV_PACK_NEW`] and [`RV_PACK_PREPARE`]
//!   also use this status for unfinished catalog preparation.
//! - [`RV_ERR_FILE`] (8) means a file operation failed. No function
//!   returns it: it is the `status` of an [`RvFileAnswer`], whose `error`
//!   says what went wrong.
//!
//! # Versions
//!
//! - [`RV_API_MAJOR`] and [`RV_API_MINOR`] name the contract's version, and
//!   the `runvil-plugin-sys` crate's version is the same number.
//! - A 0.x version makes no compatibility promise. Each one is a contract
//!   of its own, and a Plugin built for one loads only in a Host whose
//!   [`RvHost`] reports exactly that version. The Plugin checks the
//!   version first in [`RV_PLUGIN_LOAD`], before it reads `call->args`,
//!   and answers a version it was not built for with
//!   [`RV_ERR_UNSUPPORTED`].
//! - From 1.0, a minor version only adds: a field at the end of a struct
//!   that has a `size` field, which shows whether the field is there, such
//!   as a function at the end of a verb's arguments struct; a verb with an
//!   arguments struct of its own; or a number for a result kind, a file
//!   type, or a file error kind. A struct with no `size` field never
//!   changes. A Plugin built for 1.n loads in a Host that reports major
//!   version 1 and a minor version of at least n.
//!
//! ## Invariants
//!
//! These are about the Rust crate, so the header's comment stops before
//! them.
//!
//! - The shape of every entry point is [`PluginEntry`] in Rust. Declaring
//!   the types is safe Rust; only calling an entry point or reading
//!   through its pointers needs `unsafe`.
//! - No dependencies and no `unsafe`: this crate only declares.
//! - `include/runvil_plugin.h` is generated from this file and never
//!   edited by hand; `cargo test -p build-xtask` fails when it is stale.
//! - Status codes, verbs, result kinds, file types, and file error kinds
//!   keep their numbers in every version; the unit tests pin them.

#![cfg_attr(not(test), no_std)]

use core::ffi::{c_char, c_void};

/// What every function in the contract returns, except `wake`, which
/// returns nothing, and the `status` of an [`RvFileAnswer`]: zero for
/// success.
pub type RvStatus = u32;
/// Success.
pub const RV_OK: RvStatus = 0;
/// Lua raised an error, which the call now holds. `clear_error` in
/// [`RvLua`] catches it; returning the status from a Pack callback raises
/// it unchanged.
pub const RV_ERR_LUA: RvStatus = 1;
/// The VM reached its memory limit or the run was canceled. It cannot be
/// cleared, every later [`RvLua`] call with the same context returns it,
/// and the Engine raises it when the Pack callback returns.
pub const RV_ERR_FATAL: RvStatus = 2;
/// A value had the wrong [`RvKind`] or [`RvUserdataType`] for an [`RvLua`]
/// call; nothing was raised in Lua.
pub const RV_ERR_TYPE: RvStatus = 3;
/// The caller broke the contract.
pub const RV_ERR_MISUSE: RvStatus = 4;
/// The Plugin declined the operation; `refuse` returns it.
pub const RV_ERR_REFUSED: RvStatus = 5;
/// The Plugin cannot answer the call: it does not know the verb, it has
/// no native prelude for [`RV_PACK_OPEN`], it was not built for the Host's
/// version, or a struct is shorter than it expects.
pub const RV_ERR_UNSUPPORTED: RvStatus = 6;
/// The tool call is parked. The Host sends its next step after the
/// Plugin wakes the call, or, when the step made a request, when
/// the answer is ready. A wake during the step counts, so a step that
/// wants the next one right away calls `wake` and then returns this. A
/// step may also come that no wake asked for, but never while a file
/// request waits for its answer. Both [`RV_PACK_NEW`] and [`RV_PACK_PREPARE`]
/// also return this status while a catalog is being prepared.
pub const RV_PENDING: RvStatus = 7;
/// A file operation failed. No function returns it: it is the `status` of
/// an [`RvFileAnswer`], whose `error` says what went wrong.
pub const RV_ERR_FILE: RvStatus = 8;

/// The operation an [`RvCall`] asks for. A fixed-width integer, not a C
/// enum, so its size never depends on the compiler.
pub type RvVerb = u32;
/// Make the Plugin instance, name the Plugin, and insert its Packs.
pub const RV_PLUGIN_LOAD: RvVerb = 1;
/// Free the Plugin instance.
pub const RV_PLUGIN_UNLOAD: RvVerb = 2;
/// Make one run's instance of a Pack and list its tools.
pub const RV_PACK_NEW: RvVerb = 3;
/// Free one run's instance of a Pack.
pub const RV_PACK_DELETE: RvVerb = 4;
/// Run one step of a tool call.
pub const RV_TOOL_CALL: RvVerb = 5;
/// Free the state of a tool call the Host has abandoned.
pub const RV_TOOL_CANCEL: RvVerb = 6;
/// Lend a Pack instance the tools a section offered from it and the model
/// that will read them, and list the tools the model is shown.
pub const RV_PACK_RENDER: RvVerb = 7;
/// Run a Pack instance's native prelude in a section VM.
pub const RV_PACK_OPEN: RvVerb = 8;
/// Query the loaded Plugin for model-independent Pack help and generic
/// schemas or one tool's authoring notes. Describe capabilities independently
/// of the model. At render time a Plugin may shorten tool descriptions for
/// a smaller context window or adapt metadata to the model.
pub const RV_PACK_HELP: RvVerb = 9;
/// Attach one Host to the loaded Plugin.
pub const RV_HOST_ATTACH: RvVerb = 10;
/// Free one Host attachment after all its runs end.
pub const RV_HOST_DETACH: RvVerb = 11;
/// Begin one execution shared by this Plugin's Packs.
pub const RV_RUN_BEGIN: RvVerb = 12;
/// End one execution after deleting its Packs.
pub const RV_RUN_END: RvVerb = 13;
/// Poll an instance returned pending by RV_PACK_NEW, exclusively, on any thread.
/// A pending poll publishes nothing and requests another poll through its waker.
/// After success the catalog is immutable. On failure or cancellation the Host
/// calls RV_PACK_DELETE once, which drops any unfinished work. Never poll again
/// after completion or deletion. Static Packs never receive this verb.
pub const RV_PACK_PREPARE: RvVerb = 14;
/// Observe a recorded answer with [`RvPackObserveReplayArgs`].
pub const RV_PACK_OBSERVE_REPLAY: RvVerb = 15;

/// How a tool call ended, in an [`RvToolResult`]. A fixed-width integer,
/// as [`RvVerb`] is.
pub type RvResultKind = u32;
/// The call succeeded, and its text may hold data an attacker can
/// influence, such as the contents of a file or a web page. Untrusted
/// marking lets the Host wrap the text before a model reads it. The MCP
/// client uses this for remote results. Zero means a result that names no
/// kind is treated with care.
pub const RV_RESULT_UNTRUSTED: RvResultKind = 0;
/// The call succeeded, and the Plugin vouches for every byte of its text.
pub const RV_RESULT_TRUSTED: RvResultKind = 1;
/// The call failed: its arguments do not match the tool's parameters.
pub const RV_RESULT_INVALID_ARGUMENTS: RvResultKind = 2;
/// The call failed: what the tool reaches refused or failed the request.
pub const RV_RESULT_BACKEND: RvResultKind = 3;
/// The call failed: the request never got through.
pub const RV_RESULT_TRANSPORT: RvResultKind = 4;
/// The call failed for any other reason.
pub const RV_RESULT_OTHER: RvResultKind = 5;

/// What a path names, in an [`RvStat`]. A fixed-width integer, as
/// [`RvVerb`] is.
pub type RvFileType = u32;
/// Something that is none of the kinds below, such as a pipe, a socket, or
/// a device.
pub const RV_FILE_TYPE_OTHER: RvFileType = 0;
/// A regular file.
pub const RV_FILE_TYPE_FILE: RvFileType = 1;
/// A directory.
pub const RV_FILE_TYPE_DIRECTORY: RvFileType = 2;
/// A symbolic link.
pub const RV_FILE_TYPE_SYMLINK: RvFileType = 3;

/// Why a file operation failed, in an [`RvFileError`]. A fixed-width
/// integer, as [`RvVerb`] is.
pub type RvFileErrorKind = u32;
/// A reason the kinds below do not name.
pub const RV_FILE_ERROR_OTHER: RvFileErrorKind = 0;
/// Nothing is at the path.
pub const RV_FILE_ERROR_NOT_FOUND: RvFileErrorKind = 1;
/// The path names something that is not a directory, where the operation
/// needs one.
pub const RV_FILE_ERROR_NOT_A_DIRECTORY: RvFileErrorKind = 2;
/// The path names a directory, where the operation needs a file.
pub const RV_FILE_ERROR_IS_A_DIRECTORY: RvFileErrorKind = 3;
/// The run's policy does not allow the operation. The error's text is the
/// policy's own reason.
pub const RV_FILE_ERROR_DENIED: RvFileErrorKind = 4;
/// Another tool call of the run changed the path, or is changing it, at
/// the same time. The same operation can succeed in a later call.
pub const RV_FILE_ERROR_CONFLICT: RvFileErrorKind = 5;
/// The operating system failed the operation.
pub const RV_FILE_ERROR_IO: RvFileErrorKind = 6;
/// Something is at the path already, where the operation needs nothing
/// there.
pub const RV_FILE_ERROR_ALREADY_EXISTS: RvFileErrorKind = 7;
/// The path names a directory that has entries, where the operation
/// needs an empty one.
pub const RV_FILE_ERROR_NOT_EMPTY: RvFileErrorKind = 8;

/// Who asked for a tool call, in an [`RvToolCallArgs`]. A fixed-width
/// integer, as [`RvVerb`] is.
pub type RvCaller = u32;
/// A model round asked for the call.
pub const RV_CALLER_MODEL: RvCaller = 0;
/// A section's Lua script called the tool, with `tools.call`.
pub const RV_CALLER_SCRIPT: RvCaller = 1;

/// The kind of a Lua value in an [`RvValue`]. A fixed-width integer, as
/// [`RvVerb`] is.
pub type RvKind = u32;
/// `nil`.
pub const RV_NIL: RvKind = 0;
/// A boolean: `0` for `false` and `1` for `true` in `payload`.
pub const RV_BOOLEAN: RvKind = 1;
/// A 64-bit signed integer (`payload as i64`).
pub const RV_INTEGER: RvKind = 2;
/// A 64-bit IEEE-754 float (`f64::from_bits(payload)`).
pub const RV_NUMBER: RvKind = 3;
/// `json.null`.
pub const RV_NULL: RvKind = 4;
/// A light userdata pointer (`payload as usize as *mut c_void`).
pub const RV_LIGHTUSERDATA: RvKind = 5;
/// A Lua string handle.
pub const RV_STRING: RvKind = 6;
/// A Lua table handle.
pub const RV_TABLE: RvKind = 7;
/// A Lua function handle.
pub const RV_FUNCTION: RvKind = 8;
/// A Lua userdata handle.
pub const RV_USERDATA: RvKind = 9;
/// A coroutine or any other Lua value handle: pass it on, never inspect it.
pub const RV_OPAQUE: RvKind = 10;

/// The contract's major version, which [`RvHost`] reports.
pub const RV_API_MAJOR: u32 = 0;
/// The contract's minor version, which [`RvHost`] reports.
pub const RV_API_MINOR: u32 = 16;

/// This step does not answer a permission request.
pub const RV_PERMISSION_NONE: u32 = 0;
/// The Host approved the requested attempt under its existing policy.
pub const RV_PERMISSION_ALLOW_ONCE: u32 = 1;
/// The Host refused the requested attempt.
pub const RV_PERMISSION_DENY: u32 = 2;

/// The most bytes in a name segment, a version, or a wire name.
pub const RV_MAX_NAME: usize = 64;
/// The most bytes in a refusal reason or a Pack's description.
pub const RV_MAX_LINE: usize = 1024;
/// The most bytes in a path a file function takes.
pub const RV_MAX_PATH: usize = 4096;
/// The most bytes in a tool's description, or in a Pack's `lua_prelude`.
pub const RV_MAX_TOOL_TEXT: usize = 65536;
/// The most bytes in a Pack's help or a tool's authoring notes.
pub const RV_MAX_HELP: usize = 131_072;
/// The most bytes in the JSON text of an [`RvToolInfo`].
pub const RV_MAX_TOOL_JSON: usize = 262_144;
/// The most bytes in the text of a tool call's result.
pub const RV_MAX_RESULT: usize = 16_777_216;
/// The most bytes `file_write` or `file_append` takes in one request.
pub const RV_MAX_WRITE: usize = 16_777_216;
/// The most [`RvValue`] items one [`RvLua`] call passes or returns.
pub const RV_MAX_VALUES: usize = 255;
/// The most Lua values one userdata instance holds.
pub const RV_MAX_USER_VALUES: u32 = 4;
/// `new_table` flag: mark the new table as a list, as `json.array()` does.
pub const RV_TABLE_LIST: u32 = 1;

/// A UTF-8 string that is not NUL-terminated.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RvStr {
    /// The first byte. It may be NULL when `len` is zero.
    pub ptr: *const c_char,
    /// The length in bytes.
    pub len: usize,
}

/// A run of bytes: what `file_write` and `file_append` take, and what the
/// answer to `file_read` holds.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RvBytes {
    /// The first byte. It may be NULL when `len` is zero.
    pub ptr: *const u8,
    /// The length in bytes.
    pub len: usize,
}

/// What a path names, which the answer to `file_stat` and each
/// [`RvDirEntry`] hold.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RvStat {
    /// One of the `RV_FILE_TYPE_` constants.
    pub file_type: RvFileType,
    /// Zero.
    pub reserved: u32,
    /// The length of a file in bytes. For anything but a file the number
    /// means nothing.
    pub len: u64,
}

/// One entry of a directory, in an [`RvDirEntries`].
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RvDirEntry {
    /// The entry's name within its directory.
    pub name: RvStr,
    /// What the entry is.
    pub stat: RvStat,
}

/// The entries of a directory, in no promised order, which the answer to
/// `file_list` holds.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RvDirEntries {
    /// The first entry. It may be NULL when `len` is zero.
    pub ptr: *const RvDirEntry,
    /// How many entries there are.
    pub len: usize,
}

/// Why a file operation failed, in an [`RvFileAnswer`] whose `status` is
/// [`RV_ERR_FILE`].
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RvFileError {
    /// One of the `RV_FILE_ERROR_` constants.
    pub kind: RvFileErrorKind,
    /// Zero.
    pub reserved: u32,
    /// What went wrong, in words a model can read.
    pub text: RvStr,
}

/// The answer to a file request, which the step after the request
/// receives through `answer` in its [`RvToolCallArgs`]. The Host fills
/// the one field the request's file function names, or `error`, and
/// leaves every other field zero.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RvFileAnswer {
    /// The size of this struct in bytes: `sizeof(RvFileAnswer)`.
    pub size: u32,
    /// [`RV_OK`] when the operation succeeded, or [`RV_ERR_FILE`] with
    /// `error` filled.
    pub status: RvStatus,
    /// What the path names, in the answer to `file_stat`.
    pub stat: RvStat,
    /// The entries of the directory, in the answer to `file_list`.
    pub entries: RvDirEntries,
    /// The bytes read, in the answer to `file_read`.
    pub bytes: RvBytes,
    /// Why the operation failed, when `status` is [`RV_ERR_FILE`].
    pub error: RvFileError,
}

/// What a Plugin tells `describe_plugin` about itself.
#[repr(C)]
#[derive(Debug)]
pub struct RvPluginInfo {
    /// The size of this struct in bytes: `sizeof(RvPluginInfo)`.
    pub size: u32,
    /// Zero.
    pub reserved: u32,
    /// One name segment, such as `acme-url`: 1 to [`RV_MAX_NAME`] bytes of
    /// lowercase ASCII letters, digits, `-`, `_`, and `.`.
    pub name: RvStr,
    /// Non-empty, at most [`RV_MAX_NAME`] bytes, with no control characters.
    pub version: RvStr,
}

/// What a Plugin tells `insert_pack` about one of its Packs.
#[repr(C)]
#[derive(Debug)]
pub struct RvPackInfo {
    /// The size of this struct in bytes: `sizeof(RvPackInfo)`.
    pub size: u32,
    /// Zero.
    pub reserved: u32,
    /// The Pack's name: a vendor and a Pack id joined by `/`, such as
    /// `acme/url`. Each is one name segment, as a Plugin's name is.
    pub name: RvStr,
    /// One line saying what the Pack offers: at most [`RV_MAX_LINE`] bytes
    /// with no control characters. It may be empty.
    pub description: RvStr,
    /// Optional Lua source run after [`RV_PACK_OPEN`] in the Pack's
    /// prelude environment, at most [`RV_MAX_TOOL_TEXT`] bytes of UTF-8.
    /// Empty (`{NULL, 0}`) when the Pack has no Lua prelude.
    pub lua_prelude: RvStr,
}

/// What a Pack instance tells `add_tool` about one of its tools, and what
/// `offered` lends [`RV_PACK_RENDER`].
///
/// `json` is the UTF-8 JSON text (at most [`RV_MAX_TOOL_JSON`] bytes) of an
/// object with:
/// - required `name` (string, 1 to [`RV_MAX_NAME`] bytes, one name segment),
///   `description` (non-empty string, at most [`RV_MAX_TOOL_TEXT`] bytes), and
///   `input_schema` (JSON object);
/// - optional `pack` (string), `wire_name` (string, 1 to [`RV_MAX_NAME`] bytes
///   matching `[A-Za-z][A-Za-z0-9_-]{0,63}`), `title` (string),
///   `output_schema` (JSON object), and boolean hints `read_only_hint`,
///   `destructive_hint`, `idempotent_hint`, and `open_world_hint` (each omitted
///   or `null` when unset);
/// - optional boolean execution flags `structured_output`, `survives_stop`, `observe_replay`,
///   `describes_tools`, `model_only_call`, and `changes_files` (each defaulting
///   to `false` when omitted).
#[repr(C)]
#[derive(Debug)]
pub struct RvToolInfo {
    /// The size of this struct in bytes: `sizeof(RvToolInfo)`.
    pub size: u32,
    /// Must be zero.
    pub reserved: u32,
    /// The JSON text of the tool's `ToolInfo` object, at most
    /// [`RV_MAX_TOOL_JSON`] bytes.
    pub json: RvStr,
}

/// How a tool call ended, which a step tells `finish`.
#[repr(C)]
#[derive(Debug)]
pub struct RvToolResult {
    /// The size of this struct in bytes: `sizeof(RvToolResult)`.
    pub size: u32,
    /// Whether the call succeeded, and if so how far its text is trusted,
    /// or else why it failed: one of the `RV_RESULT_` constants.
    pub kind: RvResultKind,
    /// The call's output when it succeeded, and otherwise a message a model
    /// can read that says what went wrong: at most [`RV_MAX_RESULT`] bytes.
    pub text: RvStr,
}

/// What the Host reports on every call: the contract version it speaks.
/// The functions a Plugin may call back sit in each verb's arguments
/// struct instead.
#[repr(C)]
#[derive(Debug)]
pub struct RvHost {
    /// The size of this struct in bytes: `sizeof(RvHost)`.
    pub size: u32,
    /// [`RV_API_MAJOR`].
    pub api_major: u32,
    /// [`RV_API_MINOR`].
    pub api_minor: u32,
    /// Zero.
    pub reserved: u32,
}

/// The arguments of [`RV_PLUGIN_LOAD`]: the functions the Plugin may call
/// while it loads, each taking `ctx` first.
#[repr(C)]
#[derive(Debug)]
pub struct RvLoadArgs {
    /// The size of this struct in bytes: `sizeof(RvLoadArgs)`.
    pub size: u32,
    /// Zero.
    pub reserved: u32,
    /// The Host's context for this load, passed back as the first argument
    /// of each function below. The Plugin never reads through it.
    pub ctx: *mut c_void,
    /// Declines the load, at most once, with a UTF-8 reason of at most
    /// [`RV_MAX_LINE`] bytes; returns [`RV_ERR_REFUSED`].
    pub refuse: unsafe extern "C" fn(ctx: *mut c_void, reason: RvStr) -> RvStatus,
    /// Names the Plugin, exactly once.
    pub describe_plugin:
        unsafe extern "C" fn(ctx: *mut c_void, info: *const RvPluginInfo) -> RvStatus,
    /// Inserts one Pack, once for each Pack the Plugin offers. No two
    /// Packs of one Plugin share a name.
    pub insert_pack: unsafe extern "C" fn(ctx: *mut c_void, info: *const RvPackInfo) -> RvStatus,
    /// Reserved slot formerly used for load credentials. Must be zeroed
    /// (`ptr = NULL, len = 0`); read [`RvCall::resources`] instead.
    pub reserved_credentials: RvStr,
}

/// The arguments of [`RV_HOST_ATTACH`].
#[repr(C)]
#[derive(Debug)]
pub struct RvAttachArgs {
    /// The size of this struct in bytes: `sizeof(RvAttachArgs)`.
    pub size: u32,
    /// Zero.
    pub reserved: u32,
    /// The Host's context for `refuse` on this call.
    pub ctx: *mut c_void,
    /// Declines this attachment at most once, with up to [`RV_MAX_LINE`]
    /// bytes of UTF-8. Returns [`RV_ERR_REFUSED`].
    pub refuse: unsafe extern "C" fn(ctx: *mut c_void, reason: RvStr) -> RvStatus,
    /// Reserved slot formerly used for attachment settings. Must be zeroed
    /// (`ptr = NULL, len = 0`); read [`RvCall::resources`] instead.
    pub reserved_settings: RvStr,
}

/// The arguments of [`RV_RUN_BEGIN`].
#[repr(C)]
#[derive(Debug)]
pub struct RvRunBeginArgs {
    /// The size of this struct in bytes: `sizeof(RvRunBeginArgs)`.
    pub size: u32,
    /// Zero.
    pub reserved: u32,
    /// The Host's context for `refuse` on this call.
    pub ctx: *mut c_void,
    /// Declines this execution at most once, with up to [`RV_MAX_LINE`]
    /// bytes of UTF-8. Returns [`RV_ERR_REFUSED`].
    pub refuse: unsafe extern "C" fn(ctx: *mut c_void, reason: RvStr) -> RvStatus,
}

/// The arguments of [`RV_PACK_NEW`] and [`RV_PACK_PREPARE`] give the Pack and
/// the functions the Plugin may call while it makes one, each taking `ctx`
/// first.
#[repr(C)]
#[derive(Debug)]
pub struct RvPackNewArgs {
    /// The size of this struct in bytes: `sizeof(RvPackNewArgs)`.
    pub size: u32,
    /// Zero.
    pub reserved: u32,
    /// The Host's context for this call, passed back as the first argument
    /// of each function below. The Plugin never reads through it.
    pub ctx: *mut c_void,
    /// The name of the Pack, as the Plugin gave it to `insert_pack`.
    pub pack: RvStr,
    /// Declines to make the instance, at most once, with a UTF-8 reason of
    /// at most [`RV_MAX_LINE`] bytes that a model can read; returns
    /// [`RV_ERR_REFUSED`]. The run then goes without the Pack.
    pub refuse: unsafe extern "C" fn(ctx: *mut c_void, reason: RvStr) -> RvStatus,
    /// Adds one tool to the instance, once for each tool it offers. No two
    /// tools of one instance share a name.
    pub add_tool: unsafe extern "C" fn(ctx: *mut c_void, info: *const RvToolInfo) -> RvStatus,
    /// Borrowed JSON of at most 16 MiB on creation. Pass `"required"`,
    /// `"extra"` or `{"restore":{"tools":[],"metadata":...}}`, with Pack-local
    /// names and no `pack` field. Pass an empty string on later polls.
    pub preparation: RvStr,
    /// For preparation polls. Valid until unload on any thread, as for tool steps.
    pub waker: RvWaker,
    /// Optional single JSON value up to 8 MiB, public and journal-safe. Host copies on this thread before return.
    pub set_metadata: unsafe extern "C" fn(ctx: *mut c_void, json: RvStr) -> RvStatus,
}

/// The arguments of [`RV_PACK_RENDER`]: the section entry, the model, the
/// tools the section offered from the Pack, and the functions the Plugin
/// may call while it renders, each taking `ctx` first.
#[repr(C)]
#[derive(Debug)]
pub struct RvPackRenderArgs {
    /// The size of this struct in bytes: `sizeof(RvPackRenderArgs)`.
    pub size: u32,
    /// Zero.
    pub reserved: u32,
    /// The Host's context for this call, passed back as the first argument
    /// of each function below. The Plugin never reads through it.
    pub ctx: *mut c_void,
    /// The section entry, the value a prompt's Lua reads as `sys.id`.
    pub entry: RvStr,
    /// The JSON text of an object that describes the model of the entry's
    /// first loop round: `server`, `name`, `description` and `thinking`,
    /// plus `context` and `provider` when known.
    pub model: RvStr,
    /// The first of `offered_len` tools the section offered from this Pack
    /// in this set, in the order they were offered. It may be NULL when
    /// `offered_len` is zero.
    pub offered: *const RvToolInfo,
    /// How many tools `offered` points at.
    pub offered_len: usize,
    /// Declines to render, at most once, with a UTF-8 reason of at most
    /// [`RV_MAX_LINE`] bytes that a model can read; returns
    /// [`RV_ERR_REFUSED`]. The round that asked for the render fails.
    pub refuse: unsafe extern "C" fn(ctx: *mut c_void, reason: RvStr) -> RvStatus,
    /// Adds one tool the model is shown, once for each, in the order the
    /// model sees them. No two tools of one render share a name.
    pub add_tool: unsafe extern "C" fn(ctx: *mut c_void, info: *const RvToolInfo) -> RvStatus,
}

/// The Host lends [`RV_PACK_OBSERVE_REPLAY`] this record, including the
/// strings and any result, for this call only on its calling thread. The
/// Host owns all storage. The Plugin may copy data it needs to retain.
/// All strings except `tool` have at most [`RV_MAX_RESULT`] bytes.
#[repr(C)]
#[derive(Debug)]
pub struct RvPackObserveReplayArgs {
    /// The size of this struct in bytes: `sizeof(RvPackObserveReplayArgs)`.
    pub size: u32,
    /// The original [`RV_CALLER_MODEL`] or [`RV_CALLER_SCRIPT`].
    pub caller: RvCaller,
    /// The Host's context, passed back only to `refuse` on this thread.
    pub ctx: *mut c_void,
    /// The catalog tool name local to this Pack, at most [`RV_MAX_NAME`] bytes.
    pub tool: RvStr,
    /// The JSON arguments of the original call.
    pub arguments: RvStr,
    /// The section that made the call.
    pub section: RvStr,
    /// The section entry, or empty when none is named.
    pub entry: RvStr,
    /// The model JSON object as in [`RvToolCallArgs`], or empty.
    pub model: RvStr,
    /// The saved output and trust or error, or NULL for a dropped call.
    pub result: *const RvToolResult,
    /// Declines restoration once with at most [`RV_MAX_LINE`] bytes of UTF-8
    /// safe to display. Returns [`RV_ERR_REFUSED`].
    pub refuse: unsafe extern "C" fn(ctx: *mut c_void, reason: RvStr) -> RvStatus,
}

/// Wakes a tool call or Pack preparation. The Plugin may call `wake` from any thread, any
/// number of times, from the first step or preparation poll until
/// [`RV_PLUGIN_UNLOAD`] returns. The Host keeps what `ctx` points at
/// valid until then. A wake after its call has ended does nothing for
/// that call.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RvWaker {
    /// The Host's context for the waker, passed back to `wake`. The
    /// Plugin never reads through it.
    pub ctx: *mut c_void,
    /// Asks the Host to send the call's next step. It only notes the
    /// wake and returns: it calls nothing of the Plugin's and does not
    /// block, so a Plugin may call it while it holds a lock.
    pub wake: unsafe extern "C" fn(ctx: *mut c_void),
}

/// The arguments of [`RV_TOOL_CALL`]: who asked for the call and where,
/// the tool, its arguments, the function that ends the call, the file
/// functions, the answer to the file request of the call's last step, the
/// Host's resources, the call's waker, and the model of the round that
/// asked for the call. Every step of one call gets the same `caller`,
/// `tool`, `arguments`, `resources`, `waker`, `section`, `entry`, and
/// `model`.
#[repr(C)]
#[derive(Debug)]
pub struct RvToolCallArgs {
    /// The size of this struct in bytes: `sizeof(RvToolCallArgs)`.
    pub size: u32,
    /// Who asked for the call: [`RV_CALLER_MODEL`] or
    /// [`RV_CALLER_SCRIPT`].
    pub caller: RvCaller,
    /// The Host's context for this step, passed back as the first argument
    /// of each function below. The Plugin never reads through it.
    pub ctx: *mut c_void,
    /// The tool's name, as the instance gave it to `add_tool`.
    pub tool: RvStr,
    /// The call's arguments: the JSON text of the value the caller passed.
    pub arguments: RvStr,
    /// Ends the call with its result, exactly once, in the step that then
    /// returns [`RV_OK`].
    pub finish: unsafe extern "C" fn(ctx: *mut c_void, result: *const RvToolResult) -> RvStatus,
    /// Asks what `path` names. The answer holds `stat`. A path longer
    /// than [`RV_MAX_PATH`] bytes is a misuse, here and in every file
    /// function below.
    pub file_stat: unsafe extern "C" fn(ctx: *mut c_void, path: RvStr) -> RvStatus,
    /// Asks for the entries of the directory at `path`. The answer holds
    /// `entries`.
    pub file_list: unsafe extern "C" fn(ctx: *mut c_void, path: RvStr) -> RvStatus,
    /// Asks for up to `len` bytes of the file at `path`, starting at the
    /// byte `offset`. The answer holds `bytes`, with fewer than `len`
    /// bytes when the file ends first, and none when `offset` is at or
    /// past its end.
    pub file_read:
        unsafe extern "C" fn(ctx: *mut c_void, path: RvStr, offset: u64, len: u64) -> RvStatus,
    /// The answer to the file request the call's last step made, or NULL
    /// when that step made none.
    pub answer: *const RvFileAnswer,
    /// Asks to write `bytes` as the whole contents of the file at `path`.
    /// The file is made when it is absent, and its contents give way to
    /// `bytes` when it is there. More than [`RV_MAX_WRITE`] bytes are a
    /// misuse, here and in `file_append`.
    pub file_write: unsafe extern "C" fn(ctx: *mut c_void, path: RvStr, bytes: RvBytes) -> RvStatus,
    /// Asks to add `bytes` to the end of the file at `path`. The file is
    /// made when it is absent.
    pub file_append:
        unsafe extern "C" fn(ctx: *mut c_void, path: RvStr, bytes: RvBytes) -> RvStatus,
    /// Asks to make a directory at `path`. With `recursive` 0 every
    /// directory on the way to `path` must be there, and with `recursive`
    /// 1 each one that is absent is made. Any other `recursive` is a
    /// misuse, here and in `file_remove`. Something already at `path`
    /// fails the operation as [`RV_FILE_ERROR_ALREADY_EXISTS`].
    pub file_mkdir: unsafe extern "C" fn(ctx: *mut c_void, path: RvStr, recursive: u32) -> RvStatus,
    /// Asks to remove the file or the directory at `path`. With
    /// `recursive` 0 a directory that has entries fails the operation as
    /// [`RV_FILE_ERROR_NOT_EMPTY`], and with `recursive` 1 it goes with
    /// everything in it. Nothing at `path` fails the operation as
    /// [`RV_FILE_ERROR_NOT_FOUND`].
    pub file_remove:
        unsafe extern "C" fn(ctx: *mut c_void, path: RvStr, recursive: u32) -> RvStatus,
    /// Asks to move the file or the directory at `from` to `to`. A
    /// directory moves with everything in it.
    pub file_rename: unsafe extern "C" fn(ctx: *mut c_void, from: RvStr, to: RvStr) -> RvStatus,
    /// Asks to copy the file at `from` to `to`. The file at `to` is made
    /// when it is absent, and its contents give way to the copy when it
    /// is there.
    pub file_copy: unsafe extern "C" fn(ctx: *mut c_void, from: RvStr, to: RvStr) -> RvStatus,
    /// Reserved slot formerly used for per-call resources. Must be zeroed
    /// (`ptr = NULL, len = 0`); read [`RvCall::resources`] instead.
    pub reserved_resources: RvStr,
    /// The waker of this call. Every step of one call gets the same one.
    /// Its `wake` takes the waker's own `ctx`, not the `ctx` of the step.
    pub waker: RvWaker,
    /// The name of the section whose Lua was running when the call was
    /// made. Like `tool` and `arguments`, it is valid for the step.
    pub section: RvStr,
    /// The section entry that made the call, the value a prompt's Lua
    /// reads as `sys.id`, or empty when none is named. Valid for the step.
    pub entry: RvStr,
    /// The JSON text of an object that describes the model of the round
    /// that asked for the call, with the keys that `model` in
    /// [`RvPackRenderArgs`] holds, or empty when none is named, as when
    /// `caller` is [`RV_CALLER_SCRIPT`]. Valid for the step.
    pub model: RvStr,
    /// Optional plain text preview, valid only during this step.
    pub emit: Option<unsafe extern "C" fn(ctx: *mut c_void, text: RvStr) -> RvStatus>,
    /// Optional review of one attempt, valid only during this step.
    pub request_permission: Option<unsafe extern "C" fn(ctx: *mut c_void, json: RvStr) -> RvStatus>,
    /// Decision for the preceding request, otherwise [`RV_PERMISSION_NONE`].
    pub permission_answer: u32,
}

/// One Lua value. Scalars (`nil`, booleans, integers, floats, `json.null`,
/// and light userdata) travel in `payload`. Strings, tables, functions,
/// userdata, and opaque values are handles in `payload` that only the
/// Engine creates, valid until the call returns or `release_to` releases
/// them.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RvValue {
    /// One of the `RV_` kind constants.
    pub kind: RvKind,
    /// Zero.
    pub reserved: u32,
    /// The scalar bits (`0`/`1` for [`RV_BOOLEAN`], `i64 as u64` for
    /// [`RV_INTEGER`], `f64::to_bits` for [`RV_NUMBER`], pointer address
    /// for [`RV_LIGHTUSERDATA`], `0` for [`RV_NIL`] and [`RV_NULL`]), or
    /// the Engine-issued handle for [`RV_STRING`] through [`RV_OPAQUE`].
    pub payload: u64,
}

/// One active Pack Lua call: one [`RV_PACK_OPEN`] call, or one call of an
/// [`RvFunction`]. Valid only while that call runs, on its own thread, and
/// only as the innermost active call on that thread.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RvCx {
    /// The Engine's call token.
    pub bits: u64,
}

/// A position in a call's handle arena, returned by `mark` and passed to
/// `release_to`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RvMark {
    /// The Engine's arena mark token.
    pub bits: u64,
}

/// A table walk owned by one call, returned by `iter_begin` and stepped by
/// `iter_next`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RvIter {
    /// The Engine's iterator token.
    pub bits: u64,
}

/// Describes a Pack function passed to `new_function`. The Engine copies
/// the name, so the struct need not outlive `new_function`.
#[repr(C)]
#[derive(Debug)]
pub struct RvFunctionInfo {
    /// The size of this struct in bytes: `sizeof(RvFunctionInfo)`.
    pub size: u32,
    /// Zero.
    pub reserved: u32,
    /// The function's name, such as `url.parse`, for error messages: at
    /// most [`RV_MAX_LINE`] bytes of UTF-8.
    pub name: RvStr,
    /// The callback invoked when Lua calls the function.
    pub call: unsafe extern "C" fn(
        cx: RvCx,
        lua: *const RvLua,
        data: *mut c_void,
        args: *const RvValue,
        nargs: usize,
    ) -> RvStatus,
    /// Optional destructor for `data`; `None` (NULL in C) when `data`
    /// needs no freeing.
    pub drop_fn: Option<unsafe extern "C" fn(data: *mut c_void)>,
}

/// One method of an [`RvUserdataType`], called from Lua as `u:name(...)`.
#[repr(C)]
#[derive(Debug)]
pub struct RvMethod {
    /// The method's name, at most [`RV_MAX_NAME`] bytes of UTF-8.
    pub name: RvStr,
    /// The callback; `data` is the instance's data and `args[0]` is the
    /// instance.
    pub call: unsafe extern "C" fn(
        cx: RvCx,
        lua: *const RvLua,
        data: *mut c_void,
        args: *const RvValue,
        nargs: usize,
    ) -> RvStatus,
}

/// Describes a userdata type passed to `new_userdata`. The [`RvUserdataType`]
/// struct and its `methods` slice must stay valid for the life of the
/// Plugin. The Engine builds one protected metatable per type and VM:
/// `getmetatable` returns the type `name`, `__gc` calls `drop_fn`, and the
/// Pack never sees the metatable. Before every callback below, the Engine
/// checks that the receiver operand is an instance of this exact type and
/// raises otherwise, so `data` always belongs to this type.
#[repr(C)]
#[derive(Debug)]
pub struct RvUserdataType {
    /// The size of this struct in bytes: `sizeof(RvUserdataType)`.
    pub size: u32,
    /// How many Lua values each instance holds: 0 to
    /// [`RV_MAX_USER_VALUES`].
    pub user_values: u32,
    /// The type's name, such as `url.Url`, at most [`RV_MAX_NAME`] bytes
    /// of UTF-8.
    pub name: RvStr,
    /// The first of `method_count` methods, or NULL when `method_count` is
    /// zero.
    pub methods: *const RvMethod,
    /// How many methods `methods` points at.
    pub method_count: usize,
    /// Optional `__index` fallback when `u.key` is not among `methods`;
    /// receives `(u, key)`.
    pub index: Option<
        unsafe extern "C" fn(
            cx: RvCx,
            lua: *const RvLua,
            data: *mut c_void,
            args: *const RvValue,
            nargs: usize,
        ) -> RvStatus,
    >,
    /// Optional `__newindex` for `u.key = v`; receives `(u, key, v)`.
    /// When `None`, assigning a field raises.
    pub newindex: Option<
        unsafe extern "C" fn(
            cx: RvCx,
            lua: *const RvLua,
            data: *mut c_void,
            args: *const RvValue,
            nargs: usize,
        ) -> RvStatus,
    >,
    /// Optional `__tostring`. When `None`, `tostring(u)` returns the type
    /// `name`, never a memory address.
    pub tostring: Option<
        unsafe extern "C" fn(
            cx: RvCx,
            lua: *const RvLua,
            data: *mut c_void,
            args: *const RvValue,
            nargs: usize,
        ) -> RvStatus,
    >,
    /// Optional `__eq` for `u == v` when both operands are userdata of
    /// this type. When `None`, userdata compare by identity.
    pub eq: Option<
        unsafe extern "C" fn(
            cx: RvCx,
            lua: *const RvLua,
            data: *mut c_void,
            args: *const RvValue,
            nargs: usize,
        ) -> RvStatus,
    >,
    /// Optional `__lt` for `u < v`.
    pub lt: Option<
        unsafe extern "C" fn(
            cx: RvCx,
            lua: *const RvLua,
            data: *mut c_void,
            args: *const RvValue,
            nargs: usize,
        ) -> RvStatus,
    >,
    /// Optional `__le` for `u <= v`.
    pub le: Option<
        unsafe extern "C" fn(
            cx: RvCx,
            lua: *const RvLua,
            data: *mut c_void,
            args: *const RvValue,
            nargs: usize,
        ) -> RvStatus,
    >,
    /// Optional `__len` for `#u`.
    pub len: Option<
        unsafe extern "C" fn(
            cx: RvCx,
            lua: *const RvLua,
            data: *mut c_void,
            args: *const RvValue,
            nargs: usize,
        ) -> RvStatus,
    >,
    /// Optional `__call` for `u(...)`; `args[0]` is `u`.
    pub call: Option<
        unsafe extern "C" fn(
            cx: RvCx,
            lua: *const RvLua,
            data: *mut c_void,
            args: *const RvValue,
            nargs: usize,
        ) -> RvStatus,
    >,
    /// Frees an instance's `data` when Lua collects it or the VM closes.
    pub drop_fn: Option<unsafe extern "C" fn(data: *mut c_void)>,
}

/// A Pack function called from Lua. `args` holds `nargs` values, valid for
/// this call only. Results go through `return_values` on `lua`; returning
/// without calling it returns no values. Return [`RV_OK`], or the non-OK
/// status of an [`RvLua`] call to raise the error that call holds. It must
/// not unwind.
pub type RvFunction = unsafe extern "C" fn(
    cx: RvCx,
    lua: *const RvLua,
    data: *mut c_void,
    args: *const RvValue,
    nargs: usize,
) -> RvStatus;

/// Frees Pack data attached to a function or userdata instance. It runs
/// once: if `new_function` or `new_userdata` registration fails, or, after
/// successful registration, when Lua collects the owner or the VM closes.
/// It receives no context, may not call [`RvLua`], and must not unwind.
pub type RvDrop = unsafe extern "C" fn(data: *mut c_void);

/// The Lua API table the Host lends to [`RV_PACK_OPEN`] and to every
/// [`RvFunction`]. The Engine implements every entry with its own `mlua`.
#[repr(C)]
#[derive(Debug)]
pub struct RvLua {
    /// The size of this struct in bytes: `sizeof(RvLua)`.
    pub size: u32,
    /// Zero.
    pub reserved: u32,
    /// Holds an author error with `message` (UTF-8, at most
    /// [`RV_MAX_LINE`] bytes) and returns [`RV_ERR_LUA`].
    pub raise: unsafe extern "C" fn(cx: RvCx, message: RvStr) -> RvStatus,
    /// Reads the held error's message into `out`, valid until
    /// `clear_error` or the end of the call.
    pub error_message: unsafe extern "C" fn(cx: RvCx, out: *mut RvStr) -> RvStatus,
    /// Drops a held [`RV_ERR_LUA`], [`RV_ERR_TYPE`], or [`RV_ERR_MISUSE`].
    /// Returns [`RV_ERR_FATAL`] when a fatal error is held.
    pub clear_error: unsafe extern "C" fn(cx: RvCx) -> RvStatus,
    /// Returns [`RV_ERR_FATAL`] once the run is canceled.
    pub check_cancel: unsafe extern "C" fn(cx: RvCx) -> RvStatus,
    /// Records the current position in the call's handle arena.
    pub mark: unsafe extern "C" fn(cx: RvCx, out: *mut RvMark) -> RvStatus,
    /// Releases every handle created after `mark`. A released handle is
    /// refused afterward, even if its slot is reused.
    pub release_to: unsafe extern "C" fn(cx: RvCx, mark: RvMark) -> RvStatus,
    /// Copies `bytes` into a new Lua string handle.
    pub new_string: unsafe extern "C" fn(cx: RvCx, bytes: RvBytes, out: *mut RvValue) -> RvStatus,
    /// Borrows a Lua string's bytes, valid while `string` is. [`RV_STRING`]
    /// only: numbers are never coerced.
    pub string_bytes:
        unsafe extern "C" fn(cx: RvCx, string: RvValue, out: *mut RvBytes) -> RvStatus,
    /// Creates a new Lua table; `flags` may hold [`RV_TABLE_LIST`].
    pub new_table: unsafe extern "C" fn(
        cx: RvCx,
        list_hint: u32,
        field_hint: u32,
        flags: u32,
        out: *mut RvValue,
    ) -> RvStatus,
    /// Marks `table` as a list with `json.array(t)`'s rules: a table with
    /// any other metatable is refused.
    pub mark_list: unsafe extern "C" fn(cx: RvCx, table: RvValue) -> RvStatus,
    /// Writes `1` to `out` when `value` is a table with the list marker,
    /// and `0` otherwise.
    pub is_list: unsafe extern "C" fn(cx: RvCx, value: RvValue, out: *mut u32) -> RvStatus,
    /// `object[key]`, running `__index` as Lua does. `object` is a table
    /// or userdata.
    pub get: unsafe extern "C" fn(
        cx: RvCx,
        object: RvValue,
        key: RvValue,
        out: *mut RvValue,
    ) -> RvStatus,
    /// `object[name]`, running `__index` as Lua does.
    pub get_field:
        unsafe extern "C" fn(cx: RvCx, object: RvValue, name: RvStr, out: *mut RvValue) -> RvStatus,
    /// `table[key]` without metamethods.
    pub raw_get:
        unsafe extern "C" fn(cx: RvCx, table: RvValue, key: RvValue, out: *mut RvValue) -> RvStatus,
    /// `object[key] = value`, running `__newindex` as Lua does, so `var`
    /// validation and every read-only refusal apply.
    pub set:
        unsafe extern "C" fn(cx: RvCx, object: RvValue, key: RvValue, value: RvValue) -> RvStatus,
    /// `object[name] = value`, running `__newindex` as Lua does.
    pub set_field:
        unsafe extern "C" fn(cx: RvCx, object: RvValue, name: RvStr, value: RvValue) -> RvStatus,
    /// A table's border length, without `__len`, unsealing table-backed
    /// Engine views.
    pub raw_len: unsafe extern "C" fn(cx: RvCx, table: RvValue, out: *mut i64) -> RvStatus,
    /// `setmetatable(table, metatable)` with Lua's protection rules,
    /// refusing any metatable holding `__gc`, `__mode`, or `__close`.
    pub set_metatable:
        unsafe extern "C" fn(cx: RvCx, table: RvValue, metatable: RvValue) -> RvStatus,
    /// `rawequal(a, b)` without metamethods: byte equality for strings,
    /// value equality for scalars, and object identity for tables,
    /// functions, userdata, and opaque handles.
    pub raw_equal:
        unsafe extern "C" fn(cx: RvCx, a: RvValue, b: RvValue, out: *mut u32) -> RvStatus,
    /// Captures a table's keys once in the Engine's deterministic `pairs`
    /// order (unsealing table-backed Engine views).
    pub iter_begin: unsafe extern "C" fn(cx: RvCx, table: RvValue, out: *mut RvIter) -> RvStatus,
    /// Advances `iter` to the next live entry. At the end, writes `1` to
    /// `done` and `nil` to `key` and `value`.
    pub iter_next: unsafe extern "C" fn(
        cx: RvCx,
        iter: RvIter,
        key: *mut RvValue,
        value: *mut RvValue,
        done: *mut u32,
    ) -> RvStatus,
    /// Creates a Lua function backed by `info->call`. Ownership of `data`
    /// passes to the Engine on every path (freed via `info->drop_fn` on
    /// failure or when Lua collects the function).
    pub new_function: unsafe extern "C" fn(
        cx: RvCx,
        info: *const RvFunctionInfo,
        data: *mut c_void,
        out: *mut RvValue,
    ) -> RvStatus,
    /// Calls `callee(args...)`, keeping `nresults` results and filling
    /// missing ones with `nil`. A yield inside fails as [`RV_ERR_LUA`].
    pub call: unsafe extern "C" fn(
        cx: RvCx,
        callee: RvValue,
        args: *const RvValue,
        nargs: usize,
        results: *mut RvValue,
        nresults: usize,
    ) -> RvStatus,
    /// Sets the current [`RvFunction`]'s return values; a second call
    /// replaces the first. Refused inside [`RV_PACK_OPEN`].
    pub return_values:
        unsafe extern "C" fn(cx: RvCx, values: *const RvValue, count: usize) -> RvStatus,
    /// Creates a new userdata instance of `ty`. Ownership of `data` passes
    /// to the Engine on every path and is freed with `ty->drop_fn`.
    pub new_userdata: unsafe extern "C" fn(
        cx: RvCx,
        ty: *const RvUserdataType,
        data: *mut c_void,
        out: *mut RvValue,
    ) -> RvStatus,
    /// Reads the `data` pointer of an instance of `ty`, or returns
    /// [`RV_ERR_TYPE`] for any other value.
    pub userdata_data: unsafe extern "C" fn(
        cx: RvCx,
        value: RvValue,
        ty: *const RvUserdataType,
        out: *mut *mut c_void,
    ) -> RvStatus,
    /// Reads user value slot `index` (below `ty->user_values`) on an
    /// instance of `ty`.
    pub get_user_value: unsafe extern "C" fn(
        cx: RvCx,
        value: RvValue,
        ty: *const RvUserdataType,
        index: u32,
        out: *mut RvValue,
    ) -> RvStatus,
    /// Writes `item` to user value slot `index` (below `ty->user_values`)
    /// on an instance of `ty`.
    pub set_user_value: unsafe extern "C" fn(
        cx: RvCx,
        value: RvValue,
        ty: *const RvUserdataType,
        index: u32,
        item: RvValue,
    ) -> RvStatus,
    /// Parses `json` as `json.decode` does (lists marked, `null` as
    /// `json.null`, up to 8,388,608 bytes and 127 levels), prefixing
    /// errors with `who`.
    pub from_json:
        unsafe extern "C" fn(cx: RvCx, who: RvStr, json: RvStr, out: *mut RvValue) -> RvStatus,
    /// Encodes `value` as `json.encode` does, reading through Engine views,
    /// and returns a Lua string in `out`, prefixing errors with `who`.
    pub to_json:
        unsafe extern "C" fn(cx: RvCx, who: RvStr, value: RvValue, out: *mut RvValue) -> RvStatus,
}

/// The arguments of [`RV_PACK_OPEN`]: the Pack's id, its prelude
/// environment table `env`, the [`RvLua`] call context and function table,
/// and `refuse`.
#[repr(C)]
#[derive(Debug)]
pub struct RvPackOpenArgs {
    /// The size of this struct in bytes: `sizeof(RvPackOpenArgs)`.
    pub size: u32,
    /// Zero.
    pub reserved: u32,
    /// The Host's context for `refuse`. The Plugin never reads through it.
    pub ctx: *mut c_void,
    /// The [`RvLua`] context for this `open` call.
    pub lua_cx: RvCx,
    /// The Pack's id, the second segment of its name, such as `url`.
    pub pack_id: RvStr,
    /// The Pack's prelude environment table (`RV_TABLE`): every field set
    /// on it becomes a global in the section VM once `open` and any
    /// `lua_prelude` return.
    pub env: RvValue,
    /// The Engine's Lua API table, valid for the life of the process.
    pub lua: *const RvLua,
    /// Declines to open the prelude, at most once, with a UTF-8 reason of
    /// at most [`RV_MAX_LINE`] bytes that a model can read; returns
    /// [`RV_ERR_REFUSED`]. The section entry fails.
    pub refuse: unsafe extern "C" fn(ctx: *mut c_void, reason: RvStr) -> RvStatus,
}

/// The arguments of [`RV_PACK_HELP`]: the Pack name, an optional tool name,
/// and the functions the Plugin may call while answering, each taking `ctx`
/// first.
#[repr(C)]
#[derive(Debug)]
pub struct RvPackHelpArgs {
    /// The size of this struct in bytes: `sizeof(RvPackHelpArgs)`.
    pub size: u32,
    /// Zero.
    pub reserved: u32,
    /// The Host's context for this call, passed back as the first argument
    /// of each function below. The Plugin never reads through it.
    pub ctx: *mut c_void,
    /// The name of the Pack, as the Plugin gave it to `insert_pack`.
    pub pack: RvStr,
    /// The tool's name within the Pack, or empty (`{NULL, 0}`) to request
    /// the Pack's help and generic schemas.
    pub tool: RvStr,
    /// Declines the help query, at most once, with a UTF-8 reason of at
    /// most [`RV_MAX_LINE`] bytes; returns [`RV_ERR_REFUSED`].
    pub refuse: unsafe extern "C" fn(ctx: *mut c_void, reason: RvStr) -> RvStatus,
    /// Supplies the UTF-8 Markdown help text, at most once, of at most
    /// [`RV_MAX_HELP`] bytes. Omit calling it (or pass empty text) when no
    /// help exists for the requested Pack or tool.
    pub set_help: unsafe extern "C" fn(ctx: *mut c_void, help: RvStr) -> RvStatus,
    /// Adds a generic tool only when `tool` is empty. Names must be unique
    /// and each tool follows the rules of [`RvPackNewArgs`].
    pub add_tool: unsafe extern "C" fn(ctx: *mut c_void, info: *const RvToolInfo) -> RvStatus,
}

/// One call into a Plugin's entry point.
#[repr(C)]
#[derive(Debug)]
pub struct RvCall {
    /// The size of this struct in bytes: `sizeof(RvCall)`.
    pub size: u32,
    /// The operation.
    pub verb: RvVerb,
    /// What the Host reports on every call.
    pub host: *const RvHost,
    /// The Plugin instance: NULL going into [`RV_PLUGIN_LOAD`], which sets
    /// it, and that pointer on every later call.
    pub plugin: *mut c_void,
    /// One run's instance of a Pack: NULL going into [`RV_PACK_NEW`],
    /// which sets it, that pointer on [`RV_PACK_PREPARE`], [`RV_PACK_DELETE`],
    /// [`RV_PACK_RENDER`], [`RV_PACK_OBSERVE_REPLAY`], [`RV_PACK_OPEN`], [`RV_TOOL_CALL`], and
    /// [`RV_TOOL_CANCEL`], and NULL otherwise.
    pub pack_run: *mut c_void,
    /// The verb's own arguments: an [`RvLoadArgs`] for [`RV_PLUGIN_LOAD`],
    /// an [`RvPackNewArgs`] for [`RV_PACK_NEW`] and [`RV_PACK_PREPARE`], an [`RvPackRenderArgs`]
    /// for [`RV_PACK_RENDER`], an [`RvPackOpenArgs`] for [`RV_PACK_OPEN`],
    /// an [`RvPackHelpArgs`] for [`RV_PACK_HELP`], an [`RvToolCallArgs`]
    /// for [`RV_TOOL_CALL`], an [`RvAttachArgs`] for [`RV_HOST_ATTACH`],
    /// an [`RvRunBeginArgs`] for [`RV_RUN_BEGIN`], an [`RvPackObserveReplayArgs`]
    /// for [`RV_PACK_OBSERVE_REPLAY`], and NULL otherwise.
    pub args: *const c_void,
    /// The state of one tool call: NULL going into the call's first
    /// [`RV_TOOL_CALL`], what the last step left on each later step and on
    /// [`RV_TOOL_CANCEL`], and NULL otherwise.
    pub tool_call: *mut c_void,
    /// NULL going into [`RV_HOST_ATTACH`]. Its output on all run, Pack
    /// and tool verbs for this Host except [`RV_PACK_HELP`], and on
    /// [`RV_HOST_DETACH`]. NULL otherwise.
    pub plugin_host: *mut c_void,
    /// NULL going into [`RV_RUN_BEGIN`]. Its output on all execution Pack
    /// and tool verbs and [`RV_RUN_END`]. NULL otherwise.
    pub plugin_run: *mut c_void,
    /// The Host's resources for this operation as UTF-8 JSON object text
    /// (defaulting to `{}`), lent only for this entry call. Copy anything
    /// kept past return. Never log it or quote it in errors.
    ///
    /// Live operations read one snapshot at operation start:
    /// `RV_PACK_NEW`'s snapshot is reused on every `RV_PACK_PREPARE` poll,
    /// and step 1's snapshot of `RV_TOOL_CALL` is reused on later steps.
    /// Restore, replay, help, and teardown verbs receive `{}`.
    pub resources: RvStr,
}

/// The shape of every Plugin entry point. The header declares the one a
/// library Plugin exports, `runvil_plugin`, instead of this type.
///
/// The entry point must not unwind: a Rust panic across `extern "C"`
/// aborts the process.
pub type PluginEntry = unsafe extern "C" fn(*mut RvCall) -> RvStatus;

#[cfg(test)]
mod tests {
    //! The contract's layout on 64-bit targets, the numbers no version may
    //! change, and the crate version that names the contract's version.

    #[cfg(target_pointer_width = "64")]
    use core::mem::{offset_of, size_of};

    use super::{
        RV_API_MAJOR, RV_API_MINOR, RV_BOOLEAN, RV_CALLER_MODEL, RV_CALLER_SCRIPT, RV_ERR_FATAL,
        RV_ERR_FILE, RV_ERR_LUA, RV_ERR_MISUSE, RV_ERR_REFUSED, RV_ERR_TYPE, RV_ERR_UNSUPPORTED,
        RV_FILE_ERROR_ALREADY_EXISTS, RV_FILE_ERROR_CONFLICT, RV_FILE_ERROR_DENIED,
        RV_FILE_ERROR_IO, RV_FILE_ERROR_IS_A_DIRECTORY, RV_FILE_ERROR_NOT_A_DIRECTORY,
        RV_FILE_ERROR_NOT_EMPTY, RV_FILE_ERROR_NOT_FOUND, RV_FILE_ERROR_OTHER,
        RV_FILE_TYPE_DIRECTORY, RV_FILE_TYPE_FILE, RV_FILE_TYPE_OTHER, RV_FILE_TYPE_SYMLINK,
        RV_FUNCTION, RV_HOST_ATTACH, RV_HOST_DETACH, RV_INTEGER, RV_LIGHTUSERDATA, RV_MAX_HELP,
        RV_MAX_LINE, RV_MAX_NAME, RV_MAX_PATH, RV_MAX_RESULT, RV_MAX_TOOL_JSON, RV_MAX_TOOL_TEXT,
        RV_MAX_USER_VALUES, RV_MAX_VALUES, RV_MAX_WRITE, RV_NIL, RV_NULL, RV_NUMBER, RV_OK,
        RV_OPAQUE, RV_PACK_DELETE, RV_PACK_HELP, RV_PACK_NEW, RV_PACK_OBSERVE_REPLAY, RV_PACK_OPEN,
        RV_PACK_PREPARE, RV_PACK_RENDER, RV_PENDING, RV_PLUGIN_LOAD, RV_PLUGIN_UNLOAD,
        RV_RESULT_BACKEND, RV_RESULT_INVALID_ARGUMENTS, RV_RESULT_OTHER, RV_RESULT_TRANSPORT,
        RV_RESULT_TRUSTED, RV_RESULT_UNTRUSTED, RV_RUN_BEGIN, RV_RUN_END, RV_STRING, RV_TABLE,
        RV_TABLE_LIST, RV_TOOL_CALL, RV_TOOL_CANCEL, RV_USERDATA,
    };
    #[cfg(target_pointer_width = "64")]
    use super::{
        RvAttachArgs, RvBytes, RvCall, RvCx, RvDirEntries, RvDirEntry, RvFileAnswer, RvFileError,
        RvFunctionInfo, RvHost, RvIter, RvLoadArgs, RvLua, RvMark, RvMethod, RvPackHelpArgs,
        RvPackInfo, RvPackNewArgs, RvPackObserveReplayArgs, RvPackOpenArgs, RvPackRenderArgs,
        RvPluginInfo, RvRunBeginArgs, RvStat, RvStr, RvToolCallArgs, RvToolInfo, RvToolResult,
        RvUserdataType, RvValue, RvWaker,
    };

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn a_string_is_a_pointer_then_a_length() {
        assert_eq!(size_of::<RvStr>(), 16);
        assert_eq!(offset_of!(RvStr, ptr), 0);
        assert_eq!(offset_of!(RvStr, len), 8);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_plugin_info_keeps_its_layout() {
        assert_eq!(size_of::<RvPluginInfo>(), 40);
        assert_eq!(offset_of!(RvPluginInfo, size), 0);
        assert_eq!(offset_of!(RvPluginInfo, reserved), 4);
        assert_eq!(offset_of!(RvPluginInfo, name), 8);
        assert_eq!(offset_of!(RvPluginInfo, version), 24);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_pack_info_keeps_its_layout() {
        assert_eq!(size_of::<RvPackInfo>(), 56);
        assert_eq!(offset_of!(RvPackInfo, size), 0);
        assert_eq!(offset_of!(RvPackInfo, reserved), 4);
        assert_eq!(offset_of!(RvPackInfo, name), 8);
        assert_eq!(offset_of!(RvPackInfo, description), 24);
        assert_eq!(offset_of!(RvPackInfo, lua_prelude), 40);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_tool_info_keeps_its_layout() {
        assert_eq!(size_of::<RvToolInfo>(), 24);
        assert_eq!(offset_of!(RvToolInfo, size), 0);
        assert_eq!(offset_of!(RvToolInfo, reserved), 4);
        assert_eq!(offset_of!(RvToolInfo, json), 8);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_tool_result_keeps_its_layout() {
        assert_eq!(size_of::<RvToolResult>(), 24);
        assert_eq!(offset_of!(RvToolResult, size), 0);
        assert_eq!(offset_of!(RvToolResult, kind), 4);
        assert_eq!(offset_of!(RvToolResult, text), 8);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn what_a_file_answer_holds_keeps_its_layout() {
        assert_eq!(size_of::<RvBytes>(), 16);
        assert_eq!(offset_of!(RvBytes, ptr), 0);
        assert_eq!(offset_of!(RvBytes, len), 8);

        assert_eq!(size_of::<RvStat>(), 16);
        assert_eq!(offset_of!(RvStat, file_type), 0);
        assert_eq!(offset_of!(RvStat, reserved), 4);
        assert_eq!(offset_of!(RvStat, len), 8);

        assert_eq!(size_of::<RvDirEntry>(), 32);
        assert_eq!(offset_of!(RvDirEntry, name), 0);
        assert_eq!(offset_of!(RvDirEntry, stat), 16);

        assert_eq!(size_of::<RvDirEntries>(), 16);
        assert_eq!(offset_of!(RvDirEntries, ptr), 0);
        assert_eq!(offset_of!(RvDirEntries, len), 8);

        assert_eq!(size_of::<RvFileError>(), 24);
        assert_eq!(offset_of!(RvFileError, kind), 0);
        assert_eq!(offset_of!(RvFileError, reserved), 4);
        assert_eq!(offset_of!(RvFileError, text), 8);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_file_answer_keeps_its_layout() {
        assert_eq!(size_of::<RvFileAnswer>(), 80);
        assert_eq!(offset_of!(RvFileAnswer, size), 0);
        assert_eq!(offset_of!(RvFileAnswer, status), 4);
        assert_eq!(offset_of!(RvFileAnswer, stat), 8);
        assert_eq!(offset_of!(RvFileAnswer, entries), 24);
        assert_eq!(offset_of!(RvFileAnswer, bytes), 40);
        assert_eq!(offset_of!(RvFileAnswer, error), 56);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_host_keeps_its_layout() {
        assert_eq!(size_of::<RvHost>(), 16);
        assert_eq!(offset_of!(RvHost, size), 0);
        assert_eq!(offset_of!(RvHost, api_major), 4);
        assert_eq!(offset_of!(RvHost, api_minor), 8);
        assert_eq!(offset_of!(RvHost, reserved), 12);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_load_arguments_keep_their_layout() {
        assert_eq!(size_of::<RvLoadArgs>(), 56);
        assert_eq!(offset_of!(RvLoadArgs, reserved_credentials), 40);
        assert_eq!(offset_of!(RvLoadArgs, size), 0);
        assert_eq!(offset_of!(RvLoadArgs, reserved), 4);
        assert_eq!(offset_of!(RvLoadArgs, ctx), 8);
        assert_eq!(offset_of!(RvLoadArgs, refuse), 16);
        assert_eq!(offset_of!(RvLoadArgs, describe_plugin), 24);
        assert_eq!(offset_of!(RvLoadArgs, insert_pack), 32);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_scope_arguments_keep_their_layout() {
        assert_eq!(size_of::<RvAttachArgs>(), 40);
        assert_eq!(offset_of!(RvAttachArgs, reserved_settings), 24);
        assert_eq!(offset_of!(RvAttachArgs, size), 0);
        assert_eq!(offset_of!(RvAttachArgs, reserved), 4);
        assert_eq!(offset_of!(RvAttachArgs, ctx), 8);
        assert_eq!(offset_of!(RvAttachArgs, refuse), 16);
        assert_eq!(size_of::<RvRunBeginArgs>(), 24);
        assert_eq!(offset_of!(RvRunBeginArgs, size), 0);
        assert_eq!(offset_of!(RvRunBeginArgs, reserved), 4);
        assert_eq!(offset_of!(RvRunBeginArgs, ctx), 8);
        assert_eq!(offset_of!(RvRunBeginArgs, refuse), 16);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_pack_new_arguments_keep_their_layout() {
        assert_eq!(size_of::<RvPackNewArgs>(), 88);
        assert_eq!(offset_of!(RvPackNewArgs, preparation), 48);
        assert_eq!(offset_of!(RvPackNewArgs, waker), 64);
        assert_eq!(offset_of!(RvPackNewArgs, set_metadata), 80);
        assert_eq!(offset_of!(RvPackNewArgs, size), 0);
        assert_eq!(offset_of!(RvPackNewArgs, reserved), 4);
        assert_eq!(offset_of!(RvPackNewArgs, ctx), 8);
        assert_eq!(offset_of!(RvPackNewArgs, pack), 16);
        assert_eq!(offset_of!(RvPackNewArgs, refuse), 32);
        assert_eq!(offset_of!(RvPackNewArgs, add_tool), 40);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_pack_render_arguments_keep_their_layout() {
        assert_eq!(size_of::<RvPackRenderArgs>(), 80);
        assert_eq!(offset_of!(RvPackRenderArgs, size), 0);
        assert_eq!(offset_of!(RvPackRenderArgs, reserved), 4);
        assert_eq!(offset_of!(RvPackRenderArgs, ctx), 8);
        assert_eq!(offset_of!(RvPackRenderArgs, entry), 16);
        assert_eq!(offset_of!(RvPackRenderArgs, model), 32);
        assert_eq!(offset_of!(RvPackRenderArgs, offered), 48);
        assert_eq!(offset_of!(RvPackRenderArgs, offered_len), 56);
        assert_eq!(offset_of!(RvPackRenderArgs, refuse), 64);
        assert_eq!(offset_of!(RvPackRenderArgs, add_tool), 72);

        assert_eq!(size_of::<RvPackObserveReplayArgs>(), 112);
        assert_eq!(offset_of!(RvPackObserveReplayArgs, size), 0);
        assert_eq!(offset_of!(RvPackObserveReplayArgs, caller), 4);
        assert_eq!(offset_of!(RvPackObserveReplayArgs, ctx), 8);
        assert_eq!(offset_of!(RvPackObserveReplayArgs, tool), 16);
        assert_eq!(offset_of!(RvPackObserveReplayArgs, arguments), 32);
        assert_eq!(offset_of!(RvPackObserveReplayArgs, section), 48);
        assert_eq!(offset_of!(RvPackObserveReplayArgs, entry), 64);
        assert_eq!(offset_of!(RvPackObserveReplayArgs, model), 80);
        assert_eq!(offset_of!(RvPackObserveReplayArgs, result), 96);
        assert_eq!(offset_of!(RvPackObserveReplayArgs, refuse), 104);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_waker_keeps_its_layout() {
        assert_eq!(size_of::<RvWaker>(), 16);
        assert_eq!(offset_of!(RvWaker, ctx), 0);
        assert_eq!(offset_of!(RvWaker, wake), 8);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_tool_call_arguments_keep_their_layout() {
        assert_eq!(size_of::<RvToolCallArgs>(), 240);
        assert_eq!(offset_of!(RvToolCallArgs, size), 0);
        assert_eq!(offset_of!(RvToolCallArgs, caller), 4);
        assert_eq!(offset_of!(RvToolCallArgs, ctx), 8);
        assert_eq!(offset_of!(RvToolCallArgs, tool), 16);
        assert_eq!(offset_of!(RvToolCallArgs, arguments), 32);
        assert_eq!(offset_of!(RvToolCallArgs, finish), 48);
        assert_eq!(offset_of!(RvToolCallArgs, file_stat), 56);
        assert_eq!(offset_of!(RvToolCallArgs, file_list), 64);
        assert_eq!(offset_of!(RvToolCallArgs, file_read), 72);
        assert_eq!(offset_of!(RvToolCallArgs, answer), 80);
        assert_eq!(offset_of!(RvToolCallArgs, file_write), 88);
        assert_eq!(offset_of!(RvToolCallArgs, file_append), 96);
        assert_eq!(offset_of!(RvToolCallArgs, file_mkdir), 104);
        assert_eq!(offset_of!(RvToolCallArgs, file_remove), 112);
        assert_eq!(offset_of!(RvToolCallArgs, file_rename), 120);
        assert_eq!(offset_of!(RvToolCallArgs, file_copy), 128);
        assert_eq!(offset_of!(RvToolCallArgs, reserved_resources), 136);
        assert_eq!(offset_of!(RvToolCallArgs, waker), 152);
        assert_eq!(offset_of!(RvToolCallArgs, section), 168);
        assert_eq!(offset_of!(RvToolCallArgs, entry), 184);
        assert_eq!(offset_of!(RvToolCallArgs, model), 200);
        assert_eq!(offset_of!(RvToolCallArgs, emit), 216);
        assert_eq!(offset_of!(RvToolCallArgs, request_permission), 224);
        assert_eq!(offset_of!(RvToolCallArgs, permission_answer), 232);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_lua_types_keep_their_layout() {
        assert_eq!(size_of::<RvValue>(), 16);
        assert_eq!(offset_of!(RvValue, kind), 0);
        assert_eq!(offset_of!(RvValue, reserved), 4);
        assert_eq!(offset_of!(RvValue, payload), 8);

        assert_eq!(size_of::<RvCx>(), 8);
        assert_eq!(offset_of!(RvCx, bits), 0);
        assert_eq!(size_of::<RvMark>(), 8);
        assert_eq!(offset_of!(RvMark, bits), 0);
        assert_eq!(size_of::<RvIter>(), 8);
        assert_eq!(offset_of!(RvIter, bits), 0);

        assert_eq!(size_of::<RvFunctionInfo>(), 40);
        assert_eq!(offset_of!(RvFunctionInfo, size), 0);
        assert_eq!(offset_of!(RvFunctionInfo, reserved), 4);
        assert_eq!(offset_of!(RvFunctionInfo, name), 8);
        assert_eq!(offset_of!(RvFunctionInfo, call), 24);
        assert_eq!(offset_of!(RvFunctionInfo, drop_fn), 32);

        assert_eq!(size_of::<RvMethod>(), 24);
        assert_eq!(offset_of!(RvMethod, name), 0);
        assert_eq!(offset_of!(RvMethod, call), 16);

        assert_eq!(size_of::<RvUserdataType>(), 112);
        assert_eq!(offset_of!(RvUserdataType, size), 0);
        assert_eq!(offset_of!(RvUserdataType, user_values), 4);
        assert_eq!(offset_of!(RvUserdataType, name), 8);
        assert_eq!(offset_of!(RvUserdataType, methods), 24);
        assert_eq!(offset_of!(RvUserdataType, method_count), 32);
        assert_eq!(offset_of!(RvUserdataType, index), 40);
        assert_eq!(offset_of!(RvUserdataType, newindex), 48);
        assert_eq!(offset_of!(RvUserdataType, tostring), 56);
        assert_eq!(offset_of!(RvUserdataType, eq), 64);
        assert_eq!(offset_of!(RvUserdataType, lt), 72);
        assert_eq!(offset_of!(RvUserdataType, le), 80);
        assert_eq!(offset_of!(RvUserdataType, len), 88);
        assert_eq!(offset_of!(RvUserdataType, call), 96);
        assert_eq!(offset_of!(RvUserdataType, drop_fn), 104);

        assert_eq!(size_of::<RvLua>(), 248);
        assert_eq!(offset_of!(RvLua, size), 0);
        assert_eq!(offset_of!(RvLua, reserved), 4);
        assert_eq!(offset_of!(RvLua, raise), 8);
        assert_eq!(offset_of!(RvLua, error_message), 16);
        assert_eq!(offset_of!(RvLua, clear_error), 24);
        assert_eq!(offset_of!(RvLua, check_cancel), 32);
        assert_eq!(offset_of!(RvLua, mark), 40);
        assert_eq!(offset_of!(RvLua, release_to), 48);
        assert_eq!(offset_of!(RvLua, new_string), 56);
        assert_eq!(offset_of!(RvLua, string_bytes), 64);
        assert_eq!(offset_of!(RvLua, new_table), 72);
        assert_eq!(offset_of!(RvLua, mark_list), 80);
        assert_eq!(offset_of!(RvLua, is_list), 88);
        assert_eq!(offset_of!(RvLua, get), 96);
        assert_eq!(offset_of!(RvLua, get_field), 104);
        assert_eq!(offset_of!(RvLua, raw_get), 112);
        assert_eq!(offset_of!(RvLua, set), 120);
        assert_eq!(offset_of!(RvLua, set_field), 128);
        assert_eq!(offset_of!(RvLua, raw_len), 136);
        assert_eq!(offset_of!(RvLua, set_metatable), 144);
        assert_eq!(offset_of!(RvLua, raw_equal), 152);
        assert_eq!(offset_of!(RvLua, iter_begin), 160);
        assert_eq!(offset_of!(RvLua, iter_next), 168);
        assert_eq!(offset_of!(RvLua, new_function), 176);
        assert_eq!(offset_of!(RvLua, call), 184);
        assert_eq!(offset_of!(RvLua, return_values), 192);
        assert_eq!(offset_of!(RvLua, new_userdata), 200);
        assert_eq!(offset_of!(RvLua, userdata_data), 208);
        assert_eq!(offset_of!(RvLua, get_user_value), 216);
        assert_eq!(offset_of!(RvLua, set_user_value), 224);
        assert_eq!(offset_of!(RvLua, from_json), 232);
        assert_eq!(offset_of!(RvLua, to_json), 240);

        assert_eq!(size_of::<RvPackOpenArgs>(), 72);
        assert_eq!(offset_of!(RvPackOpenArgs, size), 0);
        assert_eq!(offset_of!(RvPackOpenArgs, reserved), 4);
        assert_eq!(offset_of!(RvPackOpenArgs, ctx), 8);
        assert_eq!(offset_of!(RvPackOpenArgs, lua_cx), 16);
        assert_eq!(offset_of!(RvPackOpenArgs, pack_id), 24);
        assert_eq!(offset_of!(RvPackOpenArgs, env), 40);
        assert_eq!(offset_of!(RvPackOpenArgs, lua), 56);
        assert_eq!(offset_of!(RvPackOpenArgs, refuse), 64);

        assert_eq!(size_of::<RvPackHelpArgs>(), 72);
        assert_eq!(offset_of!(RvPackHelpArgs, size), 0);
        assert_eq!(offset_of!(RvPackHelpArgs, reserved), 4);
        assert_eq!(offset_of!(RvPackHelpArgs, ctx), 8);
        assert_eq!(offset_of!(RvPackHelpArgs, pack), 16);
        assert_eq!(offset_of!(RvPackHelpArgs, tool), 32);
        assert_eq!(offset_of!(RvPackHelpArgs, refuse), 48);
        assert_eq!(offset_of!(RvPackHelpArgs, set_help), 56);
        assert_eq!(offset_of!(RvPackHelpArgs, add_tool), 64);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn the_call_keeps_its_layout() {
        assert_eq!(size_of::<RvCall>(), 80);
        assert_eq!(offset_of!(RvCall, size), 0);
        assert_eq!(offset_of!(RvCall, verb), 4);
        assert_eq!(offset_of!(RvCall, host), 8);
        assert_eq!(offset_of!(RvCall, plugin), 16);
        assert_eq!(offset_of!(RvCall, pack_run), 24);
        assert_eq!(offset_of!(RvCall, args), 32);
        assert_eq!(offset_of!(RvCall, tool_call), 40);
        assert_eq!(offset_of!(RvCall, plugin_host), 48);
        assert_eq!(offset_of!(RvCall, plugin_run), 56);
        assert_eq!(offset_of!(RvCall, resources), 64);
    }

    #[test]
    fn the_status_codes_keep_their_numbers() {
        assert_eq!(RV_OK, 0);
        assert_eq!(RV_ERR_LUA, 1);
        assert_eq!(RV_ERR_FATAL, 2);
        assert_eq!(RV_ERR_TYPE, 3);
        assert_eq!(RV_ERR_MISUSE, 4);
        assert_eq!(RV_ERR_REFUSED, 5);
        assert_eq!(RV_ERR_UNSUPPORTED, 6);
        assert_eq!(RV_PENDING, 7);
        assert_eq!(RV_ERR_FILE, 8);
    }

    #[test]
    fn the_byte_limits_keep_their_numbers() {
        assert_eq!(RV_MAX_NAME, 64);
        assert_eq!(RV_MAX_LINE, 1024);
        assert_eq!(RV_MAX_PATH, 4096);
        assert_eq!(RV_MAX_TOOL_TEXT, 65536);
        assert_eq!(RV_MAX_HELP, 131_072);
        assert_eq!(RV_MAX_TOOL_JSON, 262_144);
        assert_eq!(RV_MAX_RESULT, 16_777_216);
        assert_eq!(RV_MAX_WRITE, 16_777_216);
        assert_eq!(RV_MAX_VALUES, 255);
        assert_eq!(RV_MAX_USER_VALUES, 4);
        assert_eq!(RV_TABLE_LIST, 1);
    }

    #[test]
    fn the_lua_kinds_keep_their_numbers() {
        assert_eq!(RV_NIL, 0);
        assert_eq!(RV_BOOLEAN, 1);
        assert_eq!(RV_INTEGER, 2);
        assert_eq!(RV_NUMBER, 3);
        assert_eq!(RV_NULL, 4);
        assert_eq!(RV_LIGHTUSERDATA, 5);
        assert_eq!(RV_STRING, 6);
        assert_eq!(RV_TABLE, 7);
        assert_eq!(RV_FUNCTION, 8);
        assert_eq!(RV_USERDATA, 9);
        assert_eq!(RV_OPAQUE, 10);
    }

    #[test]
    fn the_callers_keep_their_numbers() {
        assert_eq!(RV_CALLER_MODEL, 0);
        assert_eq!(RV_CALLER_SCRIPT, 1);
    }

    #[test]
    fn the_file_types_and_the_file_error_kinds_keep_their_numbers() {
        assert_eq!(RV_FILE_TYPE_OTHER, 0);
        assert_eq!(RV_FILE_TYPE_FILE, 1);
        assert_eq!(RV_FILE_TYPE_DIRECTORY, 2);
        assert_eq!(RV_FILE_TYPE_SYMLINK, 3);
        assert_eq!(RV_FILE_ERROR_OTHER, 0);
        assert_eq!(RV_FILE_ERROR_NOT_FOUND, 1);
        assert_eq!(RV_FILE_ERROR_NOT_A_DIRECTORY, 2);
        assert_eq!(RV_FILE_ERROR_IS_A_DIRECTORY, 3);
        assert_eq!(RV_FILE_ERROR_DENIED, 4);
        assert_eq!(RV_FILE_ERROR_CONFLICT, 5);
        assert_eq!(RV_FILE_ERROR_IO, 6);
        assert_eq!(RV_FILE_ERROR_ALREADY_EXISTS, 7);
        assert_eq!(RV_FILE_ERROR_NOT_EMPTY, 8);
    }

    #[test]
    fn the_verbs_keep_their_numbers() {
        assert_eq!(RV_PLUGIN_LOAD, 1);
        assert_eq!(RV_PLUGIN_UNLOAD, 2);
        assert_eq!(RV_PACK_NEW, 3);
        assert_eq!(RV_PACK_DELETE, 4);
        assert_eq!(RV_TOOL_CALL, 5);
        assert_eq!(RV_TOOL_CANCEL, 6);
        assert_eq!(RV_PACK_RENDER, 7);
        assert_eq!(RV_PACK_OPEN, 8);
        assert_eq!(RV_PACK_HELP, 9);
        assert_eq!(RV_HOST_ATTACH, 10);
        assert_eq!(RV_HOST_DETACH, 11);
        assert_eq!(RV_RUN_BEGIN, 12);
        assert_eq!(RV_RUN_END, 13);
        assert_eq!(RV_PACK_PREPARE, 14);
        assert_eq!(RV_PACK_OBSERVE_REPLAY, 15);
    }

    #[test]
    fn the_result_kinds_keep_their_numbers() {
        assert_eq!(RV_RESULT_UNTRUSTED, 0);
        assert_eq!(RV_RESULT_TRUSTED, 1);
        assert_eq!(RV_RESULT_INVALID_ARGUMENTS, 2);
        assert_eq!(RV_RESULT_BACKEND, 3);
        assert_eq!(RV_RESULT_TRANSPORT, 4);
        assert_eq!(RV_RESULT_OTHER, 5);
    }

    #[test]
    fn the_crate_version_is_the_contract_version() {
        assert_eq!(env!("CARGO_PKG_VERSION_MAJOR"), RV_API_MAJOR.to_string());
        assert_eq!(env!("CARGO_PKG_VERSION_MINOR"), RV_API_MINOR.to_string());
    }
}
