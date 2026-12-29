# bashkit

Provides an in-process virtual Bash shell for running shell commands and pipelines against the run's virtual file system without touching the Host OS. All network and real file system access stay disabled, and the Plugin owns a Tokio runtime solely for shell timers and channels.
