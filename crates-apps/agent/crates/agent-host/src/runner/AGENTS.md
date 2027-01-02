# Prompt signatures

Describe the merged requirements of every reachable prompt, including untaken branches. Read bounds from the merged declaration. Current assignments describe one run and cannot establish what a prompt accepts.

# Model routing

Choose each role's model once, before looking up models in the catalog. Look up the chosen models and any models the caller separately asked to list. Skip assignments that an override replaced. Remember where each choice came from, including an explicit empty list. If the catalog grows, retry the lookup with the same choices and list positions. Keep machine defaults scalar.

Use the same complete deployment identity for direct runs, gateway requests and saved choices. Match pins exactly. Translate to an upstream name only at dispatch, after checking the selected profile.

Test ordered assignments independently from catalog enumeration. Use distinct mock deployments in reverse order to catch accidental sorting, and repeated deployments with different options to catch deduplication.

Only an explicit operator request may start a potentially billable tool check. Share that attempt across matching callers even if the first caller disconnects. Apply saved rejections to matching live tool requests only. Keep these results out of the catalog and journal.

# Journal fields

Display archived request metadata only when it identifies the dispatched deployment. Before adding a field to the startup snapshot, ask:

> If I resume this run tomorrow on another computer, with different credentials, faster hardware, a different service subscription and different debugging preferences, why would I need this value?

Name what would break without the field and test that case. Keep permissions and Plugin discovery restrictions with the run. Record facts that explain an answer with that answer. Get runtime settings such as search throttling from the current invocation or running server.
