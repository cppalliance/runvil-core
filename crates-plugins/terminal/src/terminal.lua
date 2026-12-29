local function invoke(tool, args, options)
    for key,value in pairs(options or {}) do
        assert(key ~= "cmd" and key ~= "chars" and key ~= "session_id", "pass the required arguments positionally")
        args[key] = value
    end
    return tools.call(tool, args)
end

terminal = {
    run=function(cmd, options)
        assert(not options or not (options.tty or options.yield_time_ms), "use terminal.start for interactive or yielding commands")
        return invoke("terminal/exec", {cmd=cmd}, options)
    end,
    start=function(cmd, options)
        return invoke("terminal/exec", {cmd=cmd, yield_time_ms=10000}, options)
    end,
    poll=function(id, options)
        return invoke("terminal/write_stdin", {session_id=id}, options)
    end,
    write=function(id, chars, options)
        assert(type(chars) == "string" and chars ~= "", "write needs input; use terminal.poll to wait")
        return invoke("terminal/write_stdin", {session_id=id, chars=chars}, options)
    end,
    shell=function() return tools.call("terminal/shell", {}) end
}
