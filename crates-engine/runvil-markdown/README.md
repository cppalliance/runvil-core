# Markdown blocks

This crate reads Markdown text into a tree of plain blocks. Each block holds its source, the lines it was read from with the blank lines after them. Rendering a parsed document gives the original text with a leading byte order mark removed and line endings normalized to LF. Blank-only text produces an empty list and renders as an empty string.

The crate also holds the two grammars that name things in that tree: the section path and the block selector. `pulldown-cmark` reads the Markdown with the options the prompt loader uses, so a heading or a fence means the same thing in both.
