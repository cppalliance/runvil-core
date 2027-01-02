# Prompt signatures

Describe the merged requirements of every reachable prompt, including untaken branches. Read bounds from the merged declaration. Current assignments describe one run and cannot establish what a prompt accepts. Keep singleton lists distinct from scalars when translating daemon defaults.

# Journal fields

Before adding a field to `snapshot()` in `metadata.rs`, ask:

> If I resume this run tomorrow on another computer, with different credentials, faster hardware, a different service subscription and different debugging preferences, why would I need this value?

Name what would break without the field and test that case. Keep permissions and Plugin discovery restrictions with the run. Record facts that explain an answer with that answer. Get runtime settings such as search throttling from the current invocation or running server.
