# build-checks

Checks structural source invariants for this workspace through test assertions rather than compiler lints. It refuses to build, execute, or depend on the crates it inspects. Every check parses source files directly and treats any unreadable or unparseable file as a violation.
