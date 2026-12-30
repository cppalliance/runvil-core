# Engine

Deterministic prompt parsing, Lua execution, and run state-machine crates live here. Every crate avoids I/O, async runtimes, and non-determinism so runs replay identically across processes. Host services, transport clients, credentials, and Plugin loading stay out.

- In Engine crates, say "the caller", never Host; mention Harness only to assign responsibility.
- Report every failure through the universal error type, with each new error code in its own hundreds family.
- JSON that reaches a recorder or replay comparison round-trips exactly with sorted keys and finite numbers.
- The Engine is deterministic. Every observation of external state enters the Engine through an archived startup input, a recorded effect and answer, or a recorded control input at its original checkpoint. Never add side-channel recording callbacks or fall back to live state during replay. Pack preludes must stay pure over startup state.
- Lua top-level table inventory by effect need:
  - Uses effects: the `models` userdata/module table, `tools`, `store`, `tasks` (timers and external inbox), and `sys` (`sys.model`; `sys.when` is startup-fixed).
  - Startup-fixed inputs (no effect): `args`, `prompt`, `prose` templates, `require` sources, and Pack preludes (`uses:`).
  - Pure VM and scheduler state (no effect): `var`, `item`, `context`, `json`, `markdown`, `jump`, `call`, `execute`, `untrusted`, and `log`.
