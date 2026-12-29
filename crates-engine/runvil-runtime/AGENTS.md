# runvil-runtime

Runs the Engine's deterministic state machine over a parsed prompt. It refuses to perform model rounds, tool calls, file operations, or timers, yielding each as an effect for the Harness. Only this executor creates run stores and derives filesystem views at dispatch; the caller must not widen or retain them. Tool-call file requests emit no event, so their effect and answer are their whole report.
