# build-xtask

Runs repository checks and verification. It refuses product dependencies and stays unpublished. Architecture tests and tidy share discovery but each check selects its own scope, including unread manifests for source checks. Public API checks read rustdoc JSON on a pinned nightly toolchain; those fixtures stay ignored on stable.
