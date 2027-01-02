# runvil-agent

Provides the standalone CLI Host binary entry point. It refuses to expose a library surface or own execution, credential, daemon, or MCP logic. Render terminal summaries from the headless Host's inspection views. Results and JSON-RPC frames write to stdout, while redacted diagnostics and summaries write to stderr. Only server mode builds a multi-thread runtime so long jobs never block control requests.
