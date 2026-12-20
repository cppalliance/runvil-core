//! The rules of `models.loop`, `models.compact`, and `models.stop`, run in
//! Rust behind the loop shim.
//!
//! `models.loop` is a one-line entry over a Lua trampoline in
//! `__impl_coro.lua` over `loop_begin`, which this module builds, and the
//! step closure each call returns, which owns that call's machine.
//! `models.loop` takes an optional leading model handle, which runs every
//! round on that handle's frozen binding. `models.compact` is a second
//! entry over the same trampoline and `compact_begin`, running one
//! compaction pass over the section's `messages` list on the given model
//! handle or the section's current model. `models.stop` is a synchronous
//! callback that marks the active `models.loop` turn to return cleanly once
//! the current tool-call batch finishes and commits, unless a sibling call
//! in that same turn failed argument validation. A Rust function called from
//! Lua cannot yield, and cannot call a Lua function that may yield, so each
//! step returns to the trampoline with one action, named by its tag:
//! `"yield"` a request and pass every resume value back; call a `"handler"`
//! between `enter_adhoc_handler()` and `leave_adhoc_handler()` under the
//! raw `pcall` and pass `ok` and the first result back; `"raise"` a value
//! with `error(value, 0)`; or `"return"` nil. This adapter reads the values
//! the trampoline passes into the machine's typed input, steps the machine,
//! and turns its next step into that action.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mlua::{
    AnyUserData, Function, Lua, MetaMethod, MultiValue, Table, UserData, UserDataMethods, Value,
};
use runvil_engine_types::error::{ErrorCode, ErrorFact};
use runvil_types::{ModelBinding, Role, make_completion_error, make_empty_reply_error};

use crate::compactors::{
    CompactionBudget, CompactionPlan, OverflowReason, SummaryPlan, estimate_tokens,
    plan_compaction_with_budget,
};
use crate::error::{
    self, Error, Result, authored, make_context_exhausted_error, make_lua_runtime_error,
    make_tool_loop_exhausted_error,
};
use crate::error_value::{error_table, lua_error_table};
use crate::hardening::CancelHook;
use crate::messages::{MessageList, Snapshot};
use crate::models::{LuaModelHandle, selection_poisoned};
use crate::protocol::{ChatOutcome, ChatResult, MessageContent, MessageRecord, ToolCallRecord};

/// The invariant an input the machine's phase does not await breaks.
const UNEXPECTED_INPUT: &str = "the models.loop step received an input its phase does not await";

/// The line a message appended on the main chain starts with.
const MAIN_ARRIVAL: &str = "This message arrived while you were working:";

/// The line a message appended on a task starts with: its owner sent it.
const TASK_ARRIVAL: &str = "The task that started you sent this message while you were working:";

/// Idle: no `models.loop` call is running on this section VM.
const LOOP_IDLE: u8 = 0;

/// Active: a `models.loop` call is running with no stop requested.
const LOOP_ACTIVE: u8 = 1;

/// Stop requested: `models.stop()` was called during the active `models.loop`.
const LOOP_STOP_REQUESTED: u8 = 2;

/// Shared per-VM control state for the active `models.loop` call.
///
/// Separate from `loop_running` (which is also set during `models.compact`),
/// so `models.stop()` is refused outside `models.loop`, including during
/// `models.compact`. Tracks the active loop's monotonic generation, stop
/// requests from Lua (`models.stop()`), and per-turn invalid-argument notices
/// from the scheduler so the retry-wins safeguard suppresses a stop when a
/// sibling tool call in the same model turn failed argument validation.
#[derive(Debug, Default)]
pub(crate) struct LoopControl {
    state: AtomicU8,
    generation: AtomicU64,
    turn_invalid_args: AtomicBool,
}

impl LoopControl {
    /// Marks a new `models.loop` call as running with a fresh generation and
    /// clean per-turn flags.
    pub(crate) fn enter(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.turn_invalid_args.store(false, Ordering::Relaxed);
        self.state.store(LOOP_ACTIVE, Ordering::Relaxed);
    }

    /// Resets control state when `models.loop` ends, normally or via error.
    pub(crate) fn leave(&self) {
        self.state.store(LOOP_IDLE, Ordering::Relaxed);
        self.turn_invalid_args.store(false, Ordering::Relaxed);
    }

    /// Whether a `models.loop` call (not `models.compact`) is currently
    /// running on this section VM.
    pub(crate) fn is_active(&self) -> bool {
        self.state.load(Ordering::Relaxed) != LOOP_IDLE
    }

    /// Returns the active `models.loop` call's generation while a loop is
    /// running, or `None` outside `models.loop` (including during
    /// `models.compact`).
    pub(crate) fn active_generation(&self) -> Option<u64> {
        self.is_active()
            .then(|| self.generation.load(Ordering::Relaxed))
    }

    /// Clears per-turn state at the start of a tool-call turn inside
    /// `models.loop`.
    pub(crate) fn begin_turn(&self) {
        self.turn_invalid_args.store(false, Ordering::Relaxed);
        if self.state.load(Ordering::Relaxed) == LOOP_STOP_REQUESTED {
            self.state.store(LOOP_ACTIVE, Ordering::Relaxed);
        }
    }

    /// Records a `models.stop()` call from Lua.
    ///
    /// Returns `true` when `models.loop` is running (idempotent across
    /// repeated calls in the same turn) and `false` outside `models.loop`.
    pub(crate) fn request_stop(&self) -> bool {
        match self.state.load(Ordering::Relaxed) {
            LOOP_ACTIVE | LOOP_STOP_REQUESTED => {
                self.state.store(LOOP_STOP_REQUESTED, Ordering::Relaxed);
                true
            }
            _ => false,
        }
    }

    /// Marks the current `models.loop` turn as having an invalid-argument
    /// tool failure, suppressing any `models.stop()` in this turn so the
    /// model can retry the broken sibling call.
    pub(crate) fn note_invalid_args(&self) {
        if self.is_active() {
            self.turn_invalid_args.store(true, Ordering::Relaxed);
        }
    }

    /// Consumes the current turn's stop and invalid-argument flags once the
    /// turn's tool batch has finished and committed.
    ///
    /// Returns `true` when `models.stop()` was called and no sibling call in
    /// the same turn failed argument validation. Always clears both per-turn
    /// flags so a suppressed stop never leaks into the next turn.
    pub(crate) fn take_turn_stop(&self) -> bool {
        let had_invalid = self.turn_invalid_args.swap(false, Ordering::Relaxed);
        let stopped = self.state.load(Ordering::Relaxed) == LOOP_STOP_REQUESTED;
        if stopped {
            self.state.store(LOOP_ACTIVE, Ordering::Relaxed);
        }
        stopped && !had_invalid
    }
}

/// To-be-closed guard returned by `loop_begin` and `compact_begin` ahead of
/// the step closure. Clears `loop_running` (and `control` for `models.loop`)
/// when `drive` exits via return, Lua error, or C-boundary yield error (such
/// as inside `string.gsub`), and also on Rust `Drop`.
struct LoopGuard {
    running: Arc<AtomicBool>,
    control: Option<Arc<LoopControl>>,
    active: AtomicBool,
}

impl LoopGuard {
    fn clear(&self) {
        if self.active.swap(false, Ordering::Relaxed) {
            if let Some(control) = &self.control {
                control.leave();
            }
            self.running.store(false, Ordering::Relaxed);
        }
    }
}

impl Drop for LoopGuard {
    fn drop(&mut self) {
        self.clear();
    }
}

impl UserData for LoopGuard {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Close, |_, this, _: MultiValue| {
            this.clear();
            Ok(())
        });
    }
}

/// `models.loop`'s refusal past one argument.
const LOOP_ARITY: &str = "models.loop takes () or (model)";

/// `models.loop` called while a loop or a compaction runs in the same
/// section.
const LOOP_RUNNING: &str = "a loop or a compaction is already running in this section; \
                            ask a side question with models.infer(prompt)";

/// `models.compact`'s refusal past one argument.
const COMPACT_ARITY: &str = "models.compact takes () or (model)";

/// `models.compact` called while a loop or a compaction runs in the same
/// section.
const COMPACT_RUNNING: &str =
    "models.compact cannot start while a loop or a compaction is already running in this section";

/// `models.stop` called outside an active `models.loop` call.
pub(crate) const STOP_OUTSIDE_LOOP: &str =
    "models.stop is only available while models.loop is running";

/// Builds the synchronous `models.stop()` Lua function bound to `control`.
pub(crate) fn stop_function(lua: &Lua, control: &Arc<LoopControl>) -> Result<Function> {
    let control = Arc::clone(control);
    lua.create_function(move |_, args: MultiValue| -> mlua::Result<Value> {
        if let Some(first) = args.front() {
            return Err(mlua::Error::external(format!(
                "models.stop takes no arguments, got {}",
                engine_type_name(first)
            )));
        }
        if !control.request_stop() {
            return Err(mlua::Error::external(STOP_OUTSIDE_LOOP));
        }
        Ok(Value::Nil)
    })
    .map_err(error::make_lua_error)
}

/// Builds `loop_begin`, the shim chunk's argument before `compact_begin`.
pub(crate) fn loop_begin(
    lua: &Lua,
    max_tool_iterations: usize,
    selection: &Arc<Mutex<Option<ModelBinding>>>,
    loop_running: &Arc<AtomicBool>,
    loop_control: &Arc<LoopControl>,
    hook: &CancelHook,
) -> Result<Function> {
    let selection = Arc::clone(selection);
    let running = Arc::clone(loop_running);
    let control = Arc::clone(loop_control);
    let hook = hook.clone();
    lua.create_function(move |lua, args: MultiValue| {
        begin(
            lua,
            args,
            max_tool_iterations,
            &selection,
            &running,
            &control,
            &hook,
        )
    })
    .map_err(error::make_lua_error)
}

/// Validates the optional leading `model` handle argument of `models.loop`
/// or `models.compact`.
fn parse_optional_handle(
    mut args: MultiValue,
    arity_error: &'static str,
) -> std::result::Result<Option<Value>, String> {
    if args.len() > 1 {
        return Err(arity_error.to_owned());
    }
    match args.pop_front() {
        None | Some(Value::Nil) => Ok(None),
        Some(value) if crate::models::is_handle(&value) => Ok(Some(value)),
        Some(other) => Err(format!(
            "model must be a model handle, got {}",
            engine_type_name(&other)
        )),
    }
}

/// Resolves the [`CompactionBudget`] for `handle` (when supplied) or the
/// section's active model `selection`.
fn resolve_budget(
    handle: Option<&Value>,
    selection: &Mutex<Option<ModelBinding>>,
) -> mlua::Result<CompactionBudget> {
    if let Some(Value::UserData(userdata)) = handle {
        let model = userdata.borrow::<LuaModelHandle>()?;
        return Ok(CompactionBudget::from_binding(Some(model.binding())));
    }
    let current = selection.lock().map_err(|_| selection_poisoned())?;
    Ok(CompactionBudget::from_binding(current.as_ref()))
}

/// `loop_begin`'s body.
fn begin(
    lua: &Lua,
    args: MultiValue,
    max_rounds: usize,
    selection: &Arc<Mutex<Option<ModelBinding>>>,
    running: &Arc<AtomicBool>,
    control: &Arc<LoopControl>,
    hook: &CancelHook,
) -> mlua::Result<MultiValue> {
    let handle = match parse_optional_handle(args, LOOP_ARITY) {
        Ok(handle) => handle,
        Err(message) => return refuse(lua, &message),
    };
    let budget = resolve_budget(handle.as_ref(), selection)?;
    let messages = crate::globals::messages(lua).map_err(mlua::Error::external)?;
    let list = MessageList::clone(&*messages.borrow::<MessageList>()?);
    if running.load(Ordering::Relaxed) {
        return refuse(lua, LOOP_RUNNING);
    }
    let on_task = lua
        .globals()
        .raw_get::<Table>("sys")
        .and_then(|sys| sys.get::<String>("taskid"))
        .is_ok_and(|task| task != "0");
    let messages = Value::UserData(messages);
    let (mut machine, first) = Machine::begin(
        max_rounds,
        list,
        messages,
        handle,
        on_task,
        hook.clone(),
        Arc::clone(control),
    );
    machine.budget = budget;
    let started = !matches!(machine.phase, Phase::Done);
    let guard = if started {
        let guard = lua.create_userdata(LoopGuard {
            running: Arc::clone(running),
            control: Some(Arc::clone(&machine.control)),
            active: AtomicBool::new(true),
        })?;
        Value::UserData(guard)
    } else {
        Value::Nil
    };
    let step_running = Arc::clone(running);
    let step = lua.create_function_mut(move |lua, values: MultiValue| {
        let then = machine.step_values(lua, values);
        if matches!(machine.phase, Phase::Done) {
            machine.control.leave();
            step_running.store(false, Ordering::Relaxed);
        }
        let action = then.and_then(|then| act(lua, then));
        if action.is_err() {
            machine.control.leave();
            step_running.store(false, Ordering::Relaxed);
        }
        action
    })?;
    let mut action = act(lua, first)?;
    action.push_front(Value::Function(step));
    action.push_front(guard);
    if started {
        running.store(true, Ordering::Relaxed);
        control.enter();
    }
    Ok(action)
}

/// Builds `compact_begin`, the shim chunk's argument after `loop_begin`.
pub(crate) fn compact_begin(
    lua: &Lua,
    selection: &Arc<Mutex<Option<ModelBinding>>>,
    loop_running: &Arc<AtomicBool>,
) -> Result<Function> {
    let selection = Arc::clone(selection);
    let running = Arc::clone(loop_running);
    lua.create_function(move |lua, args: MultiValue| compact(lua, args, &selection, &running))
        .map_err(error::make_lua_error)
}

/// `compact_begin`'s body.
fn compact(
    lua: &Lua,
    args: MultiValue,
    selection: &Arc<Mutex<Option<ModelBinding>>>,
    running: &Arc<AtomicBool>,
) -> mlua::Result<MultiValue> {
    let handle = match parse_optional_handle(args, COMPACT_ARITY) {
        Ok(handle) => handle,
        Err(message) => return refuse(lua, &message),
    };
    let budget = resolve_budget(handle.as_ref(), selection)?;
    let messages = crate::globals::messages(lua).map_err(mlua::Error::external)?;
    let list = MessageList::clone(&*messages.borrow::<MessageList>()?);
    if running.load(Ordering::Relaxed) {
        return refuse(lua, COMPACT_RUNNING);
    }
    let snapshot = list.snapshot();
    match plan_compaction_with_budget(&list.records_shared(), budget) {
        CompactionPlan::Unchanged => {
            let mut action = act(lua, Then::Return)?;
            action.push_front(Value::Nil);
            action.push_front(Value::Nil);
            Ok(action)
        }
        CompactionPlan::Rewrite(records) => {
            list.set_records(records);
            let mut action = act(lua, Then::Return)?;
            action.push_front(Value::Nil);
            action.push_front(Value::Nil);
            Ok(action)
        }
        CompactionPlan::Summarize(plan) => {
            let prompt = plan.prompt.clone();
            let mut pending = Some((snapshot, plan));
            let cleared = Arc::clone(running);
            let step = lua.create_function_mut(move |lua, (ok, value): (Value, Value)| {
                cleared.store(false, Ordering::Relaxed);
                let Some((snapshot, plan)) = pending.take() else {
                    return Err(malformed(
                        "the models.compact step ran after its compaction ended",
                    ));
                };
                let then = match answer(lua, truthy(&ok), value, text)? {
                    Ok(summary) => {
                        if let Some(compacted) = plan.try_into_records(&summary) {
                            list.set_records(compacted);
                            match check(&list, &snapshot, None) {
                                Ok(()) => Then::Return,
                                Err(refused) => {
                                    list.restore(snapshot);
                                    Then::RaiseNew(refused)
                                }
                            }
                        } else {
                            list.restore(snapshot);
                            Then::RaiseNew(make_empty_reply_error(true))
                        }
                    }
                    Err(failure) => {
                        list.restore(snapshot);
                        Then::Raise(failure)
                    }
                };
                act(lua, then)
            })?;
            let guard = lua.create_userdata(LoopGuard {
                running: Arc::clone(running),
                control: None,
                active: AtomicBool::new(true),
            })?;
            let mut action = act(lua, Then::Infer { prompt, handle })?;
            action.push_front(Value::Function(step));
            action.push_front(Value::UserData(guard));
            running.store(true, Ordering::Relaxed);
            Ok(action)
        }
    }
}

/// The answer of `loop_begin` or `compact_begin` to a refused call.
fn refuse(lua: &Lua, message: &str) -> mlua::Result<MultiValue> {
    let mut action = act(lua, Then::RaiseNew(make_lua_runtime_error(message)))?;
    action.push_front(Value::Nil);
    action.push_front(Value::Nil);
    Ok(action)
}

/// One `(ok, value)` envelope as the machine reads it.
fn answer<T>(
    lua: &Lua,
    ok: bool,
    value: Value,
    read: impl FnOnce(Value) -> mlua::Result<T>,
) -> mlua::Result<std::result::Result<T, Value>> {
    if ok {
        read(value).map(Ok)
    } else {
        envelope_failure(lua, value).map(Err)
    }
}

/// Turns the machine's next step into the trampoline's tag and values:
/// each request table in the shape its [`Then`] variant documents, a
/// call's arguments converted with `to_value`, and a new failure as its
/// error table, with author prose when the prompt's Lua caused it.
fn act(lua: &Lua, then: Then<Value>) -> mlua::Result<MultiValue> {
    let (tag, values) = match then {
        Then::Chat { messages, handle } => {
            let handle = handle.unwrap_or(Value::Nil);
            let fields = [("messages", messages), ("handle", handle)];
            ("yield", vec![request(lua, "chat", fields)?])
        }
        Then::Infer { prompt, handle } => {
            let prompt = Value::String(lua.create_string(&prompt)?);
            let handle = handle.unwrap_or(Value::Nil);
            let fields = [("prompt", prompt), ("handle", handle)];
            ("yield", vec![request(lua, "infer", fields)?])
        }
        Then::ToolCalls { calls, turn } => {
            let entries = lua.create_table_with_capacity(calls.len(), 0)?;
            for (position, call) in calls.into_iter().enumerate() {
                let entry = lua.create_table()?;
                for (name, value) in call_fields(lua, call)? {
                    entry.raw_set(name, value)?;
                }
                entries.raw_set(position + 1, entry)?;
            }
            let fields = [
                ("calls", Value::Table(entries)),
                ("turn", Value::Integer(i64::from(turn))),
            ];
            ("yield", vec![request(lua, "tool_calls", fields)?])
        }
        Then::ToolCall { call, turn } => {
            let [alias, args, call_id] = call_fields(lua, *call)?;
            let fields = [
                alias,
                args,
                call_id,
                ("turn", Value::Integer(i64::from(turn))),
            ];
            ("yield", vec![request(lua, "tool_call", fields)?])
        }
        Then::Handle { handler, args } => ("handler", vec![handler, args]),
        Then::Report(returned) => {
            let ok = Value::Boolean(returned.is_some());
            let fields = [("ok", ok), ("value", returned.unwrap_or(Value::Nil))];
            ("yield", vec![request(lua, "adhoc_tool_done", fields)?])
        }
        Then::Arrivals => ("yield", vec![request(lua, "arrivals", [])?]),
        Then::Return => ("return", Vec::new()),
        Then::Raise(value) => ("raise", vec![value]),
        Then::RaiseNew(failure) => {
            let table = error_table(lua, &authored(lua, failure))?;
            ("raise", vec![Value::Table(table)])
        }
    };
    let mut action = MultiValue::from_vec(values);
    action.push_front(Value::String(lua.create_string(tag)?));
    Ok(action)
}

/// Opaque wrapper carrying a model tool call's raw JSON arguments across the
/// Lua trampoline without round-tripping through Lua values (preserving `u64`
/// values above `i64::MAX` and non-object JSON arguments for Rust tool
/// validation).
pub(crate) struct ModelToolArgs(pub(crate) serde_json::Value);

impl UserData for ModelToolArgs {}

/// A requested call's `alias`, `args`, and `call_id` fields, as both the
/// `tool_calls` entries and the `tool_call` request carry them. Takes `call`
/// by value so `call.arguments` moves into [`ModelToolArgs`] without cloning.
fn call_fields(lua: &Lua, call: ToolCallRecord) -> mlua::Result<[(&'static str, Value); 3]> {
    Ok([
        ("alias", Value::String(lua.create_string(&call.name)?)),
        (
            "args",
            Value::UserData(lua.create_userdata(ModelToolArgs(call.arguments))?),
        ),
        ("call_id", Value::String(lua.create_string(&call.id)?)),
    ])
}

/// A request table: `op` and the given fields, each nil field left unset.
fn request<const N: usize>(lua: &Lua, op: &str, fields: [(&str, Value); N]) -> mlua::Result<Value> {
    let table = lua.create_table()?;
    table.raw_set("op", op)?;
    for (name, value) in fields {
        table.raw_set(name, value)?;
    }
    Ok(Value::Table(table))
}

/// The value the loop raises for an envelope's failure: an error table
/// unchanged; anything else a new `lua`-kind table whose message is what
/// the `tostring` global returns for it. The Engine renders every failure
/// as an error table, so only a hand-built envelope reaches the second
/// branch.
fn envelope_failure(lua: &Lua, value: Value) -> mlua::Result<Value> {
    if let Value::Table(_) = value {
        return Ok(value);
    }
    let tostring: Function = lua.globals().get("tostring")?;
    let message: mlua::LuaString = tostring.call(value)?;
    let table = lua_error_table(lua, &message.to_string_lossy())?;
    Ok(Value::Table(table))
}

/// A Lua string's text; any other value is a malformed answer.
fn text(value: Value) -> mlua::Result<String> {
    match value {
        Value::String(text) => Ok(text.to_str()?.to_owned()),
        _ => Err(malformed("a loop answer's text is not a string")),
    }
}

/// A sequence of Lua strings' texts; any other value is a malformed
/// answer.
fn texts(value: Value) -> mlua::Result<Vec<String>> {
    let Value::Table(sequence) = value else {
        return Err(malformed("a batch answer is not a sequence"));
    };
    (1..=sequence.raw_len())
        .map(|index| text(sequence.raw_get(index)?))
        .collect()
}

/// Lua's truth test: everything but nil and false.
fn truthy(value: &Value) -> bool {
    !matches!(value, Value::Nil | Value::Boolean(false))
}

/// The adapter failure for a value the shim chunk or the renderer never
/// produces: a crate bug, raised as an mlua callback error.
#[track_caller]
fn malformed(what: &'static str) -> mlua::Error {
    mlua::Error::external(error::make_internal_error(what))
}

/// Lua's `type()` name for `value`, with an integer named `integer`.
fn engine_type_name(value: &Value) -> &'static str {
    match value {
        Value::LightUserData(_) | Value::Error(_) => "userdata",
        other => other.type_name(),
    }
}

/// One loop call: its rules' state and the values it passes along.
#[derive(Debug)]
pub(super) struct Machine<V> {
    max_rounds: usize,
    rounds: usize,
    answered: usize,
    list: MessageList,
    messages: V,
    handle: Option<V>,
    budget: CompactionBudget,
    turn: u32,
    calls: Vec<ToolCallRecord>,
    results: Vec<String>,
    arrival: &'static str,
    hook: CancelHook,
    control: Arc<LoopControl>,
    phase: Phase<V>,
}

/// What the machine waits on, which names the values the adapter reads
/// next.
#[derive(Debug)]
pub(super) enum Phase<V> {
    Chatting(Option<Snapshot>),
    Compacting {
        reason: OverflowReason,
        snapshot: Snapshot,
        plan: SummaryPlan,
    },
    Batching,
    Calling,
    Handling,
    Reporting(Option<V>),
    Checking,
    Done,
}

/// What runs next, after the records the step pushed.
#[derive(Debug)]
pub(super) enum Then<V> {
    Chat {
        messages: V,
        handle: Option<V>,
    },
    Infer {
        prompt: String,
        handle: Option<V>,
    },
    ToolCalls {
        calls: Vec<ToolCallRecord>,
        turn: u32,
    },
    ToolCall {
        call: Box<ToolCallRecord>,
        turn: u32,
    },
    Handle {
        handler: V,
        args: V,
    },
    Report(Option<V>),
    Arrivals,
    Return,
    Raise(V),
    RaiseNew(Error),
}

impl Machine<Value> {
    /// Reads the trampoline's resume values directly for the current phase
    /// and advances the machine.
    fn step_values(&mut self, lua: &Lua, values: MultiValue) -> mlua::Result<Then<Value>> {
        let mut values = values.into_iter();
        let mut next = || values.next().unwrap_or(Value::Nil);
        let ok = truthy(&next());
        let value = next();
        match std::mem::replace(&mut self.phase, Phase::Done) {
            Phase::Chatting(compacted) if ok && matches!(value, Value::Table(_)) => {
                Ok(self.on_chat_arrived(compacted, texts(value)?))
            }
            Phase::Chatting(compacted) => {
                let round = answer(lua, ok, value, |round| {
                    lua.unpack::<AnyUserData>(round)?
                        .take::<ChatResult>()
                        .map(Box::new)
                })?;
                Ok(match round {
                    Ok(round) => self.judge(*round, compacted),
                    Err(failure) => Then::Raise(failure),
                })
            }
            Phase::Checking if ok => Ok(self.on_checked(texts(value)?)),
            Phase::Checking => Err(malformed("the loop's inbox read failed")),
            Phase::Compacting {
                reason,
                snapshot,
                plan,
            } => {
                let summary = answer(lua, ok, value, text)?;
                Ok(self.on_compacted(reason, snapshot, plan, summary))
            }
            Phase::Batching => Ok(match answer(lua, ok, value, texts)? {
                Ok(texts) => self.take_batch(texts),
                Err(failure) => Then::Raise(failure),
            }),
            Phase::Calling => {
                let handler = next();
                if ok && !handler.is_nil() {
                    self.phase = Phase::Handling;
                    return Ok(Then::Handle {
                        handler,
                        args: next(),
                    });
                }
                Ok(match answer(lua, ok, value, text)? {
                    Ok(text) => {
                        self.results.push(text);
                        self.next_call()
                    }
                    Err(failure) => Then::Raise(failure),
                })
            }
            Phase::Handling => {
                let outcome = if ok { Ok(value) } else { Err(value) };
                Ok(self.on_handled(outcome, self.hook.is_canceled()))
            }
            Phase::Reporting(failed) => Ok(self.on_reported(failed, answer(lua, ok, value, text)?)),
            Phase::Done => Err(malformed("the models.loop step ran after its loop ended")),
        }
    }
}

impl<V: Clone> Machine<V> {
    /// A loop over `list`, capped at `max_rounds` rounds, and its first
    /// step.
    pub(super) fn begin(
        max_rounds: usize,
        list: MessageList,
        messages: V,
        handle: Option<V>,
        on_task: bool,
        hook: CancelHook,
        control: Arc<LoopControl>,
    ) -> (Self, Then<V>) {
        let mut machine = Machine {
            max_rounds,
            rounds: 0,
            answered: 0,
            list,
            messages,
            handle,
            budget: CompactionBudget::default(),
            turn: 0,
            calls: Vec::new(),
            results: Vec::new(),
            arrival: if on_task { TASK_ARRIVAL } else { MAIN_ARRIVAL },
            hook,
            control,
            phase: Phase::Done,
        };
        let first = machine.next_round();
        (machine, first)
    }

    fn on_chat_arrived(&mut self, mut compacted: Option<Snapshot>, texts: Vec<String>) -> Then<V> {
        let records: Vec<Arc<MessageRecord>> =
            self.arrivals(texts).into_iter().map(Arc::new).collect();
        if let Some(snapshot) = compacted.as_mut() {
            snapshot.extend_shared(records.iter().map(Arc::clone));
        }
        self.push_shared(records, |machine| machine.chat(compacted))
    }

    fn on_checked(&mut self, texts: Vec<String>) -> Then<V> {
        if texts.is_empty() {
            Then::Return
        } else {
            let records = self.arrivals(texts);
            self.push(records, Self::next_round)
        }
    }

    fn on_compacted(
        &mut self,
        reason: OverflowReason,
        snapshot: Snapshot,
        plan: SummaryPlan,
        outcome: std::result::Result<String, V>,
    ) -> Then<V> {
        let summary = match outcome {
            Ok(summary) => summary,
            Err(failure) => {
                self.list.restore(snapshot);
                return Then::Raise(failure);
            }
        };
        let Some(compacted) = plan.try_into_records(&summary) else {
            self.list.restore(snapshot);
            return Then::RaiseNew(make_context_exhausted_error(reason.tag()));
        };
        self.list.set_records(compacted);
        match check(&self.list, &snapshot, Some(reason)) {
            Ok(()) => self.chat(Some(snapshot)),
            Err(refused) => {
                self.list.restore(snapshot);
                Then::RaiseNew(refused)
            }
        }
    }

    fn on_handled(&mut self, outcome: std::result::Result<V, V>, canceled: bool) -> Then<V> {
        match outcome {
            Err(failure) if canceled => Then::Raise(failure),
            Ok(value) => {
                self.phase = Phase::Reporting(None);
                Then::Report(Some(value))
            }
            Err(failure) => {
                self.phase = Phase::Reporting(Some(failure));
                Then::Report(None)
            }
        }
    }

    fn on_reported(
        &mut self,
        failed: Option<V>,
        reported: std::result::Result<String, V>,
    ) -> Then<V> {
        match (failed, reported) {
            (Some(failure), _) | (None, Err(failure)) => Then::Raise(failure),
            (None, Ok(text)) => {
                self.results.push(text);
                self.next_call()
            }
        }
    }

    /// Starts the next round with its `chat`, or raises
    /// `make_tool_loop_exhausted_error` once the cap's rounds have all started.
    fn next_round(&mut self) -> Then<V> {
        if self.rounds >= self.max_rounds {
            return Then::RaiseNew(make_tool_loop_exhausted_error());
        }
        self.rounds += 1;
        self.chat(None)
    }

    /// Sends the list in a `chat` without counting a round.
    fn chat(&mut self, compacted: Option<Snapshot>) -> Then<V> {
        self.phase = Phase::Chatting(compacted);
        Then::Chat {
            messages: self.messages.clone(),
            handle: self.handle.clone(),
        }
    }

    /// Judges a round's answer.
    fn judge(&mut self, round: ChatResult, compacted: Option<Snapshot>) -> Then<V> {
        let detail = match round.outcome {
            ChatOutcome::Overflow(reason) => return self.overflow(reason, compacted),
            ChatOutcome::ToolCalls(calls) => {
                self.control.begin_turn();
                self.turn = round.turn;
                self.calls = calls;
                self.results.clear();
                return self.next_call();
            }
            ChatOutcome::Reply(reply) if !reply.trim().is_empty() => {
                let record = text_record(Role::Assistant, reply);
                return self.push(vec![record], Self::check);
            }
            ChatOutcome::Reply(_) => None,
            ChatOutcome::Empty(detail) => detail,
        };
        if round.finish_reason.as_deref() == Some("stop") && self.answered > 0 {
            let record = text_record(Role::Assistant, String::new());
            return self.push(vec![record], Self::check);
        }
        let mut empty = match detail {
            Some(detail) => make_completion_error(ErrorCode::EmptyReply, detail),
            None => make_empty_reply_error(false),
        };
        if let Some(reason) = round.finish_reason {
            empty.facts.insert(ErrorFact::FinishReason, reason.into());
        }
        Then::RaiseNew(empty)
    }

    /// Reads the chain's inbox once more after the final reply.
    fn check(&mut self) -> Then<V> {
        if self.rounds >= self.max_rounds {
            return Then::Return;
        }
        self.phase = Phase::Checking;
        Then::Arrivals
    }

    /// The user records for messages `texts` took from the chain's inbox.
    fn arrivals(&self, texts: Vec<String>) -> Vec<MessageRecord> {
        texts
            .into_iter()
            .map(|text| text_record(Role::User, format!("{}\n\n{text}", self.arrival)))
            .collect()
    }

    /// Starts the round's compaction.
    fn overflow(&mut self, reason: OverflowReason, compacted: Option<Snapshot>) -> Then<V> {
        if let Some(snapshot) = compacted {
            self.list.restore(snapshot);
            return Then::RaiseNew(make_context_exhausted_error(reason.tag()));
        }
        let snapshot = self.list.snapshot();
        match plan_compaction_with_budget(&self.list.records_shared(), self.budget) {
            CompactionPlan::Unchanged => {
                self.list.restore(snapshot);
                Then::RaiseNew(make_context_exhausted_error(reason.tag()))
            }
            CompactionPlan::Rewrite(records) => {
                self.list.set_records(records);
                match check(&self.list, &snapshot, Some(reason)) {
                    Ok(()) => self.chat(Some(snapshot)),
                    Err(refused) => {
                        self.list.restore(snapshot);
                        Then::RaiseNew(refused)
                    }
                }
            }
            CompactionPlan::Summarize(plan) => {
                let prompt = plan.prompt.clone();
                self.phase = Phase::Compacting {
                    reason,
                    snapshot,
                    plan,
                };
                Then::Infer {
                    prompt,
                    handle: self.handle.clone(),
                }
            }
        }
    }

    /// Takes a batch answer's texts, one per call the scheduler issued.
    fn take_batch(&mut self, texts: Vec<String>) -> Then<V> {
        let unanswered = self.calls.len() - self.results.len();
        if texts.len() > unanswered {
            return Then::RaiseNew(error::make_internal_error(UNEXPECTED_INPUT));
        }
        let short = texts.len() < unanswered;
        self.results.extend(texts);
        match self.calls.get(self.results.len()) {
            Some(call) if short => {
                self.phase = Phase::Calling;
                Then::ToolCall {
                    call: Box::new(call.clone()),
                    turn: self.turn,
                }
            }
            _ => self.next_call(),
        }
    }

    /// The batch's unanswered calls as one `tool_calls`, or the batch's
    /// records and the next round once every call has its result.
    fn next_call(&mut self) -> Then<V> {
        let unanswered = self.calls.get(self.results.len()..).unwrap_or_default();
        if !unanswered.is_empty() {
            self.phase = Phase::Batching;
            return Then::ToolCalls {
                calls: unanswered.to_vec(),
                turn: self.turn,
            };
        }
        let calls = std::mem::take(&mut self.calls);
        let results = std::mem::take(&mut self.results);
        self.answered += calls.len();
        let stored_ids = self
            .list
            .unique_tool_call_ids(calls.iter().map(|call| call.id.as_str()));
        let mut tool_calls = Vec::with_capacity(calls.len());
        let mut tool_records = Vec::with_capacity(calls.len());
        for ((call, tool_call_id), result) in calls.into_iter().zip(stored_ids).zip(results) {
            tool_calls.push(ToolCallRecord {
                id: tool_call_id.clone(),
                name: call.name,
                arguments: call.arguments,
                thought_signature: call.thought_signature,
            });
            tool_records.push(Arc::new(MessageRecord {
                role: Role::Tool,
                content: MessageContent::Text(result),
                tool_calls: Vec::new(),
                tool_call_id: Some(tool_call_id),
                meta: None,
            }));
        }
        let mut records = Vec::with_capacity(1 + tool_records.len());
        records.push(Arc::new(MessageRecord {
            role: Role::Assistant,
            content: MessageContent::Text(String::new()),
            tool_calls,
            tool_call_id: None,
            meta: None,
        }));
        records.extend(tool_records);
        self.push_shared(records, |machine| {
            if machine.control.take_turn_stop() {
                Then::Return
            } else {
                machine.next_round()
            }
        })
    }

    /// Pushes `records` onto the list in order, then runs `next`.
    fn push(
        &mut self,
        records: Vec<MessageRecord>,
        next: impl FnOnce(&mut Self) -> Then<V>,
    ) -> Then<V> {
        self.push_shared(records.into_iter().map(Arc::new).collect(), next)
    }

    /// Pushes already-shared `records` onto the list without cloning each
    /// [`MessageRecord`], then runs `next`.
    fn push_shared(
        &mut self,
        records: Vec<Arc<MessageRecord>>,
        next: impl FnOnce(&mut Self) -> Then<V>,
    ) -> Then<V> {
        for record in records {
            if let Err(refused) = self.list.push_shared(record) {
                self.phase = Phase::Done;
                return Then::RaiseNew(error::make_internal_error(refused.message));
            }
        }
        next(self)
    }
}

/// Checks a compacted `list` against the structural rules and, after an
/// `overflow`, the shrink rule.
fn check(
    list: &MessageList,
    snapshot: &Snapshot,
    overflow: Option<OverflowReason>,
) -> std::result::Result<(), Error> {
    let projected = list.project()?;
    let Some(reason) = overflow else {
        return Ok(());
    };
    let before = estimate_tokens(&snapshot.project()?);
    if estimate_tokens(&projected) < before {
        Ok(())
    } else {
        Err(make_context_exhausted_error(reason.tag()))
    }
}

/// A record of `role` holding the plain text `content` and no `meta`.
fn text_record(role: Role, content: String) -> MessageRecord {
    MessageRecord {
        role,
        content: MessageContent::Text(content),
        tool_calls: Vec::new(),
        tool_call_id: None,
        meta: None,
    }
}

#[cfg(test)]
#[path = "models_loop-tests.rs"]
mod tests;
