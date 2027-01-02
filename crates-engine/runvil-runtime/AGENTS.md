# runvil-runtime

Step parsed prompts and decide when model snapshots change. Report argument errors before selection errors and selection errors before requirement gaps. Stage every active selection before replacing a snapshot. Leave binding decisions to Models and outside work to the Harness. Only this executor creates run stores and derives filesystem views at dispatch; the caller must not widen or retain them. Tool-call file requests emit no event, so their effect and answer are their whole report.
