# runvil-context

Build conversation records, frozen inference requests and token budgets from supplied turns. Pass broker assignments through unchanged. Leave role resolution to Models, dispatch to the caller and persistence to the recorder. Freeze ordered items for one request. Append the complete tool exchange, including signed blocks and errors, before starting another round.
