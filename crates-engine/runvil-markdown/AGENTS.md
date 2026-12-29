# runvil-markdown

Parses Markdown into source-preserving blocks, renders blocks back to text, and provides section path and selector grammars. It refuses to hold Lua state or depend on any other workspace crate. Parsing never fails because any text is accepted as a document. Rendering reproduces the input without its byte order mark and with normalized newlines, except blank-only text produces no blocks.
