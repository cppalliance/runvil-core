# Writing Runvil help

Give each page one reader question. Put execution rules in the manual, literal Lua lookups in the reference, technique in the guide, application workflows in Agent help and Plugin specifics with that Plugin. Link by topic ID. State each fact once. Generate live facts such as installed Packs, schemas and options from code.

Explain what a prompt declares and how linked declarations combine in the manual. Keep the caller's assignment syntax and precedence in Agent help. Explain saved handle behavior in replay help and recorded fields with the inspection command. Show how to choose between Lua operations in the reference, including how to recover from a failed selection.

Start every page, including an index, with YAML frontmatter between lines of three hyphens. Use only a required single-line `summary` and optional `keywords`. Follow it with the title heading. The path supplies the topic and category.

Write the summary for a model deciding whether to open the page. Start with the task, name the outcome and distinguish the closest alternative. Read neighboring summaries together. If either could describe both pages, sharpen it.

For an index, say which questions belong there. For a Pack, name the constraint that changes the choice. Keep the summary within 1,024 UTF-8 bytes. Put signatures, tool lists and examples in the body.

Use distinct, nonempty keywords for likely wording missing from the title and summary. Prefer specific synonyms and short phrases. Omit the field when it adds nothing. Keep rules in the body.

For example, distinguish a single ranking call from a shared index:

```yaml
summary: Rank or deduplicate strings in one call without building a reusable index.
keywords: [fuzzy matching, near duplicates, text similarity]
```
