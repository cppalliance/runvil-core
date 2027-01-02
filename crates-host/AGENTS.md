# Host

Place reusable services here when applications can use them without prompt execution. Keep Plugin lifecycle and resource delivery in Plugin Runtime. Keep endpoint choices independent of prompt declarations. Applications choose startup policy and whether to discover or start a shared daemon. Leave prompt semantics, UI code and application binaries with their owners.

- Keep runtime and serve paths independent of native compilation and build tools.
- Expose services through the facade. Keep standalone discovery and resource delivery independent of heavier client and loader code.
