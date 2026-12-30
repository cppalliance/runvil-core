# runvil-harness

Exposes the public interface Hosts use to run prompts through the Harness. Keep execution logic and concrete runtime, storage and scheduling types behind this interface. Check prompt versions before history or recording starts. Distinguish recorder refusals from recorded run outcomes such as cancellation or model setup failure.
