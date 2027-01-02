# runvil-engine

Expose prompt inspection and run stepping to the caller. Use the same startup inputs in examples and tests as in production. Keep parser construction helpers, execution logic, outside work and shared vocabulary exports out of the facade. The caller tracks every outstanding effect by id and answers each exactly once, including withdrawn ones. Mismatched answer variants, unknown ids, duplicate answers, or stepping after completion end the run with an internal error.
