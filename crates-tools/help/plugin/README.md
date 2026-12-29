# Helpbench

Stage only the built `plugin_helpbench` library in the optimizer's private Plugin directory. Keep user and system Plugin discovery disabled. Install `runvil/helpbench` for the coordinator. The renderer uses the exerciser's linked Packs independently of the optimizer's tools.

1. Call `helpbench/prepare` with `{"generation":"baseline"}` to freeze `/help`. Other generations, such as `round-1`, read `/help-work/round-1`. Use ASCII letters, digits, underscores and hyphens. Finish writing the tree before preparing it. Wait for `ok` before starting trials.
2. Bind the generation inside the coordinator's Lua handler. Expose only `help` with a string array of topics to the trial model. Forward `{"generation":"baseline","topics":[]}` to `helpbench/lookup` for the index, or supply topic IDs in order. Return the exact Markdown or the renderer's correction text.
3. After joining the batch, call `helpbench/release` with `{"generation":"baseline"}` to discard that snapshot. Release returns `ok` even on retry. Use a fresh generation for each edit.

Invalid arguments, unreadable or invalid trees, duplicate preparation and lookup before preparation or after release fail the tool call. Abort the comparison on these errors. Failed preparation publishes nothing and leaves existing generations intact. Snapshots expire when the run ends.
