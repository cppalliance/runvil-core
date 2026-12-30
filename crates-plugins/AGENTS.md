# Plugins

Self-contained Runvil Plugins live here, each isolated in its own Cargo workspace. Every Plugin builds against the Plugin API so it can load dynamically or link into a Host without special-casing. Core Engine code, Harness internals, and Host credential stores stay out.

At runtime, Plugins depend only on the Plugin API and crates inside their own directory. Build scripts may share the help metadata parser to embed each Pack's overview and tool notes.

Trust in a Plugin never extends to remote servers or their output.

Each Plugin has an `AGENTS.md` with one short paragraph describing what the Plugin provides in general terms, plus up to two sentences on its most surprising constraint or requirement. Omit lists of tools, Packs, and dependencies.