-- Keep the body private to the script. Only successful, complete reads replace a file.
local function fetch_to_store(path, url)
    assert(type(path) == "string" and path ~= "", "expected a store path")
    local page = tools.call("web/fetch", {url=url, full=true})
    local final, cut, extraction, rest = page:match(
        "^url: ([^\n]+)\ntruncated: (%a+)\nextraction: ([^\n]+)\n(.*)$")
    if not final then return nil, page:sub(1, 512) end
    local title, body = rest:match("^title: ([^\n]+)\n\n(.*)$")
    if not title then
        body = rest:match("^\n(.*)$")
    end
    if not body then return nil, page:sub(1, 512) end
    if cut ~= "false" then return nil, "Incomplete fetch" end
    if not body:find("%S") then return nil, "Empty article" end
    local mode = extraction:match("^([^,]+)") or extraction
    store.write(path, body)
    return {path=path, url=final, extraction=mode, title=title, characters=utf8.len(body), bytes=#body}
end

web = {fetch_to_store=fetch_to_store}
