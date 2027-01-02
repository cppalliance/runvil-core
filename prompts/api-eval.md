---
name: api_eval
description: "Mechanistically run the fresh-reader API design evaluation: an orchestrator generates distinct caller tasks, fans them out to a toolless subject model, evaluates each answer, and synthesizes what worked and what didn't."
runvil: 0
args:
  type: object
  properties:
    api:
      type: string
      description: Public API surface (declarations, referenced types, doc comments, examples, or screens) to evaluate.
    count:
      type: integer
      description: Number of distinct tasks to generate and run against the subject model (default 10).
      default: 10
    context:
      type: string
      description: Optional extra context for the orchestrator when inventing tasks. Never shown to the subject model.
  required: [api]
  additionalProperties: false
models:
  orchestrator:
    description: Frontier model that designs tasks, evaluates each subject answer, and synthesizes the final bullets.
    requires: [no-tools]
    fallback: default
  subject:
    description: Fresh-reader model that attempts each task using only the supplied API surface and no tools.
    requires: [no-tools]
    fallback: default
---

# API Design Evaluation

Mechanistic implementation of the fresh-reader review loop in `api-design-rulebook.md`.

## Plan Tasks

You are designing a test suite of {{var.count}} distinct, realistic caller tasks to evaluate the supplied API from a fresh caller's perspective.

Cover a spread of situations grounded strictly in the API surface:
- Common happy-path tasks
- Failure, error, timeout, or cancellation recovery
- Boundary inputs, invalid states, or ordering/lifecycle traps
- Plausible requirement changes that test whether the API composes cleanly

Requirements:
- Every task must be different and must ask the caller to actually use the API (no trivia or generic advice).
- Do not leak implementation details, hidden warnings, or answers inside the task prompt.
- Write each task as a short, concrete prompt for a developer who can see ONLY the API text below.
- Return ONLY a JSON array of exactly {{var.count}} objects, with no markdown fences and no surrounding prose.
- Each object must have exactly these string keys: `id` (e.g. "T1"), `title` (3-6 words), and `task` (the prompt handed to the subject model).

API surface:
{{args.api}}
{{var.extra_context}}

```lua
local helpers = require("/Plan Tasks/Helpers")

local count = args.count
if count == nil then
    count = 10
end
assert(math.type(count) == "integer" and count >= 1 and count <= 50, "args.count must be an integer between 1 and 50")

var.count = count
if type(args.context) == "string" and args.context:match("%S") then
    var.extra_context = "\nExtra task-design context (do not leak to subject):\n" .. args.context
else
    var.extra_context = ""
end

local orchestrator = helpers.orchestrator_handle()
local raw = models.infer(orchestrator, prose)
local tasks_list = helpers.decode_tasks(raw, count)

var.tasks = tasks_list
store.write("tasks/list.json", json.encode(tasks_list))
```

### Helpers

```lua
local M = {}

function M.orchestrator_handle()
    local base = models.get("orchestrator")
    local ok, handle = pcall(models.get, base, { effort = "medium" })
    if ok then
        return handle
    end
    if type(handle) == "table" and (handle.reason == "unsupported_setting" or handle.reason == "unknown_capability") then
        return base
    end
    error(handle)
end

function M.strip_fences(text)
    local trimmed = text:match("^%s*(.-)%s*$")
    local inner = trimmed:match("^```[%w_-]*%s*\n(.-)\n```%s*$")
    if inner then
        return inner
    end
    return trimmed
end

function M.decode_tasks(raw, expected_count)
    local cleaned = M.strip_fences(raw)
    local ok, parsed = pcall(json.decode, cleaned)
    if not ok or type(parsed) ~= "table" then
        error("orchestrator did not return a valid JSON array of tasks: " .. tostring(parsed))
    end
    local out = json.array()
    for i, entry in ipairs(parsed) do
        if type(entry) ~= "table" or type(entry.task) ~= "string" or not entry.task:match("%S") then
            error("task entry " .. i .. " is missing a nonempty string 'task' field")
        end
        local id = type(entry.id) == "string" and entry.id:match("%S") and entry.id or ("T" .. i)
        local title = type(entry.title) == "string" and entry.title:match("%S") and entry.title or ("Task " .. i)
        out[i] = {
            index = i,
            id = id,
            title = title,
            task = entry.task,
        }
    end
    assert(#out > 0, "orchestrator returned an empty task list")
    if #out ~= expected_count then
        log("note: requested " .. expected_count .. " tasks, received " .. #out)
    end
    return out
end

return M
```

## Run Subject

```lua
local subject = models.get("subject")
local results = tasks.fanout(subject, "Solve", var.tasks)

var.eval_items = json.array()
for i, result in ipairs(results) do
    assert(result.ok, "subject worker " .. i .. " failed: " .. tostring(result.text))
    var.eval_items[i] = {
        index = var.tasks[i].index,
        id = var.tasks[i].id,
        title = var.tasks[i].title,
        task = var.tasks[i].task,
        answer_path = result.text,
    }
end
```

### Solve

Use only the supplied material; do not assume unstated internals or rely on external tools.

Walk through finishing the task below using the supplied API. Show exact calls or actions, expected results, and next steps. Where you hesitate, state the question, your first answer, and what in the material or its gaps suggested it. Stop before proposing fixes.

Task ({{item.id}}: {{item.title}}):
{{item.task}}

API surface:
{{args.api}}

```lua
local answer = models.infer(prose)
local path = "answers/" .. sys.index .. ".md"
store.write(path, answer)
return path
```

## Evaluate Answers

```lua
local helpers = require("/Plan Tasks/Helpers")
local orchestrator = helpers.orchestrator_handle()
local results = tasks.fanout(orchestrator, "Evaluate", var.eval_items)

var.eval_paths = json.array()
for i, result in ipairs(results) do
    assert(result.ok, "evaluation worker " .. i .. " failed: " .. tostring(result.text))
    var.eval_paths[i] = result.text
end
```

### Evaluate

Evaluate how well a fresh reader could use this API to complete the task, comparing the reader's answer against the supplied API surface.

Keep it short. Follow this exact structure and nothing else:

Judgment: <one sentence stating how well it performed>

What worked:
- <short concrete bullet>

What didn't:
- <short concrete bullet naming the gap, hesitation, wrong call, trap, or missing contract>

Task ({{item.id}}: {{item.title}}):
{{item.task}}

API surface:
{{args.api}}

Subject answer:
{{var.answer_text}}

```lua
var.answer_text = store.read(item.answer_path)
local evaluation = models.infer(prose)
local path = "evals/" .. item.index .. ".md"
store.write(path, evaluation)
return path
```

## Synthesize

You have per-task evaluations from {{var.task_count}} independent fresh-reader attempts against the same API surface.

Read all the bullet points across every evaluation, merge duplicates, drop noise, and return a crisp summary using this exact structure:

What worked:
- <short concrete bullet summarizing a pattern that worked across tasks>

What didn't:
- <short concrete bullet summarizing a recurring defect, gap, trap, or missing contract>

Per-task evaluations:
{{var.all_evals}}

```lua
local helpers = require("/Plan Tasks/Helpers")
local chunks = {}
for i, path in ipairs(var.eval_paths) do
    local meta = var.eval_items[i]
    chunks[i] = "### " .. meta.id .. ": " .. meta.title .. "\n" .. store.read(path)
end
var.task_count = #chunks
var.all_evals = table.concat(chunks, "\n\n")

local orchestrator = helpers.orchestrator_handle()
return models.infer(orchestrator, prose)
```
