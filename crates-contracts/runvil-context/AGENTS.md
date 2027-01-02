# runvil-context

Build conversation records, frozen inference requests and token budgets from supplied turns. Leave inference and tool dispatch to the caller and persistence to the recorder. Freeze ordered items for one request. Append the complete tool exchange, including signed blocks and errors, before starting another round.
