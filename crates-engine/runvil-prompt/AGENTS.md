# runvil-prompt

Parse linked prompts and report conflicts at both declaration sites. Pass raw role fields and coordinates to Models for validation and merging. Compile every Lua fence and reachable prompt before returning so execution never queries the finder. Thematic breaks reset the pending prose buffer without affecting control flow, and text after the final Lua fence is ignored.
