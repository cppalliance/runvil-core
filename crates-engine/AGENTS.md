# Engine

Admit deterministic prompt work: parsing with source locations, translating Lua requests, stepping runs and reporting outcomes. Keep reusable decisions in Contracts and the timing of their failures in the Engine. The Harness performs outside work. Keep I/O, async runtimes, credentials and Plugin loading out so runs replay identically across processes.

- In Engine crates, say "the caller", never Host; mention Harness only to assign responsibility.
- Report every failure through the universal error type, with each new error code in its own hundreds family.
- JSON that reaches a recorder or replay comparison round-trips exactly with sorted keys and finite numbers.
- The Engine is deterministic. Every observation of external state enters the Engine through an archived startup input, a recorded effect and answer, or a recorded control input at its original checkpoint. Never add side-channel recording callbacks or fall back to live state during replay. Pack preludes must stay pure over startup state.
- Resolve role and catalog lookups against the active local snapshot. Preserve structured targets across requests; display labels never determine routing. Account for completed rounds using the descriptor returned with the answer. Yield an effect for inference or any other operation that needs an outside observation.
- Link the complete prompt graph eagerly. Preserve source locations through execution. A failed yield must leave state unchanged. Keep filesystem views valid for their declared scope and answer every issued effect exactly once.
- Never widen or retain dispatch views. Report tool-call file requests solely through the effect and answer.
