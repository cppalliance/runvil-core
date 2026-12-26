# Engine proofs

- Start with a caller-visible guarantee. Prove the result and what changes on failure.
- For owned data, also prove a bound on copies, bytes cloned and retained data where relevant. Justify each duplicate by who needs it and for how long. Check that processing new input does not recopy the backlog.
- Keep costly operations visible in extraction. Test that an extra copy breaks the proof. Use Rust measurements for allocation or peak-memory claims the model cannot see.
- Record assumptions and gaps in [Synopsis.md](Synopsis.md) and defects in [Findings.md](Findings.md).
