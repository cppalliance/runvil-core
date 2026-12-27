-- Runvil's `require` for a section VM.
--
-- The Engine installs this once per VM. The chunk arguments are Engine
-- captures, never globals: `resolve(path)` asks the caller's resolver for
-- the library a path from the top of the prompt names, and returns the
-- library's identity and its path as the Engine prints it;
-- `begin_load(identity, entry)` loads the library on a cache miss, reports the
-- load's start, loads the library's blocks, marks the library as the one
-- loading, which makes `jump` refuse, and returns the blocks, their prose
-- templates, and the prompt lines the templates start on, in order;
-- `end_load(finished)` takes that mark back and reports how the load
-- ended; `swap_prose(template, line)` installs a block's own lazy `prose`
-- over its template, which starts on `line`, and returns the read it
-- replaced; `restore_prose(saved)` puts that read back; `error_value`
-- builds the structured error table; and `ran_off` is the marker a block
-- called with it returns when it runs off its end, and never when it
-- executes a `return`.
--
-- `require` is Lua rather than an Engine function, so the blocks run
-- inside the calling block's coroutine and a block's suspending call is an
-- ordinary yield of that block. Each load and each block's `prose` end
-- through to-be-closed variables rather than a protected call, so a raised
-- value passes through untouched and the block guard still records the
-- raise point.
local resolve, begin_load, end_load, swap_prose, restore_prose, error_value, ran_off = ...

-- Captured at install, so author code that rebinds a global cannot move
-- them. The install comes after the Pack preludes. A prelude can set a
-- field of each library table it shares with the VM, `string`, `table`,
-- `math`, `utf8`, `tools`, `store`, and `json`, and no global of these
-- names, so the chunk takes no function of a library.
local error, setmetatable = error, setmetatable

-- Each library's saved value under its identity, or `LOADING` while its
-- blocks run. Keyed by identity, never by the path's text, so a library
-- loads once however its path is spaced. The mark is a function, which
-- `==` compares by identity with no metamethod, whatever the saved value
-- is: a table as the mark would run the `__eq` of a table that a library
-- returned.
local cache = {}
local function LOADING() end

-- The loads under way, outermost first, for the cycle message.
local loading = {}

local function raise(message)
  error(error_value(message), 0)
end

-- The cycle a require of `identity` closes, from that library's own load
-- through the innermost: `require cycle: /a -> /b -> /a`.
local function cycle(identity, path)
  local chain = ""
  local inside = false
  for index = 1, #loading do
    local entry = loading[index]
    if entry.identity == identity then inside = true end
    if inside then chain = chain .. entry.path .. " -> " end
  end
  return "require cycle: " .. chain .. path
end

-- Ends one load on every exit, errors and cancellation included. A load
-- that never finished takes its marker back out of the cache, so the next
-- require runs the library again.
local closing = {
  __close = function(entry)
    if loading[#loading] == entry then loading[#loading] = nil end
    if not entry.finished then cache[entry.identity] = nil end
    if entry.begun then end_load(entry.finished) end
  end,
}

-- Hands back the `prose` read a library block's swap replaced, on every
-- exit, errors included, so the caller's memo survives the load.
local restoring = {
  __close = function(scope) restore_prose(scope.saved) end,
}

-- A block that runs off its end lets the next block run. The first block
-- that executes a `return` ends the library with the first value it
-- returned, or with `true` when that is nil or the `return` gave no
-- value; a library whose blocks all run off their ends hands back `true`.
-- The marker is a light userdata, which `==` compares by identity with no
-- metamethod, whatever the returned value is. Each block reads its own
-- `prose` while it runs.
local function run(blocks, templates, lines)
  for index = 1, #blocks do
    local scope <close> =
      setmetatable({ saved = swap_prose(templates[index], lines[index]) }, restoring)
    local value = blocks[index](ran_off)
    if value ~= ran_off then
      if value == nil then return true end
      return value
    end
  end
  return true
end

local function require(path)
  local identity, library_path = resolve(path)
  local saved = cache[identity]
  if saved == LOADING then raise(cycle(identity, library_path)) end
  if saved ~= nil then return saved end
  local entry <close> = setmetatable(
    { identity = identity, path = library_path, begun = false, finished = false },
    closing
  )
  cache[identity] = LOADING
  loading[#loading + 1] = entry
  local blocks, templates, lines = begin_load(identity, entry)
  local value = run(blocks, templates, lines)
  cache[identity] = value
  entry.finished = true
  return value
end

return require
