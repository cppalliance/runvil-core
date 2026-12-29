# plugin-std

Provides a Plugin supplying the standard file tools for a coding agent over the run's file contract. It refuses to touch the real disk, own an async runtime, include a shell, or keep global mutable state. Every tool call yields between file steps so cancellation can interrupt work. Model calls receive domain and argument failures as trusted text, while script calls receive structured errors.
