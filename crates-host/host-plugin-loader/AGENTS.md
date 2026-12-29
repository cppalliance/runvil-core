# `host-plugin-loader`

Loads linked and dynamic-library Plugins over the C ABI and bridges Pack lifecycle, rendering, and tool calls. Refuses to own installation policy, Plugin selection, Engine crates, or Harness crates. It holds no lock across Plugin calls because a Plugin may wake synchronously during a step or cancel. File and permission requests pass through the call context, and each call keeps its initial resource snapshot.
