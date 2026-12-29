# runvil-plugin-api

Defines the C contract and safe Rust SDK between a Host and its Plugins, independent of the Engine and Harness.

- The raw mirror crate is the single source of the contract; generate the C header from it and never edit the header by hand.
- Every status code, verb, result kind, file type, file error kind, and field keeps its number and position across versions; never reuse a reserved verb number.
- While major version is zero, each version is its own contract and accepts only an exact match; from major version one, minor versions only append fields or add new verbs.
- Keep the contract minimal: add a verb, field, or function only when an existing Plugin needs it, and document caller, thread, lifetime, and ownership.
- Never install process-global state or let a panic unwind across the C boundary.
- Never hold a lock across a call into a Plugin or into a Host's waker, because a Plugin may wake a call re-entrantly from a destructor on the same thread.
- Host resources may hold secrets: copy them into a redacted private type on a call's first step, and never quote them in errors or debug output.
- Every file operation is a request in one step and its answer in the next, so the Harness executes and records it as an effect; copy each step's answer before polling.
