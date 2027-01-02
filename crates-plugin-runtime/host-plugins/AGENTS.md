# `host-plugins`

Install Plugins and manage their attachments and execution scopes. Leave ABI loading to the loader and selection policy to the caller. Ordinary attachment isolates individual refusals, while selected attachment succeeds or fails as a unit. Each Plugin supplies Packs and starts lazily when its first Pack opens in a run.
