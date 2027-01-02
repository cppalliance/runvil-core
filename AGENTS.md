# Runvil Core

- Keep all code inside top-level directories named `crates/` or `crates-<family>/`.
- Record architectural choices and their rationale in `decisions/`. Write user tasks in `help/`. Keep fixtures beside the tests that consume them and proof inputs with their provenance in `lean/`.
- Choose a family by what callers can leave out. A shared decision that works without prompt execution or services belongs in Contracts. A standalone facility belongs in Shared. Keep execution and service policy with their respective products.
- Adding an internal family member does not make it a public entry point. Expose only what outside callers need through the family facade.
- Create an independent Cargo workspace when a component needs isolated dependency resolution, features, lockfile and builds.
- When a shared dependency graph changes, refresh and verify each consuming workspace through its own manifest and lockfile.
- All workspaces share the root `target/` directory; rename binary and library targets so no two workspaces overwrite each other's top-level artifacts.
- Keep local checks aligned with CI: if it passes locally, it should pass remotely.
- Fix warnings and surplus output at the source so tool output stays quiet and cheap.
- While major version is 0, there are no users: never add backward-compatibility features or legacy code, and never describe how it used to work.
- Never commit plan files or scratch logs to the repository.
- Every crate has an `AGENTS.md` starting with `# <crate-name>` and one short paragraph (under 80 words) in plain, short sentences without chained clauses: one sentence stating its single responsibility, one stating what it refuses to own or depend on, and up to two on its most surprising constraints. Omit lists of files, types, tools, Packs, and dependencies, and do not repeat root rules. If a crate's responsibility does not fit in one sentence, split the crate.
- Every top-level aggregate directory (`crates/` and `crates-<family>/`) has an `AGENTS.md` starting with `# <Family>` and one short paragraph (under 80 words): what its crates have in common, what belongs there, what stays out, and why. Follow with family-wide rules that apply to every crate below it. Skip nested `crates/` grouping folders whose parent already covers them. Omit lists of crates, files, types, and dependencies, and do not repeat root rules.
- A line stays in any `AGENTS.md` only if it is non-obvious (not clear from code, types, or manifests), stale-proof (names no files, symbols, counts, or dependency lists), at the right level (applies to everything below it without repeating an ancestor), and actionable (prevents a real mistake or changes an edit decision). Rewrite a critical rule without the names if it fails only stale-proof; otherwise move detailed behavior to code comments or docs.

## Definitions

Capitalize these terms in comments, docs, and rules: **Engine** (parses prompts and steps deterministic runs, yielding outside work as effects), **Harness** (sole production prompt runner), **Host** (application choosing Plugins and review policy), **Pack** (installs optional preludes and tools), and **Plugin** (entry point installing Packs). Say Packs are installed and instantiated per run.

## Principles

- Keep one owner for shared rules. Preserve caller input shape until the owner can check it against the declaration. Adapt wire formats at their boundaries instead of splitting the domain value to match them. Generalize from demonstrated needs.
- Use established industry standards for wire protocols, routes, schemas, and formats whenever they fit without losing required semantics; namespace any Runvil-specific route, protocol, or extension under `runvil` (for example `/runvil/v1/...`).
- Use the journal API. Its schema is private. Report corruption encountered in normal work. Never add storage or extra passes solely to find it.
- Plugins are trusted, decentralized, and self-contained; keep them additive so neither the Host nor Harness special-cases any Plugin by name or settings.
- Error and status messages assume a model reads them: concise, factual, self-contained, naming required versus actual.
- Prefer smaller crates, types, and compiler checks over runtime checks, and ship behavior changes with tests.
- Whenever user-facing behavior changes, update the affected topics in `help/` in the same change. Follow the editorial rules there and verify the rendered help matches the new behavior.
- Unsafe code stays inside its explicitly owned boundary.
- Comments explain non-obvious constraints, ordering requirements, or workarounds (citing upstream issue URLs for external bugs).
- If a compiler rejects a dependency cycle, the design is wrong, not the graph.
