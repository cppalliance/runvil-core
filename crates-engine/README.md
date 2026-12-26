# Engine internals

The Engine parses a prompt program and steps its run. Code outside this directory uses `runvil-engine` to run prompts and `runvil-plugin` to implement Rust Plugins. Both public crates define their contracts in terms of shared values such as `ToolDescriptor` and `Error`. Import those values directly from `runvil_types`.
