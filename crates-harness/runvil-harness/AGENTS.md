# runvil-harness

Expose the Engine's prompt inspection types and the operations Hosts need to run prompts. Keep declaration construction, execution logic and concrete runtime, storage and scheduling types behind this interface. Expose setup and dispatch facts without repeating selection policy. Check prompt versions before history or recording starts. Distinguish recorder refusals from recorded run outcomes such as cancellation or model setup failure.
