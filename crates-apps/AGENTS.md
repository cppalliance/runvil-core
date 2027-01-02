# Apps

End-user applications and standalone daemons live here, each isolated in its own Cargo workspace. They compose shared libraries, Host services, Plugins, and the Harness into runnable products. Reusable library logic, credential formats, and core contracts stay out so other Hosts can share them without pulling in an application binary.

- Runtime and serve paths never compile native dependencies or invoke build tools.
- Keep presentation choices in applications. Reuse shared formatters for deployment labels.

Choose configuration precedence and diagnostics at the application boundary. Pass each winning assignment intact to the shared resolver. When every caller must make the same decision from supplied data, put that rule in Contracts.
