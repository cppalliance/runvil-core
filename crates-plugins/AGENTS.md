# Plugins

At runtime, Plugins depend only on the Plugin API and crates inside their own directory. Build scripts may share the help metadata parser to embed each Pack's overview and tool notes.

Trust in a Plugin never extends to remote servers or their output.

Each Plugin has an `AGENTS.md` with one short paragraph describing what the Plugin provides in general terms, plus up to two sentences on its most surprising constraint or requirement. Omit lists of tools, Packs, and dependencies.