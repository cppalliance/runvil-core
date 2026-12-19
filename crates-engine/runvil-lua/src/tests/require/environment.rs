//! A library's blocks load with the library's environment.
//!
//! Two things hold. A library's code sees the VM's globals exactly as a
//! section's own block does, through the `_G` guard: plain globals both
//! ways, `args`, `messages`, `prose`, and a metatable the author set on
//! `_G`. And the suspending calls and the prompt reads that a library's
//! code makes say which library made them, while the library loads and
//! from a function called after the load, a tail call included.

use super::*;

/// The one library most cases load: `/kit`, under the identity `kit`.
fn kit(sources: &[&str]) -> Vec<Entry> {
    vec![("/kit", library("kit", "/kit", sources))]
}

/// Runs `source` as a block to its first yield and returns the request.
#[track_caller]
fn first_request(vm: &SectionVm, source: &str) -> Request {
    let step = vm
        .start_block_coro(&program(source))
        .expect("the block starts");
    let CoroStep::Yielded(_, values) = step else {
        panic!("the block must suspend on a request, got {step:?}");
    };
    match vm.request_from_yield(&values) {
        YieldParse::Request(request) => request,
        other => panic!("the yield must be a request, got {other:?}"),
    }
}

/// The target of a `call` or `spawn` request and the identity of the
/// library whose code made it.
#[track_caller]
fn origin(request: &Request) -> (String, Option<String>) {
    match request {
        Request::Call { target, from, .. } | Request::Spawn { target, from, .. } => (
            target.clone(),
            from.as_ref().map(|key| key.identity().to_owned()),
        ),
        other => panic!("expected a call or a spawn, got {other:?}"),
    }
}

/// `(target, Some(identity))`.
fn from(target: &str, identity: &str) -> (String, Option<String>) {
    (target.to_owned(), Some(identity.to_owned()))
}

// ---------------------------------------------------------------- globals

#[test]
fn library_code_reads_and_writes_the_callers_globals_for_every_later_block() {
    let vm = library_vm(kit(&["at_load = seen\nfunction now() return seen end\n\
         function greet(name) return 'hello ' .. name end\ncount = 1\n\
         function bump() count = count + 1 end"]));
    assert_eq!(
        returned(
            &vm,
            "seen = 'first'\nrequire '/kit'\nseen = 'second'\n\
             bump()\ncount = count + 10\nbump()\n\
             return at_load .. '|' .. now() .. '|' .. greet('a') .. count"
        )
        .as_deref(),
        Some("first|second|hello a13")
    );
    assert_eq!(
        returned(&vm, "bump()\nreturn greet('b') .. count").as_deref(),
        Some("hello b14"),
        "a later block of the same VM sees the library's globals and its functions' writes"
    );
}

#[test]
fn library_code_reaches_every_engine_global_it_does_not_bind() {
    let vm = library_vm(kit(&["function kinds()\n\
               local names = { 'args', 'json', 'log', 'models', 'store', 'sys', 'tools', 'var',\n\
                 'untrusted', 'jump', 'require', 'pcall', 'string', 'table', 'math' }\n\
               local missing = {}\n\
               for _, name in ipairs(names) do\n\
                 if _ENV[name] == nil then missing[#missing + 1] = name end\n\
                 if _ENV[name] ~= _G[name] then missing[#missing + 1] = name .. ' differs' end\n\
               end\n\
               return table.concat(missing, ',')\n\
             end"]));
    let value = returned(&vm, "require '/kit'\nreturn kinds()");
    assert_eq!(
        value.as_deref(),
        Some(""),
        "every other global is the VM's own, read through the environment"
    );
}

#[test]
fn library_code_reads_args_and_messages_and_cannot_assign_args_messages_or_prose() {
    let args = json!({ "topic": "x" });
    let vm = TestVm::new()
        .args(&args)
        .with_libraries(kit(&["topic_at_load = args.topic\n\
             function assign_args() args = { topic = 'y' } end\n\
             function assign_messages() messages = {} end\n\
             function assign_prose() prose = 'mine' end\n\
             function same_messages() return messages == _G.messages end\n\
             function add_message() messages:user('from the library') return #messages end"]))
        .build();
    vm.exec("require '/kit'");
    vm.assert_values(&[
        ("topic_at_load", r#""x""#),
        ("args.topic", r#""x""#),
        ("same_messages()", "true"),
        ("add_message()", "1"),
        ("#messages", "1"),
    ]);
    vm.assert_raises(&[
        (
            "assign_args()",
            &format!("prompt:101: {}", crate::globals::ARGS_ASSIGNMENT_REFUSAL),
        ),
        (
            "assign_messages()",
            &format!("prompt:102: {}", crate::messages::ASSIGNMENT_REFUSAL),
        ),
        (
            "assign_prose()",
            &format!("prompt:103: {}", crate::prose::ASSIGNMENT_REFUSAL),
        ),
    ]);
}

#[test]
fn the_authors_globals_metatable_and_library_metatable_apply_in_library_code() {
    let vm = library_vm(kit(&["function touch()\n  return undefined_here\nend\n\
         function define() fresh = 1 end"]));
    let value = returned(
        &vm,
        "require '/kit'\n\
         setmetatable(_G, { __index = function(_, key) error('undefined global ' .. key, 2) end })\n\
         local ok, err = pcall(touch)\n\
         local seen\n\
         setmetatable(_G, { __newindex = function(t, key, value)\n\
           seen = key .. '=' .. tostring(value) .. ' on _G: ' .. tostring(t == _G)\n\
         end })\n\
         define()\n\
         return tostring(ok) .. '|' .. tostring(err) .. '|' .. seen .. '|' .. tostring(fresh)",
    );
    assert_eq!(
        value.as_deref(),
        Some(
            "false|[string \"line 100\"]:2: undefined global undefined_here|fresh=1 on _G: true|nil"
        )
    );

    let vm = library_vm(kit(&[
        "setmetatable(_G, { __index = function(_, key) return 'default:' .. key end })",
    ]));
    assert_eq!(
        returned(
            &vm,
            "require '/kit'\nreturn tostring(anything_unset) .. '|' .. type(getmetatable(_G))"
        )
        .as_deref(),
        Some("default:anything_unset|table")
    );
}

#[test]
fn a_librarys_environment_is_not_the_globals_table_and_its_metatable_is_closed() {
    let vm = library_vm(kit(&["env_is_g = (_ENV == _G)\n\
         meta = getmetatable(_ENV)\n\
         set_ok, set_err = pcall(setmetatable, _ENV, {})"]));
    let value = returned(
        &vm,
        "require '/kit'\n\
         return tostring(_ENV == _G) .. '|' .. tostring(env_is_g) .. '|' .. tostring(meta) \
           .. '|' .. tostring(set_ok) .. '|' .. tostring(set_err)",
    )
    .expect("the block returns its text");
    assert!(
        value.starts_with("true|false|a library's environment is guarded|false|")
            && value.contains("cannot change a protected metatable"),
        "{value}"
    );
}

#[test]
fn the_three_bound_names_are_the_librarys_own_and_unaffected_by_caller_rebinding() {
    let vm = library_vm(kit(&[
        "lib_call, lib_tasks, lib_prompt = call, tasks, prompt\n\
         function drop() call = nil end\n\
         function which() return lib_call == wrapper end",
    ]));
    let value = returned(
        &vm,
        "require '/kit'\nlocal mine = call\ndrop()\nwrapper = function() end\ncall = wrapper\n\
         return table.concat({\n\
           tostring(lib_call ~= mine), tostring(call == wrapper), tostring(which()),\n\
           tostring(lib_tasks ~= tasks), tostring(lib_tasks.spawn ~= tasks.spawn),\n\
           tostring(lib_tasks.fanout ~= tasks.fanout), tostring(lib_tasks.join == tasks.join),\n\
           tostring(lib_prompt ~= prompt), tostring(lib_prompt.section ~= prompt.section),\n\
         }, ',')",
    );
    assert_eq!(
        value.as_deref(),
        Some("true,true,false,true,true,true,true,true,true")
    );
}

// ------------------------------------------------------- what a yield says

#[test]
fn calls_from_sections_and_libraries_report_their_lexical_origin() {
    for (lib_source, caller_source, expected) in [
        (
            "return true",
            "require '/kit'\nreturn call('x')",
            ("x".to_owned(), None),
        ),
        (
            "function each(f) local value = f() return value end",
            "require '/kit'\nreturn each(function() return call('mine') end)",
            ("mine".to_owned(), None),
        ),
        ("answer = call('x')", "require '/kit'", from("x", "kit")),
        (
            "function later() local value = call('x') return value end",
            "require '/kit'\nreturn later()",
            from("x", "kit"),
        ),
        (
            "function later() return call('x') end",
            "require '/kit'\nreturn later()",
            from("x", "kit"),
        ),
        (
            "local go = call\nfunction later() return go('x') end",
            "require '/kit'\nreturn later()",
            from("x", "kit"),
        ),
        (
            "function later() local ok, value = pcall(call, 'x') return value end",
            "require '/kit'\nreturn later()",
            from("x", "kit"),
        ),
        (
            "return { call = call }",
            "local kit = require '/kit'\nreturn kit.call('x')",
            from("x", "kit"),
        ),
        (
            "function run(name) return call(name) end",
            "require '/kit'\nreturn run('mine')",
            from("mine", "kit"),
        ),
    ] {
        let vm = library_vm(kit(&[lib_source]));
        let request = first_request(&vm, caller_source);
        assert_eq!(origin(&request), expected, "{lib_source} | {caller_source}");
    }
}

#[test]
fn a_library_fanout_and_spawn_name_the_library_in_every_spawn() {
    let vm = library_vm(kit(&[
        "function run(items) return tasks.fanout('Worker', items) end",
    ]));
    let request = first_request(&vm, "require '/kit'\nreturn run({ 'a', 'b' })");
    assert_eq!(origin(&request), from("Worker", "kit"));
    assert!(
        matches!(&request, Request::Spawn { item: Some(item), index: Some(1), .. } if item == "a"),
        "the first arm's spawn carries its item and index as before, got {request:?}"
    );

    let vm = library_vm(kit(&[
        "function start() return tasks.spawn('Worker', { item = 'x' }) end",
    ]));
    let request = first_request(&vm, "require '/kit'\nreturn start()");
    assert_eq!(origin(&request), from("Worker", "kit"));

    let vm = library_vm(kit(&["return true"]));
    let request = first_request(
        &vm,
        "require '/kit'\nreturn tasks.fanout('Worker', { 'a' })",
    );
    assert_eq!(
        origin(&request),
        ("Worker".to_owned(), None),
        "the section's own fanout names no library"
    );
}

#[test]
fn each_library_names_itself_when_one_library_requires_another() {
    let entries = || {
        vec![
            (
                "/a",
                library(
                    "a",
                    "/a",
                    &[
                        "local b = require '/b'\nvia_b = b.go\nfunction via_a() return call('x') end",
                    ],
                ),
            ),
            (
                "/b",
                library(
                    "b",
                    "/b",
                    &["return { go = function() return call('x') end }"],
                ),
            ),
        ]
    };
    let vm = library_vm(entries());
    assert_eq!(
        origin(&first_request(&vm, "require '/a'\nreturn via_a()")),
        from("x", "a")
    );
    let vm = library_vm(entries());
    assert_eq!(
        origin(&first_request(&vm, "require '/a'\nreturn via_b()")),
        from("x", "b"),
        "a function keeps the environment of the library it was written in"
    );
}

#[test]
fn a_library_call_still_suspends_and_resumes_the_callers_block() {
    let vm = library_vm(kit(&[
        "function ask() return 'kit got ' .. call('worker', 'job') end",
    ]));
    let block = program("require '/kit'\nreturn ask()");
    let CoroStep::Yielded(thread, values) = vm.start_block_coro(&block).expect("the block starts")
    else {
        panic!("the library function's call must suspend the caller's block");
    };
    assert!(matches!(
        vm.request_from_yield(&values),
        YieldParse::Request(Request::Call { ref args, .. }) if *args == Some(json!("job"))
    ));
    let step = vm
        .resume_block_coro(&block, &thread, (true, "hi"))
        .expect("resuming finishes the block");
    assert!(
        matches!(step, CoroStep::Done(LuaBlockResult::Returned(Some(ref text))) if text == "kit got hi"),
        "the answer resumes inside the library function, got {step:?}"
    );
}

// ------------------------------------------------------------ prompt reads

/// Every read so far: the path as written, and the identity of the
/// library whose code made the read.
type Reads = Arc<Mutex<Vec<(String, Option<String>)>>>;

#[test]
fn a_prompt_read_says_which_library_made_it() {
    let reads = Reads::default();
    let log = Arc::clone(&reads);
    let vm = TestVm::new()
        .reading(move |path, from| {
            let from = from.map(|key| key.identity().to_owned());
            let reader = from.as_deref().unwrap_or("the section");
            let found = if path == "Missing" {
                SectionRead::Missing(crate::make_lua_runtime_error(format!(
                    "no `{path}` for {reader}"
                )))
            } else {
                let markdown = format!("{path} for {reader}");
                SectionRead::Found(SectionText::new(
                    Arc::from(markdown.as_str()),
                    0..markdown.len(),
                    NonZeroU32::MIN,
                ))
            };
            log.lock()
                .expect("the reads lock must not be poisoned")
                .push((path, from));
            found
        })
        .with_libraries(kit(&[
            "at_load = prompt.section('T')\n\
             function later() return prompt.section_or('T') .. '+' .. prompt.section('L', 'prose').text end\n\
             function users() return _G.prompt.section('T') end\n\
             function miss() return select(2, pcall(prompt.section, 'Missing')) end\n\
             function users_miss() return select(2, pcall(_G.prompt.section, 'Missing')) end",
        ]))
        .build();
    let value = returned(
        &vm,
        "local own = prompt.section('T')\nrequire '/kit'\n\
         return own .. '|' .. at_load .. '|' .. later() .. '|' .. users()",
    );
    assert_eq!(
        value.as_deref(),
        Some("T for the section|T for kit|T for kit+L for kit|T for the section")
    );
    assert_eq!(
        *reads.lock().expect("the reads lock must not be poisoned"),
        [
            ("T".to_owned(), None),
            ("T".to_owned(), Some("kit".to_owned())),
            ("T".to_owned(), Some("kit".to_owned())),
            ("L".to_owned(), Some("kit".to_owned())),
            ("T".to_owned(), None),
        ],
        "the section's own read and a read through _G.prompt name no library"
    );
    let misses = returned(
        &vm,
        "return tostring(miss()) .. '|' .. tostring(users_miss())",
    )
    .expect("the block returns its text");
    assert!(
        misses.contains("no `Missing` for kit") && misses.contains("no `Missing` for the section"),
        "a miss in a library's code is the library's, and one through _G is the section's, got \
         {misses}"
    );
}
