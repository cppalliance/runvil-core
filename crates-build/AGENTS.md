# Build Tooling

Repository automation, structural checks, and API surface guards live here in an isolated workspace. Keeping build tooling separate prevents check-only dependencies from leaking into product lockfiles or runtime builds. Product code, runtime helpers, and Plugin logic stay out.

Keep root workspace checks separate from independent workspaces. Discover members by directory so new packages receive the same checks as their neighbors.

Check direct import permissions, resolved dependencies and public signature exposure separately. Keep fixtures local so a new family rule can be tested without building a product.
