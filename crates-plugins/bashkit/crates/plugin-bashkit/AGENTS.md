# plugin-bashkit

Provides an in-process shell Plugin backed by a built-in bash interpreter routed through the run's file contract. It refuses to spawn OS processes, open network sockets, touch the real filesystem, or keep shell state across calls. Each Plugin instance owns one background timer runtime that must shut down cleanly on unload. Writes under `/dev/` are refused locally so redirects never create files in the run.
