# `runvil-host`

Serves as the public facade grouping Host building blocks for Plugins, virtual filesystems, model clients, credentials, and registry search. Refuses to implement behavior itself or re-export shared vocabulary owned elsewhere. Its public surface is checked against a locked listing, so any re-export change must stay intentional. Hosts can embed it standalone without the Engine or Harness.
