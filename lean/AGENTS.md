# Engine proofs

- Start from a caller, a promise and a concrete violation. Derive the expected result independently of the implementation.
- Exhibit a reachable case. Check that premises allow the failure, boundary or retry in question. Prove what changes and what survives.
- Trace the claim to shipping Rust. Distinguish compiled extraction, reviewed projections, assumptions and tests. For a plausible defect, show which check would fail.
- When a proof relies on a helper's result, check its body or name the assumption. Mutate the helper while leaving the caller unchanged.
- For owned data, also prove a bound on copies, bytes cloned and retained data where relevant. Justify each duplicate by who needs it and for how long. Check that processing new input does not recopy the backlog.
- Keep costly operations visible in extraction. Test that an extra copy breaks the proof. Use Rust measurements for allocation or peak-memory claims the model cannot see.
- Record assumptions and gaps in [Synopsis.md](Synopsis.md) and defects in [Findings.md](Findings.md).
- Record Rust constructs that slow verification in [Findings.md](Findings.md). Compare the same guarantee before and after a simplification. Separate extraction time from proof checking and check ownership costs.
- Give each bug fix its own commit, including the Rust fix, regression test and corresponding Lean proof. Keep unrelated work out. State in the commit message that the fix addresses an error discovered by Lean and explain the failure.
