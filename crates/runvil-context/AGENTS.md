# runvil-context

This crate manages conversation records, frozen request projections, inference requests, and context accounting. It refuses to own inference execution, tool dispatch, or persistence. Each projection freezes ordered items for one request. Callers must append the entire tool exchange, including signed blocks and errors, before the next round.
