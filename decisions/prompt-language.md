# The prompt language: design decisions

## A prompt can also be a tool

One [prompt language](../help/manual/index.md) covers pipelines, tool loops and chats because a single section can combine them. Even one Lua block is a complete body. A leading document title is optional: front matter already supplies the prompt's identity.

Reject unknown keys on load rather than silently ignoring a typo. Direct deserialization and file parsing must agree on declarations so a Host can inspect a prompt before running it. Restrict names to a grammar that fits model providers as well as MCP, letting a Host publish the same identifier unchanged. The Host owns uniqueness across its catalog. Keep a separate display title, reject padding rather than silently trimming it, and accept it in one place to avoid competing titles.

### MCP hints are claims, not permissions

Preserve MCP spelling so publishing a descriptor needs no translation.

A hint left out or written `null` is unset. An absent `annotations:` key, `annotations: {}`, and `annotations: null` all leave every hint unset. Unset does not mean false: MCP defaults `destructiveHint` and `openWorldHint` to true, so filling in false would change what the author left unsaid.

All combinations of hints are accepted and preserved. MCP defines `destructiveHint` and `idempotentHint` as meaningful only when `readOnlyHint` is false, but does not forbid writing them otherwise. They are advisory metadata, so the parser adds no restriction between hints.

The Engine never reads a hint, and the parser does not check a hint against `uses:`. A hint is the author's claim about the prompt as a whole, a section can offer tools of Packs that `uses:` leaves out, and MCP clients treat every hint as untrusted.

### Parse transitively, authorize directly

A list covers its own prompt alone. If A lists B and B lists C, then B may execute C and A may not, and A's list may leave C out. The parse still reads C when it parses A. The owner's reason: "if prompt A calls prompt B, and prompt B calls prompt C, then A implicitly requires C". A rule that made A name every prompt below it would be the alternative, in the owner's words: "the alternative is that every prompt has to exhaustively enumerate all its descendants which is pointless".

The names are in the front matter, where the parser reads them, because a name that Lua computed would be known only when the `execute` runs. The owner's rule: "I want to parse each of those named prompts so that we don't have to find it later". Prompts may list each other, and a prompt may list itself.

Check the language marker for the whole graph before execution. Otherwise a linked prompt could fail on an unsupported version after earlier sections have already done work. Syntax inspection accepts an omitted marker or another unsigned major so callers can inspect archived sources. An explicit null is malformed. `Prompt::check_version` checks the root first, then each linked file once in name order, so all callers report the same first incompatible declaration. While the language is at version zero, replace obsolete syntax rather than growing aliases.

## Sections and prose

The shallowest section headings define the main walk. Treat a leading document title separately so adding one cannot nest the entire program. Sibling names must be distinct for local lookup, but unrelated branches can reuse names. A hidden heading and a missing one must be indistinguishable to a local lookup.

### A Lua block has one accepted spelling, and a near miss fails the parse

A Lua block opens with a line of exactly three backticks and `lua` and closes with a line of exactly three backticks. The parser checks the whole body before it compiles a block, and the first violation fails the parse with the code `fence_invalid`. A label that starts with `lua` in any letter case and differs from it, such as `Lua` or `lua extra`, is a violation. So is an opening or closing line of another shape, and so is a line outside every fence that looks like a `lua` opening line. If the parser read a near miss as prose, a model would receive the Lua source as prompt text.

A fence with another label, such as `json`, is prose, because prompts show JSON and code examples to models in fences. The parser skips the lines inside another fence, so an author shows a Lua block as an example inside a fence of four backticks.

### The Markdown above a Lua block is that block's `prose`, and a thematic break discards the text above it

The parser collects the Markdown that follows a heading or a Lua block, and the next Lua block reads it as the global `prose`. A thematic break, a line of three dashes, empties the collected text, so the text above a break is commentary for human readers. Markdown after a section's last Lua block is commentary too.

A break needs a blank line above it, or Markdown reads the line above as a heading. Emptying the collected text is a break's only meaning, and this one rule explains commentary at the start of a section, before every Lua block, and after the last Lua block.

### The Engine renders the placeholders in `prose` at the block's first read

Each Lua block has its own `prose`. The Engine checks placeholder syntax when the prompt is parsed (rejecting unclosed `{{`, whitespace inside delimiters, empty segments, bare `{{var}}` or `{{sys}}`, and `{{prose}}`). It resolves the `{{...}}` placeholders when the block first reads the global, and it stores the result for later reads. The Engine discards prose that a block leaves unread, so runtime errors such as missing keys never fire there. An assignment to `prose` raises an error.

The Engine sends prose to a model when a Lua block passes it to a call such as `models.infer(prose)` ([Model calls and conversations](models-and-conversations.md)).

## Control flow

Lua controls transitions, not a model interpreting the heading text. Treat the preamble as an ordinary first entry so setup, task ownership and limits do not depend on the presence of headings. Only top-level sections run automatically; a nested helper should not run simply because the walk reached its parent.

A fresh VM per entry prevents earlier paths through the prompt from leaking globals. `var` is the explicit state that survives a transition. Backward jumps permit loops: requiring an acyclic walk would invalidate that pattern.

### A `return` ends the chain, and a walk past its last section returns `done`

A `return` at the top level of a Lua block ends the chain the block runs in. A returned string, number, or boolean is the chain's result as text, and on the main walk that result is the run's result. A `return` of nil, or a bare one, ends the chain with a nil result, the way a walk past its last section ends. A returned table fails with `cannot return a table as a result`. After a block that ends without a `return`, the Engine runs the next block. The rule makes Lua control flow compact: one `return` both ends the chain and states its result.

A `return` ends the chain whatever its value, because the author wrote it to end the chain. If a nil value moved the run on to the next block, `return x` would end the chain or continue it depending on what `x` holds, and `return call(...)` would depend on what the called section did. A `return` inside a function is that function's, and it leaves the chain running.

Every block starts with zero arguments. At the top level, `return ...` ends the chain with the same result as a bare `return`, even when a function forwards those arguments. Lua gives the same empty list of values for a bare `return` and a block that runs off its end, so the Engine marks only the path that reaches the end. The wrapper keeps the mark out of the block's arguments. It uses some of Lua's nesting budget, but a syntax error still reads as it does for the block's source alone, and every line of the block keeps its number.

When the main walk runs past its last section, or a `return` ends it with a nil result, the run's result is the text `done`. A prompt that lacks sections, one whose body is empty or is prose alone, is valid and ends the same way, because its walk ends as soon as it starts.

The output of a prompt is its return value: a prompt that built a file returns the file's text, as in `return store.read('report.md')`. A run has one way in, its arguments, and one way out, its result. The owner's rule: "If a prompt wants to return a file, it should return it as the string of its return value."

### A jump to a child section starts a walk at the child's level

When a section jumps to one of its direct children, the Engine walks the children from that target and falls through the target's following siblings. When the last child ends, the walk resumes at the section after the jumper.

The rules are identical at every level: the Engine's section semantics are independent of the heading level. A detour that ran only the one child and then returned would apply different fall-through rules at a child level than at the top level.

### `call` runs a contained chain and returns the text that the chain ends with, or nil

`call` names a target section, starts a new chain there, and suspends the calling block. The chain follows the rules of the walk: it falls through the target's following siblings, and its sections may jump. It ends when a block executes a `return` or the last section at its level ends. `call` returns the chain's final text as a string, and it returns nil for a chain that ends with a nil result.

A `call` works like a call of a different prompt whose sections happen to be in the same file. The caller inherits only the chain's answer, because the tokens that the chain spent would otherwise bloat the caller.

`call` returns nil for a chain that ends with a nil result because nil tells the caller how the chain ended, where the empty string would read as a reply. The caller tests the value or gives it a fallback with `or`, and a chain can still return the empty string on purpose. With nil, `return call(...)` also hands on what the called chain did: the caller's chain ends with a nil result too, where the empty string would end it with a text that the Engine supplied. A caller that joins the value to a string with `..` gets a Lua error for nil, at the line of the join. A task and a fanout arm that end with a nil result report the empty string, because their text is one field of a result that also says whether they succeeded ([Tasks and fanout](tasks-and-fanout.md)).

A called chain starts from a copy of `var` so it can work locally without mutating the caller's variables. An executed prompt is a stronger boundary: sharing the run keeps accounting and cancellation intact, but importing the caller's variables or files would give the same prompt different hidden inputs depending on how it was started. Validate its arguments against its own declaration. See [store isolation](files-and-the-vfs.md).

### A section names its siblings and its direct children

`jump`, `call`, and the task calls look a section up in the visible set of the section that their path starts at: the other sections with the same parent, plus that section's direct children. The parent, a sibling's child, and the section itself are outside the set. A `jump` or a `call` to a section outside the set fails with an error ([The Engine](engine.md)).

With only the children in the set, two sibling sections would be unable to share one worker, and with only the top-level sections in it, a child section would be unaddressable.

## Sharing code with `require`

### `require` loads a section as a library into the calling section's VM

`require` runs the Lua blocks of the section it names inside the caller's VM. The library reads the caller's globals, `var`, and `args`, and the globals it defines remain for the caller. Runvil's `require` loads only sections of the running prompt, and the Engine leaves Lua's `package` library unloaded.

Shared code exists for reuse, so a library runs only where a section asks for it. With Lua's own `require`, a prompt could load Lua files from disk, and library code would be unable to make a call that waits.

### A library runs once in each section VM, and `require` returns the value of its first `return`

A library's blocks run in order. After a block that ends without a `return`, the next block runs. The first top-level `return` ends the load, and `require` returns its first value, which may be a table or a function. If the first value is nil or the block returns zero values, as with `return ...`, `require` returns `true`. For a library whose blocks all end without a `return`, `require` returns `true`. Later calls in the same VM return the saved value, and a library that requires itself raises an error that begins `require cycle:`. A saved table comes back as the library returned it, and its `__eq` does not run inside `require`.

`require` returns a value of any type because a library returns its module as a table. A `return` ends the load the way a block's `return` ends a chain, and the result `true` in place of a nil value matches standard Lua. The cycle error exists because standard Lua 5.5 lacks cycle detection and recurses until the stack overflows. The Engine tells a library that still loads from a saved value by identity, because an `__eq` that calls its table equal to anything would make a loaded library read as one that still loads, and the second `require` of it would raise the cycle error.

### A library is an ordinary section, and each section requires the libraries it uses

A library section has the same syntax as any section, and the walk enters it like any other. A library that returns a table therefore fails the run there, so the author places it after the section whose `return` ends the run, or nests it under the section that uses it. The placement is the author's responsibility, which the design prefers to a special marker for library sections.

A library that a parent section loaded exists only in the parent's VM, so a called section, a task, and a fanout arm each call `require` themselves. With inheritance, the Engine would replay a parent's libraries implicitly in each child VM.

### A library may call a model while it loads, and `jump` raises during a load

`require` is a Lua function, so a library's blocks run inside the calling block's coroutine ([The Engine](engine.md)) and may call a model, the store, and tools while they load. Library code is ordinary section code that runs in another place. A `jump` during a load raises an error that begins `jump is unavailable while a library loads`, because a transfer of control in the middle of a load lacks a coherent meaning.

The parser leaves `require` calls unchecked, so a `require` of a missing section raises an error when the call runs. A check at parse time would need each block's syntax tree, which the Lua compiler leaves unexposed, and a search of the text would misfire on strings and comments.

## Why inputs are checked and read-only

Use one object even for plain text so a prompt has the same input shape when published as a tool. Restrict the schema vocabulary and close objects by default: a misspelled keyword or optional field should fail rather than disappear. Apply defaults recursively. Treat optional nulls as omissions because models use null for fields they leave out.

### Read-only views must be empty

`args` always holds what the caller passed, so a reader of any section knows where its value came from. The name is `args` because it can only mean what the caller passed, where "input" could also mean what a user sends during the run. One rule for every section also means one way to install `args` in a VM. The owner's reason: "I value uniformity over everything else." A view is an empty stand-in for its table because Lua calls `__newindex` only for a key that a table lacks, so a table that held its own entries would accept a write to each of them.

### A placeholder names data in `args`, `item`, `var`, `sys`, or a Lua global

A placeholder is a path between double braces with no whitespace inside, such as `{{var.greeting}}`. The first segment selects the source: `args` for the arguments, `item` for the member a task or a fanout arm runs for, `var`, or `sys`. Any other first segment reads the Lua global of that name. The segments after the first are keys, as in `{{args.query}}` and `{{item.name}}`. A string renders as written, a number as text, and a table as compact JSON, so `{{args}}` renders the whole object and `{{item}}` renders the whole item.

A missing key, a null value, or a path that ends at a function raises an error at the read of `prose`, and an uncaught one ends the run with the code `substitution`. The error distinguishes a missing key from a path that resolves to JSON null so the author knows whether the key exists. Arrays and objects keep the nulls inside them, and bare `{{item}}` renders a null item as `null`.

The owner's rule: "No function calls in {{ }}." Substitution is data only: a placeholder that called a function would let prose invoke tools.

## The Lua environment

The libraries include `utf8` because it is pure, and an author needs it to cut a string at a character boundary.

### `math.random` draws from the run's seed and the section entry's id

The Engine seeds the generator of each section VM from the run's seed and `sys.id`.
The draws of `math.random` therefore differ from one run to the next and from one section entry to the next, and they repeat in a run with the same seed.
`math.randomseed` with integer arguments seeds the generator as stock Lua does, and with no argument it seeds the generator from its own next draws.
A Pack prelude and a library that `require` loads draw from the generator of the VM they run in.
The generator is Lua's own, which is not cryptographic, so a draw is not a secret.

Stock Lua seeds the generator from the clock and a memory address, when the `math` library loads and at each `math.randomseed` with no argument.
A draw would then differ between a run and a second run with the same prompt, arguments, params, and answers, which the Engine requires to produce the same result ([The Engine](engine.md)).
The section entry's id is a part of the seed because every VM of a run would otherwise draw the same numbers.
The Engine derives the seed of a generator with SHA-256, as it derives the nonce, so the draws give back neither the run's seed nor the nonce ([Tools and Packs](tools-and-packs.md)).

### `table.sort` is stable, and its result depends only on the list and the comparison

The Engine supplies its own `table.sort`, a merge sort.
Elements that compare equal keep the order they had, so two runs sort a list the same way.
The list is a table, or a value that has the `__index`, `__newindex`, and `__len` metamethods, as in stock Lua, and a failure of an argument has stock Lua's text.
The default order is by `<`, as in stock Lua, and no comparison function raises `invalid order function for sorting`.
The sort reads every element once, compares, and then writes every element once, so a sort whose comparison fails leaves the list as it was.
The sort is Lua code, so it is slower than stock Lua's C function, and it holds more arrays of the list's length while it runs.

Stock Lua's `table.sort` is a quicksort that takes a pivot from the clock and a memory address after an unbalanced partition.
Elements that compare equal then end in an order that differs between a run and a second run with the same inputs, which the Engine requires to produce the same result ([The Engine](engine.md)).
A merge sort chooses nothing, and the stable order is the one order that the list and the comparison define by themselves.

### `tostring` and `string.format` print a table, function, thread, or userdata by its name

`tostring` gives a table, a function, a thread, or a userdata that has no `__tostring` as its name alone: `table`, `function`, `thread`, `userdata`, or the `__name` of its metatable.
A `__name` that holds a zero byte counts up to that byte, as in stock Lua.
`%s` in `string.format` prints such a value the same way, and `%p` raises an error.
A `__close` handler receives a failure of an Engine function before `pcall` returns it as a table, and `tostring` and `%s` print it there as the message of that table.
A failure made from such a raised value reads `error object is a table value`, with the value's name in place of `table`.
That covers a block that raises the value and does not catch it, and a metamethod that raises it while an Engine function such as `pairs` runs it.
The Engine recognizes the value by the text Lua made of it, which ends in a name, `: `, and an address.
`json.null` is a userdata whose address is the null pointer, which macOS prints as `0x0`, Linux with the C library glibc as `(nil)`, and Linux with the C library musl as `0`.
So on Linux and macOS a text that is `userdata: (nil)` or `userdata: 0` and nothing more is such a value too, and a raised `json.null` reads `error object is a userdata value` on each.
An error string that is one of those two texts changes with it, as in `error('userdata: 0', 0)`, and one with other text or a position in front of it stays.
A `__name` that is empty, or that holds a `: ` or a line break, keeps its text, and `(address)` takes the place of the address.
An error string that ends the same way changes too: on Linux and macOS, `error('size: 0x1f', 0)` reads `error object is a size value`, and `error('bad byte: 0x1f')` ends in `bad byte: (address)`.
A hex number with more digits than a memory address has, 16 on a 64-bit machine, is no address and stays.
Windows prints an address as uppercase hex digits at the full width with no `0x` in front, so on 64-bit Windows only a 16-digit uppercase hex text starting with `00` counts as an address: there `error('size: 0x1f', 0)`, `error('bad byte: 0x1f')`, and `error('order id: 1234567890123456', 0)` stay, while `error('size: 000000000000001F', 0)` reads `error object is a size value`.
The Engine cannot tell such a string from a raised value, and it changes both so that no address stays in a failure.
Every other value prints as in stock Lua.
Two tables therefore print the same text, and code that must tell them apart compares them with `==`.

Stock Lua prints such a value with its address, as in `table: 0x55d0c0a1e2f0`, and `%p` prints nothing else.
The address is where the allocator put the value, so it differs between a run and a second run with the same inputs, and so does every text that holds it.
The Lua binding's own text for a failure holds the address of a table that a metamethod raised inside an Engine function, so the failure prints as its message.

### `tostring`, `string.format`, `table.concat`, and `table.sort` run a metamethod as stock Lua does

These functions are the Engine's own.
Each runs the author's code, a `__tostring`, `__len`, `__lt`, `__index`, or `__newindex` metamethod or a comparison function, with no protected call of its own around it.
A failure of that code reaches the message handler of an `xpcall` around the call while the variables of that code are still open, so a `<close>` variable closes after the handler has run.
The failure names the line that raised it, also when the raised value is no string or has no position.
To that code each of them is one function with no line, as the stock function is: `error(text, 2)` in a metamethod puts no position in front of the text, and `error(text, 3)` the line of the author's call.
A call that is the whole of a `return` in a function, as in `return tostring(value)`, is a tail call, which drops that function from the levels, so level 3 is then the line that called the function, where stock Lua names the line of the `return`.
When Lua cannot run the code, the failure has stock Lua's text and no position, as in `attempt to call a number value` for a `__tostring` that is a number and `attempt to compare two table values` for two tables with no `__lt`.
A sort compares other pairs of items than stock Lua's does, so for a list of three or more items of mixed types the failure can name another pair: `table.sort({ 1, {}, 'x' })` raises `attempt to compare table with number`, where stock Lua raises `attempt to compare string with number`.
With no comparison function, `table.sort` asks the Engine before each comparison of two items that are not both numbers or both strings whether Lua can call their `__lt`, so a sort by `__lt` takes two to five times as long as a sort by a comparison function that does the same.
That answer is what keeps `(metamethod 'lt')` out of the failure for a `__lt` that Lua cannot call: Lua adds those words in a Lua function, and the stock function, which is C, has none.
`table.concat` joins a table or a userdata that has `__tostring` as `tostring` gives it and a userdata without one as its name, where stock Lua joins strings and numbers only.
It reads each item itself, as `list[i]` in a block does, and hands the stock function a list of its own in one call, so a join pays for one look at each item, and for one question to the Engine about each item that is a table or a userdata, or two about the failure of an Engine function that a `__close` handler received, whose text the Engine makes.
In every other respect it is the stock function: the list is a table or a value with `__index` and `__len`, the bounds are integers, and a failure has stock Lua's text on the line of the call.
`string.format` makes the text in front of an argument that has `__tostring` before it calls that `__tostring`, as the stock function does, and holds that text until the whole is made, so near the memory limit it fails with `not enough memory` for a smaller result than a format of strings alone: at the default limit, `string.format('%s%s', text, value)` fails from a text of 22 MiB, and from 26 MiB with a string in the place of the value.
An argument error names each of them, and `math.randomseed`, `pcall`, `xpcall`, `setmetatable`, and `getmetatable`, as the call is written, as stock Lua does.
`table.sort(5)` raises `bad argument #1 to 'sort' (table expected, got number)`, the same call through a local `order` says `'order'`, and `pcall(table.sort, 5)`, where no Lua code makes the call, says `'table.sort'`, the name in the library.
A call written `value:name(...)` leaves the value out of the count, so `('%d'):format('x')` names argument 1.
One of these functions that another runs as a metamethod, such as a `__index` that is `string.format` on a joined list, is named by the library too, as under the stock function.
A C function of Lua's library in that place, such as a `__index` that is `string.rep`, is named by the metamethod, as in `'index'`, where stock Lua names it `'string.rep'`.
A tail call and a `__call` metamethod read otherwise than in stock Lua.
A call that is the whole of a `return`, as in `return order(5)`, is named by the field of the library, `sort`, and a method call written that way counts its value.
The Engine calls an `__index` or a `__newindex` function of the globals that way, so one of these functions in that place is named by its field, as in `format`, where stock Lua names it `index` or `newindex`.
It calls the message handler of an `xpcall` that way too, so one of these functions as the handler is named `format`, where stock Lua names it `string.format`.
A value whose `__call` is one of these functions is counted among the arguments, so `callee(5)` names argument 2, where stock Lua names argument 1.
The Engine's `pcall` and `xpcall` refuse their own arguments in stock Lua's text on the line of the call, as in `bad argument #2 to 'xpcall' (function expected, got number)`.
Under either, an `error` in the called code counts one level more than under stock Lua's: `error(text, 3)` in the called function puts no position in front of the text, where stock Lua names the line of the `pcall`, and level 4 names that line.
Under a tail call, the refusal that a function of this entry makes of its own arguments is on the line that called the function the `return` is in, and it has no position when no Lua code called that function, where stock Lua has the line of the `return`.
Calls that nest without end, such as a `__tostring` that prints its own value, fail with Lua's `stack overflow` at the default memory limit, where stock Lua fails with `C stack overflow` at about 200 levels.
That failure names the author's line when the stack runs out in the author's function, and has no position when it runs out in an Engine function.
A metamethod that Lua runs for an operator, such as a `__len` that sorts its own table, takes one of Lua's nested C calls at each level, so that nest fails with Lua's `C stack overflow` at about 200 levels, as in stock Lua.
While they take a table the functions of this entry call no Rust function that makes a nested C call, so the failure is Lua's own string.
`string.format` and `table.concat` call the stock function under a protected call, which is a nested C call, so with one of them at each level of such a nest the limit is met in that call, and the text has no position, where stock Lua names the author's line.
Where the limit is met inside another Engine function, such as `json.encode` or the `__tostring` of an error value, the caught failure is an error value, as the failure of any Engine function is, and its message has `C stack overflow` in it.
It is an error value too where the limit is met while a function of this entry reads the metatable of a userdata, such as the message list: to print it, to join or sort it as a list, to join it as an item of a list, or to compare it in a sort.
It is one as well where the limit is met while `tostring` prints a table that has no `__tostring` and a `__name` with a zero byte in it, or while `tostring` prints or `table.concat` joins the failure of an Engine function that a `__close` handler received.
A `%s` of `string.format` gives an error value for such a table and such a failure too: the Engine makes that text when the stock function reaches the conversion, deeper than any call of the function's own.
For a userdata such as the message list `string.format` meets the limit in a call of its own before it reads the metatable, so it fails with Lua's string there.
A `stack overflow` that Lua meets in that read is an error value in the same way, with `stack overflow` in its message.
At the limit of nested C calls, the caught failure is Lua's string and no error value in each of those cases where the traceback of the failure is long, as it is for a block far down its file or under functions with long names: a long traceback takes one nested C call more, which Lua refuses.
One block gives the same result in every run.
Under a memory limit below the default, such a nest can fill the Lua heap before the stack, and it then fails with `not enough memory`: a `__tostring` that prints its own value with `string.format` does at 48 MiB.

Stock Lua's functions are C functions that call a metamethod directly.
A protected call inside the Engine's function would catch the failure and raise it again: the variables of the metamethod would close before the author's handler ran, and the failure would name the line of the call in place of the line that raised it.
So the Engine's function has none, and what Lua cannot run, Lua refuses in that function, in its own text.
A C function has no line, so the level of an `error` in a metamethod that names the stock function adds no position, and the next level is the author's call.
The Engine's functions are Lua functions, which have a line each, so the Engine compiles them with none, and each calls the author's code itself: an author's `error(text, 2)` then names no Engine file, and a count of levels reaches the same lines as under stock Lua.
A failure that Lua raises in a function with no line starts with `?:?:`, and one that it raises in any other Engine function starts with the name of an Engine file and a line.
Such a failure is a refusal of Lua's in one of these functions or in the guard of the globals, or the stack overflow above, and which function the stack runs out in follows the sizes of the frames on it.
So the Engine takes such a position off the front of a failure's text, where `pcall` and `xpcall` hand the failure to the author's code and where the run reports it.
The rule reads a text, so an author's own text that starts the same way loses that start: `error('?:?: x', 0)` reads `x`.
Under a `pcall`, a `__close` handler receives the text as Lua raised it, with that start, and under an `xpcall` it receives what the message handler returned.
One refusal has other words in a Lua function than in a C function: of a `__len` or a `__lt` that cannot be called, Lua says there which metamethod it was.
The Engine therefore asks, before it takes a length or compares two values, whether Lua can call that metamethod, and raises stock Lua's text itself.
Lua keeps the name of a call for the function it calls, and keeps none for a Lua function that it tail-calls, where a C function that is tail-called runs under the caller's own name.
So under a tail call the Engine's function gives the name of the library's field, which is the name stock Lua gives `return table.sort(list)`.
A refusal is on the line of the code that called the function, and a tail call puts the Engine's function in the place of the function that made it, so that code is the caller of that function.
A C function names itself in a refusal by the Lua code that called it, and by the library only when no Lua code did: under the stock function a C function calls the metamethod, and under the Engine's function Lua code does.
Lua tells a C function how many values a `__call` put in front of the arguments, and the Engine has no safe read of that count, so the Engine's function counts the called value.

### A function that no Lua code calls by name has the same name in every run

Where a C function or an Engine function makes a call, Lua has no name for the called function from the code, and it looks for one among the globals and the fields of the libraries.
The Engine gives that search the functions of Lua's libraries, the global functions of Lua, and its own global functions, such as `jump` and `log`, each under its own name.
So an argument error of a function of Lua names it by that name, whatever other global or field a block holds it under: after `up = string.upper`, `pcall(up)` returns `false` and `bad argument #1 to 'string.upper' (string expected, got no value)`.
A traceback names the frame of such a call the same way, as in `function 'math.floor'` and `function 'jump'`.
The Engine's own global functions word their refusals themselves.
Every other function has no name there, where stock Lua gives a global that holds it: an argument error names it `?`, and a traceback gives a Lua function as `function <file:line>`, with the line that defines it, and a C function as `?`.
A call that Lua code makes is named by that code, as in stock Lua.
The code has no name for a Lua function that a `return` calls as its whole, or for a function that it calls as a value with no name, as in `pick()(5)`, so a traceback takes the name of each from the search too.

Stock Lua's search reads the globals and the libraries as a block left them, in the order of Lua's own walk, and takes the first name that holds the function.
That order differs between a run and a second run with the same inputs.
So a function that a block holds under two names, as `up` and `string.upper` above, would have one name in one run and the other in the next, in a text that `pcall` returns to the block and in the failure that the run records.

### Reserve shared names

An assignment that shadows a built-in can silently change later blocks. Namespace functions keep handles plain data instead of making their behavior depend on a metatable.

### `var` is a guarded table of JSON data

`var` is an empty proxy table over a hidden data table, and each table that an author reads from it is a view of the same kind. The proxy checks each write at the assigning line, by the rules of `json.encode`: a function, a userdata, or a thread raises an error that says the value `must be JSON data`, and a table that mixes list items and named keys raises an error that names it. A write that would break its table's shape as a list or an object raises too, such as a boolean key, a named field in a list, or an index past the end of a list. A view measures and iterates like the table it stands for: `#` gives the length of the data, `pairs` and `next` visit its entries, and `var.items[#var.items + 1] = x` appends to a list.

A write also raises an error for a string key that is not valid UTF-8, and for a table that it would put more than 127 levels deep.
The levels count from `var` itself, which is the first, and they count the same whether one write made them or one write for each.
So a value under a field of `var` nests at most 126 tables deep, one fewer than `json.encode` accepts.

The proxy is empty because Lua calls `__newindex` only for a key that a table lacks, so only an empty table sees every write. The guard refuses a write that `var` cannot hold as JSON data, where the write is made, because the read-back of `var` at the end of the section would otherwise fail on it or silently drop a part of it. The Engine sets `__len` on each view, and its own `pairs` and `next` read through one, so that an author treats a `var` table as a plain table.

The 127 levels are those of the whole of `var`, because the Engine hands the whole of it to a called chain and to a task, and reports it in the event that starts a task, so its JSON text must read back.
A limit on the value of each write alone would let a write for each level nest `var` to any depth.
A key that is not UTF-8 has no JSON form, so the read-back of `var` would fail on it.

### `sys` is a sealed table of facts about the run and the section entry

`sys.when` is the run's start time, `sys.id` is the section entry's id, such as `0.0` for the first section that the main walk enters ([Tasks and fanout](tasks-and-fanout.md)), `sys.taskid` is the enclosing task, `sys.section_name` is the name of the running section, which is the empty string in the preamble, and `sys.section_count` is the number of top-level sections of the section's own prompt, the preamble included. `sys.index` exists in every section of a task chain when the spawn supplied an index. A read of an unknown field raises an error that begins `unknown sys field`, and a write raises one that begins `sys is read-only`.

The entry's first tool call installs `sys.model` when the chain has a selection. It tracks `models.use` and names the chain's current local model. During replay a role awaiting a deployment reads as nil. The recorded answer identifies the model that answered that round.

The table refuses writes because `sys` is runtime metadata: the Engine writes it, and an author only reads it. The Engine reads the start time from its caller ([The Engine](engine.md)).

### `log` records a UTF-8 string checkpoint, and the Engine removes `print`

`log(message)` takes one valid UTF-8 string (multiline and arbitrary length included) and reports it as an `Event::Lua` under the current section. There is no event count or byte quota on `log`, and no character or control-character ban, because prompt Lua is trusted.

### `pairs` and `next` visit keys in a fixed order

The Engine supplies its own versions of `pairs` and `next`.
Each visits the keys that are whole numbers from 1 up in rising order, then the other keys sorted: booleans, then the other numbers, then strings.
So a list comes out in index order, before any named field.
`tasks.fanout` runs the arms of a collection in the same order, whatever a `__pairs` of the collection gives ([Tasks and fanout](tasks-and-fanout.md)).
The place of a key depends on the key alone, so two runs walk a table the same way, and a table with a gap in its indices too.
A loop of `next` may clear keys as it goes: every other key keeps its place, and the loop visits each key that is left once.
Each raises an error for a table that has a table, a function, a userdata, or a thread as a key.
The error names the type of such a key, and of several types the first by name.
`next` raises an error for such a key as the key to go on from, and for a NaN there.
Such a table still reads and writes by key, so a set of objects works as a lookup, and a block that must walk the objects keeps them in a list as well.
Each reads through a view, so a walk of a `var` table or of a table inside `args` visits the entries of the data in that order, and the value it yields for a nested table is a view too. A `__pairs` metamethod still applies, on a table and on a userdata.

Lua leaves the order of hash keys open, and the Lua binding sets the hash seed itself. The sort makes the order independent of that internal hash state.
The order does not use the length of the table, because the length of a table with a gap differs between two runs, as the next entry says.
A key that is a table, a function, a userdata, or a thread has nothing to sort by except its memory address, which differs between a run and a second run with the same inputs.
A walk in the order of the addresses would give two such runs different results, and a walk that left those keys out would lose data without an error.
No table holds a NaN as a key, so a walk has no key after one, and the sort would place a NaN by its sign, which differs between two processors for the same division.

### The length of a table with a gap in its list differs between runs

`#t` is the number of items of a list, a table that holds a value at every index from 1 up to its last.
For a table with a gap in those indices, `#t` is an index that holds a value and whose next index holds none, and two runs with the same inputs can get different ones.
`table.insert`, `table.remove`, `table.concat`, `table.unpack`, and `table.sort` measure a table by `#t`.
A block that needs the same result in every run keeps its lists without a gap.
Every other Engine function treats such a table the same way in every run.
`pairs`, `next`, and `ipairs` do not use the length, and `tasks.fanout` ends the list at the first gap.
`json.encode`, a write to `var`, and the conversion of a table to data raise an error that names the missing item.
`tools.offer` takes the entries from index 1 to the first that the table itself lacks, or as many as a `__len` metamethod gives, up to the first that no read gives.
It refuses a key outside them, which a key that the table holds past that first missing entry is, though the `__len` counts it, and it refuses the missing entry itself when the table holds no such key.
It reads a view, such as a table global of a Pack prelude, as the table that the view stands for, whose `__len` it does not ask.

`#` is an operator of Lua and not a function, so the Engine cannot supply its own version of it as it does for `pairs`.
Lua finds the end of such a list with a search that starts from the hash seed, and the Lua binding sets that seed itself.
A list without a gap has one end, so its length is the same in every run.
`table.concat` and `table.sort` are the Engine's own and still measure by `#t`, as the stock functions do and as `table.insert` must: a second rule for them alone would leave the block's own `#t` as it is.

### An error for one entry of a table names the entry whose key comes first

Some functions check every entry of a table that an author passes: the options of `models.get` and `models.use`, the keys and the short form of the parameters of `tools.adhoc`, the array of `tools.offer`, the keyed part of a `tasks.fanout` collection, and each table of a value that the Engine converts to data.
The Engine checks the globals that a Pack's prelude defines the same way.
When several entries fail the check, the error is the one for the entry whose key comes first: booleans, then numbers, then strings in byte order, then any other key by the name of its type.
`tools.offer` makes four checks in turn: it refuses the first table among the entries of its array, then a key outside the array, of several the one that comes first, then an entry that a `__len` counts and no read gives, and then the first entry that names no tool or Pack.
The array that a `__len` counts ends at the first entry that no read gives, so a table that the array holds past that entry is a key outside the array and no entry of it.
A `__len` that is no function raises an error.

The Engine reads such a table in the order of Lua's own walk, which differs between a run and a second run with the same inputs.
A check that stopped at the first entry it read would give the two runs different error texts, and a block that catches the error can act on its text.

### A path, and a refusal of `tools.adhoc`, quotes at most 64 bytes of a key or a name

A path such as `value.items[3]` shows a key longer than 64 bytes as its first 64 bytes, without a character that the cut would split, and its length, as in `value.kkkk... (1000 bytes)`.
A path of `var` shows a key the same way, wherever the key was written.
`tools.adhoc` shows a key, a name, and a type that it refuses the same way.
Other errors that name one key quote it whole, such as an unknown option of `json.encode` or of `tasks.spawn`, a key outside the array of `tools.offer`, and a write to `args` or to `sys`.

An error text goes to the model, the log, and the record of the run.
A key can be as long as the VM's memory allows, and a text that quoted it whole, once for each level of a path, could be many times that size.
An error that quotes one key once is no longer than the key and the words around it, and a block can raise a text of that length itself with `error`.

### One guard on `_G` answers reads of `args`, `item`, `prose`, and `context`, and `setmetatable` refuses finalizers and weak tables

The Engine puts one metatable on the globals table. It answers reads of `args`, `item`, `prose`, and `context` and raises on an assignment to any of them. An author's `setmetatable(_G, mt)` records `mt` behind the guard, so the documented pattern of default values for globals works. Author code can overwrite every other Engine global for the rest of that VM.

An `__index` or a `__newindex` of the author's metatable that is a function runs as stock Lua runs it, with the same levels for `error`.
One that Lua cannot index, such as a number, fails in Lua's own text, as in `attempt to index a number value`, on the line of the read or the write.
A `pcall` around that line catches the text with no position in front, where stock Lua has the line.
A table that is the `__index` or the `__newindex` hands the read or the write to its own `__index` or `__newindex`, and a failure there that is not raised by the author's code has no position in a caught text either, in the words stock Lua has.
A C function of Lua's library that is the `__index` or the `__newindex` itself, such as `string.rep`, refuses its arguments with no position too, and names itself by the library, as in `'string.rep'`, where stock Lua has the line and the name `'index'`.
The guard is a Lua function of the Engine between the author's line and the author's metatable, and the Engine compiles it with no line, as it does `tostring`, `string.format`, `table.concat`, and `table.sort`, so Lua names neither a line nor a variable of the guard.
For the same reason `error(text, 2)` in an `__index` function of a table that is the author's `__index` puts no position in front of the text.

The Engine's own Lua code calls no global that author code overwrote.
It takes each global it uses when the VM is made, before any block runs.
A `tasks` function checks a table and then reads it, and a function of the author's in place of `ipairs` or `type` would run between the two.

A `var` global that author code replaced or removed raises an error at the next `call`, spawn, first read of a block's `prose`, `jump`, `return`, or end of the section, where the Engine reads `var`.
The Engine reads the globals table itself for it, so the author's metatable does not answer for a removed `var`, and no code of the author's runs inside that read.
It tells its own table from another by identity, so a table in the place of `var` is a replacement whatever its `__eq` returns, and that `__eq` does not run.

`setmetatable` raises for a metatable with a `__gc` or `__mode` field on any table. Lua runs finalizers with hooks disabled, so a finalizer that loops would continue to run after a cancel; weak tables make table membership depend on GC timing and hash order, breaking deterministic replay across runs.

### `json` is a global table with `json.null` for null and `json.array` for lists

The members of `json` are `encode`, `encode_lines`, `decode`, `decode_lines`, `null`, and `array`. `json.decode` returns fresh writable tables and returns `json.null` for each JSON null. Every key of a decoded object is the name of a field, whatever its text. `json.null` is truthy, and code tests for it with `v == json.null`. An unmarked empty table encodes as `{}`, and `json.array()` returns an empty table that encodes as `[]`. The `_lines` functions read and write JSON Lines.

The table is always present because `require` loads only sections of the running prompt. Null is a sentinel value so that a key whose value is null remains in its table. A sequence encodes as an array, so only the empty array needs the `json.array()` marker. The JSON library that parses the text reads one key of an object as JSON text of its own, in a build where any crate asks it to, and that text is parsed with a nesting limit of its own, so a small text with such keys inside one another would nest past every limit and end the process. The Engine's parse therefore reads every key as a name, and so does the parse of a tool's structured output.

### `json.encode` raises for a value outside JSON and names its path

`json.encode` raises for a function, a thread, a userdata other than `json.null`, NaN, an infinity, a table that mixes list items and named keys, and a list with a gap. The message names the place, as in `value.items[3]`. The encoder writes keys sorted, so the same value produces the same text and the same error on every run. The option `{ debug = true }` writes a placeholder string such as `"[function]"` for each refused value.

The Engine walks the value itself, because the Lua binding's own conversion silently drops keys from mixed tables and leaves the path out of its errors. The walk reads through sealed views such as `var`, `args`, and a Pack prelude's read-only `var` view. `json.encode`, `models.get` and `models.use` read options the same way so `json.encode(x, var.opts)` and `models.get('strong', var.opts)` read the stored options instead of seeing an empty proxy.

### A table that the Engine converts to data has no gap and nests at most 127 deep

The Engine converts a Lua value to JSON data for the arguments of `tools.call`, the `item` of a spawn and of a fanout member, a field of a message, and a global that prose names.
A table that holds a value at index 1, or that `json.array` marked, converts to a list of its items, and what its other keys hold is left out, whatever the key is: a name, a boolean, a table, a function, a userdata, or a number that Lua does not hold as an integer from 1 up, such as 0, -1, 2.5, or 2^63.
Any other table converts to an object, whose keys must be strings.
Every string key of an object that is UTF-8 is the name of a field, whatever its text, and a key of an object or a string that is not UTF-8 raises an error.
A key of an object that is a table, a function, a userdata, or a thread raises an error that names the key's type and nothing else of the key, as in `value.rows has a table key; object keys must be strings`.
The conversion raises an error for a list with a gap, for a table that holds itself, and for a value nested more than 127 tables deep.
A sealed table that only a function can read converts to an empty object, and counts as one level.
A table that holds itself through a sealed table raises the same error as one that holds itself directly.
The error names the place, as in `value.rows is missing list item [4]`, except for a table that holds itself, whose error is `recursive table detected` and names none.
These rules apply to the tables that become data, so what another key of a list holds is not checked.
It counts toward the limits below all the same, so that a value is too large on every run or on none: which entries the Lua binding reads of a table with a gap differs between two runs.
A number that is NaN or an infinity converts to null with no error, where `json.encode` and a write to `var` raise an error for it.
A view of a message record inside the value converts to the record's data, and counts as that data: its nesting adds to the tables that it sits under, and its values and the bytes of its strings count toward the limits below.
When several entries of one table cannot convert, the error is the one for the entry whose key comes first.
One value may hold as many values as one eighth of the VM's memory limit, which is 8,388,608 at the default, and a value past that raises `the value is too large to convert`.
Each sealed table that the conversion reads through on the way to a table counts as one value, each time the conversion passes it.
It may also hold as many bytes of strings as the limit, keys included, with a string counted each time it occurs, and past that it raises the same error, whatever else is wrong with it.
The conversion does not look into a table nested more than 127 deep, and it counts nothing of a key that is a table or a view of a message record, so what one of those holds counts toward neither limit.

The Lua binding makes the conversion, and several of its ways need a rule on top.
It takes the length of a table as the number of its items, and the length of a list with a gap differs between two runs, so one table would become a list of three items in one run and of five in another.
It reads an object in the order of Lua's own walk and stops at the first entry that it cannot convert, so two runs would name different entries.
Its error for a key that is a table says whether that table holds a list, and two such keys have no order that every run agrees on, so the error for such a key is the Engine's own.
It follows a value to any depth, and a value some thousands of tables deep overflows the stack of the process.
A value 127 tables deep is the deepest whose JSON text reads back.
The Engine converts a copy of the data in place of each sealed table, and inside a copy the binding does not know a table that holds itself for one it has met, so it would read that table a second time, below the 127 levels.
A record can hold the data that an earlier conversion made of another record's view, so a view that counted as one value would let each record nest deeper than the one before it, to any depth.
The JSON library that the binding converts to can read one key of an object as JSON text in place of a name, when any part of the program turns that on, and it does so only for the key that Lua's own walk puts first, so the Engine reads the keys of an object itself.
The data is a copy of the value's strings outside the VM's memory limit, one copy for each time a string occurs, so a value that fits the limit could make data many times that size.
The count of values bounds the rest of the data at the size that the entry on the limits of a conversion gives.
To name the entry whose key comes first, the Engine also reads the strings of a value that cannot convert, every one that the binding would read in the tables that the conversion looks into, where the binding stops at the first fault.
The bytes are counted before they are read, so that one conversion copies at most as much text as the limit, or twice that where the text is that of views of message records, which the binding copies once more on the way to the data, and one refusal reads each string a fixed number of times and copies the key of each entry that it refuses twice more, and up to 64 bytes of it twice again where the error names a place.
The binding copies one thing more, uncounted, and twice: the record of a key that is a view of a message record, which it reads to tell that the key is no string before it refuses the key, one such record for a conversion.
The conversion writes null for a number that JSON cannot hold, as the JSON library's own reader does, and the Engine leaves that as it is: the result is the same in every run, and a refusal would fail a prompt that passes such a number today.

## Errors and limits

### Lua catches every Engine failure as a table with `kind`, `code`, and `message`

`pcall` returns a failure as a table whose `tostring` is its message. `kind` is a string that an author branches on, such as `lua`, `store`, `tool`, `model_failure`, and `canceled`. `code` is the tag of the exact failure, such as `lua_quota`, and an uncaught error ends the run with it ([The Engine](engine.md)). `message` starts with the prompt's file and line when the failure has a location.

The table prints as its message, so code that prints a caught failure shows the text, and code that branches reads `kind`.

A failure that ends a block is text, so bytes of its message or of its traceback that are not UTF-8 read as the replacement character U+FFFD, as they do in the text a block returns.
A traceback names a function by the name that the calling code reads it by, which can be any key, and an Engine refusal quotes a key it refuses, so either can hold such bytes: the failure then keeps its own message and line, where a refusal of the text would take their place.

### Invalid strings

Lua strings can contain arbitrary bytes. Reject malformed UTF-8 where changing a value would change what the prompt asks for. Diagnostic text may use replacement characters so reporting a failure does not mask the original error.

### A cancel passes through `pcall`, and a stop raises an error that `pcall` catches

When the Host cancels a run, the Engine's `pcall` and `xpcall` raise a caught failure again, and `xpcall` skips the author's message handler. A Lua block may run any number of instructions, a hook reads the cancel flag every 10,000 instructions, and an Engine function that is Rust code and reads many tables in one call reads it at each table with a metatable ([The Engine](engine.md)). A cancel passes through `pcall` because cancellation is the only way to stop a runaway loop.

A stop drops the model round or the tool call in flight and leaves the cancel flag clear. The waiting Lua call raises an error of kind `canceled`, and a `pcall` around it catches the error. The built-in chat prompt wraps `models.loop` in `pcall`, so a stop ends one reply and the chat continues ([The Harness and the Host API](harness-and-host.md)).

### A call that waits raises an error inside a callback of a C function

A call that waits, such as `tools.call`, yields the block's coroutine, and Lua refuses a yield that would cross a C function.
Lua's `string.gsub` is a C function, so a waiting call inside its replacement function raises Lua's own error, `attempt to yield across a C-call boundary`.
The Engine's `tostring`, `string.format`, `table.concat`, and `table.sort` are Lua functions, so a waiting call works inside a `__tostring`, a `__len`, a `__lt`, and a comparison function that one of them runs, inside the `__index` of a list that `table.concat` joins, and inside the `__index` and the `__newindex` of a list that `table.sort` sorts.

### One `json` or `var` conversion has a nesting limit and a size budget

The limits are fixed numbers:

- `json.encode` and `json.decode` accept 127 levels of nesting.
- `var` holds 127 levels of nesting, with `var` itself as the first.
- `json.decode` accepts 8,388,608 bytes of input.
- `markdown.parse` accepts 1,048,576 bytes of input.
- One `json.encode` call or one write to `var` may visit as many values as one eighth of the VM's memory limit in bytes, which is 8,388,608 values at the default of 64 MiB.
- One path of an encoded value may have 100,000 keys that are strings or tables.
- The data that one `json.encode` call, one write to `var`, or one conversion of a table to data builds is held outside the VM's memory limit. It takes up to about 670 bytes for each value, so up to about 84 times the limit, which is 5.2 GiB at the default.
  A conversion of a table to data takes about twice as much for a view of a message record, whose data the binding copies once more on the way.

The nesting limit is 127 because `serde_json`, which parses the input of `json.decode`, refuses the 128th nested array or object, and the encoder writes only a depth that the decoder accepts. The size budget exists for tables that are small in Lua and huge once converted: a conversion runs inside one Rust call, outside the instruction hook and outside the limit on the Lua heap. The budget counts values and the bytes of strings. It does not count the memory that the data takes for each value, which is largest for an object of one key, so a table that many places share can make data of the size above from about one megabyte of the Lua heap.

### A block near its memory limit can run in one run and fail in the next

A block that fills most of the memory limit of its VM can run in one run and fail in the next with the same inputs, and it can fail under a limit that is larger than one under which it runs.
A `pcall` catches the failure, which is `not enough memory` or, where a function of Lua's library asks for the stack of its results, that function's words, such as `too many results to unpack` from `table.unpack`, `stack overflow (string slice too long)` from `string.byte` and `utf8.codepoint`, and `stack overflow (too many results)` from `string.unpack`.
The memory limit of a VM counts what Lua has allocated and has not freed, and Lua's collector frees in steps that it takes while a block runs.
Which values it has freed at one instruction of a block can differ between a run and a second run with the same inputs.
The collector marks the values of a table in the order of the table, the order of the names in a table, the table of the globals among them, goes by a seed that is new for each VM, and a value that a step marked stays until the cycle after that one sweeps it, though the block drops it before that.
When the limit refuses an allocation of Lua's own, other than the growth of its stack, Lua makes a full collection and tries the allocation again.
`table.concat` and the functions of Lua's library that build a string in a buffer, such as `string.rep` and `string.upper`, grow that buffer with no second try, and Lua grows its stack with none, for a deep recursion and for a call that returns many values, such as `table.unpack` of a long list, so what the collector has not freed at that call counts against the block.
So a block that makes such a call with most of its limit in use can fail under limits above the least limit that runs it, and near an edge of such a band of limits it can have both outcomes.
A block that keeps a list of 25,000 floats in a global and joins it with `table.concat` runs in every run under a limit of 1,000,000 bytes, fails in every run under limits about 2% to 3%, 11% to 16%, and 37% to 43% above that, has both outcomes over up to about 10,000 bytes of the limit at the edges of those bands, and runs in every run again from about 1,435,000 bytes.
With 25,000 strings made in front of the join and a table of 1,000 slots held beside the list, the block has both outcomes over about 34,000 bytes of the limit at one edge.
With the list in a local variable of its own, the heap of that block is the same in every run, and the block has one outcome under each limit.
No rule holds a block that keeps its data in a global, in `var`, or under a name of a table to one outcome, and no bound of those bytes is known for every block.
The Engine leaves the collector as stock Lua has it: a collector that runs a whole cycle at once holds the block, and a cancel of the run, for one collection of the whole heap, and the heap of a block can still differ between two runs where a table lost keys and took new ones.
