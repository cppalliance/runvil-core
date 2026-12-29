# runvil-harness

Exposes the single public facade Hosts use to load Plugins, parse prompts, and run them through the Harness. It defines no runtime logic and exposes no async runtime types in its public surface. Raw prompt version errors propagate before history or recording starts. History can refuse startup before recording begins, whereas early cancellation and model lookup failures after opening count as run results.
