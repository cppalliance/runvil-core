# runvil-plugin-sdk

Lets authors write Plugins and Packs in safe Rust over the C contract. It refuses to depend on Engine or Harness internals or require unsafe code from Plugin authors. All unsafe code stays inside the entry point and test support boundaries, and panics never unwind across C. Borrowed Host values are copied before polling, and resource debug formatting suppresses secrets.
