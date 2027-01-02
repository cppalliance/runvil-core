# Runvil proofs

Keep proof inputs and their provenance here. Include every family that supplies extracted behavior in both synchronization and cache invalidation. Put executable regressions beside the Rust behavior they exercise.

- Derive the expected result from the caller's promise independently of the implementation. Exhibit a reachable violation, boundary or retry allowed by the premises. Prove what changes and what survives.
- Trace the claim to shipping Rust. Distinguish compiled extraction, reviewed projections, assumptions and tests. For a plausible defect, show which check would fail.
- When a proof relies on a helper's result, check its body or name the assumption. Mutate the helper while leaving the caller unchanged.
- For owned data, bound copies, cloned bytes and retention where relevant. Justify each duplicate's owner and lifetime. Prove new input never recopies the backlog. Expose costs in extraction and show an extra copy breaks the proof. Measure allocations and peak memory in Rust when the model cannot.
- Record assumptions and gaps in [Synopsis.md](Synopsis.md), defects and slow-to-verify Rust constructs in [Findings.md](Findings.md). Compare simplifications under the same guarantee, separating extraction time, proof checking and ownership costs.
- Commit each Lean-discovered bug separately with its Rust fix, regression test and Lean proof. Explain the failure and credit Lean in the commit message.
