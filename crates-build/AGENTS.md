# Build Tooling

Repository automation, structural checks, and API surface guards live here in an isolated workspace. Keeping build tooling separate prevents check-only dependencies from leaking into product lockfiles or runtime builds. Product code, runtime helpers, and Plugin logic stay out.
