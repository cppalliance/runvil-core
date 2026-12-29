# runvil-engine

Public Engine facade that exposes prompt parsing, run stepping, and related types to the caller. It refuses to own execution logic, perform outside work, or re-export shared vocabulary. The caller tracks every outstanding effect by id and answers each exactly once, including withdrawn ones. Mismatched answer variants, unknown ids, duplicate answers, or stepping after completion end the run with an internal error.
