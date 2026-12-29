# runvil-engine-types

Provides shared run-support primitives for deterministic Engine runs. It refuses to own execution, Lua state, prompt parsing, or outside work performed by the Harness. Events only report outcomes, so Engine execution never branches on them. Guard wrapping for untrusted text is currently disabled and passes external text through unchanged.
