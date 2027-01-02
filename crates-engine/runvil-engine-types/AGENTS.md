# runvil-engine-types

Define values that describe deterministic Engine runs and report outcomes. Leave transitions to the runtime, Lua requests to the VM, source interpretation to the parser and public exposure to the facade. Events only report outcomes, so Engine execution never branches on them. Guard wrapping for untrusted text is currently disabled and passes external text through unchanged.
