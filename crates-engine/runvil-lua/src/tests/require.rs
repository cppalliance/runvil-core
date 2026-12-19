//! Runvil's `require`: library blocks run over the caller's globals and
//! in its coroutine, return values, caching by library identity, cycles,
//! retries after a failed load, the path passed to the resolver, the
//! `jump` refusal during a load, library prose, library errors, and the
//! library-load reports.

use super::*;

mod environment;
mod errors;
mod jump;
mod prose;
mod reports;

/// One resolver entry: the path as written, and the library it resolves
/// to.
type Entry = (&'static str, Library);

/// Every path the resolver was asked for so far, as written.
type Calls = Arc<Mutex<Vec<String>>>;

/// A library under `identity` whose blocks are `sources`, each compiled
/// at the location `library {path}` from prompt line 100, with empty
/// prose. The line keeps the chunk name `line 100` apart from the line 1
/// of the caller `program` builds.
fn library(identity: &str, path: &str, sources: &[&str]) -> Library {
    Library {
        key: LibraryKey::new(identity.to_owned()),
        path: path.to_owned(),
        blocks: sources
            .iter()
            .map(|source| LibraryBlock {
                program: LuaProgram::compile(
                    source,
                    "prompt",
                    &format!("library {path}"),
                    NonZeroU32::new(100).expect("100 is non-zero"),
                )
                .expect("library Lua must compile"),
                prose: String::new(),
                line: None,
            })
            .collect(),
    }
}

/// A resolver over fixed entries that records every path queried. A path
/// resolves to the entry written the same way; any other names no section.
fn test_resolver(
    entries: Arc<Vec<Entry>>,
    calls: &Calls,
) -> impl Fn(String) -> Result<(LibraryKey, String)> + Send + Sync + 'static {
    let calls = Arc::clone(calls);
    move |path: String| {
        calls
            .lock()
            .expect("the calls lock must not be poisoned")
            .push(path.clone());
        entries
            .iter()
            .find(|(written, _)| *written == path)
            .map(|(_, library)| (library.key.clone(), library.path.clone()))
            .ok_or_else(|| crate::make_lua_runtime_error(format!("section `{path}` not found")))
    }
}

/// A loader over fixed entries that records every library identity loaded.
fn test_loader(
    entries: Arc<Vec<Entry>>,
    loads: &Calls,
) -> impl Fn(&LibraryKey) -> Result<Library> + Send + Sync + 'static {
    let loads = Arc::clone(loads);
    move |key: &LibraryKey| {
        loads
            .lock()
            .expect("the loads lock must not be poisoned")
            .push(key.identity().to_owned());
        entries
            .iter()
            .find(|(_, library)| &library.key == key)
            .map(|(_, library)| library.clone())
            .ok_or_else(|| {
                crate::make_lua_runtime_error(format!("library `{}` not found", key.identity()))
            })
    }
}

/// A shim VM with `require` installed over `entries`, rendering library
/// prose verbatim.
#[track_caller]
fn library_vm(entries: Vec<Entry>) -> BuiltVm {
    TestVm::new().with_libraries(entries).build()
}

/// [`library_vm`] beside the log of its resolver calls.
#[track_caller]
fn require_vm(entries: Vec<Entry>, emitter: &Emitter) -> (BuiltVm, Calls) {
    require_vm_rendering(entries, |template, _, _| Ok(template.to_owned()), emitter)
}

/// [`require_vm`] with library prose rendered through `render`.
#[track_caller]
fn require_vm_rendering<P>(entries: Vec<Entry>, render: P, emitter: &Emitter) -> (BuiltVm, Calls)
where
    P: Fn(&str, Option<NonZeroU32>, ProseState<'_>) -> mlua::Result<String> + Send + Sync + 'static,
{
    let calls = Calls::default();
    let loads = Calls::default();
    let entries = Arc::new(entries);
    let resolve = test_resolver(Arc::clone(&entries), &calls);
    let load = test_loader(entries, &loads);
    let vm = TestVm::new().shims().build();
    vm.install_require(resolve, load, render, emitter, TEST_SECTION)
        .expect("require must install");
    (vm, calls)
}

/// Runs `source` as a block coroutine to its end and returns the text it
/// returned, `None` for a block that ran off its end or returned no text.
fn returned(vm: &SectionVm, source: &str) -> Option<String> {
    match vm.start_block_coro(&program(source)) {
        Ok(CoroStep::Done(LuaBlockResult::RanOff)) => None,
        Ok(CoroStep::Done(LuaBlockResult::Returned(value))) => value,
        other => panic!("the block must end without a jump or a failure, got {other:?}"),
    }
}

/// Runs `source` as a block coroutine and returns its failure's display.
fn failure(vm: &SectionVm, source: &str) -> String {
    match vm.start_block_coro(&program(source)) {
        Err(error) => error.to_string(),
        other => panic!("the block must fail, got {other:?}"),
    }
}

#[test]
fn require_hands_back_the_first_returned_value_and_stops_later_blocks() {
    let vm = library_vm(vec![
        (
            "/table",
            library("t", "/table", &["return { name = 'tbl' }"]),
        ),
        (
            "/function",
            library("f", "/function", &["return function() return 'fn' end"]),
        ),
        ("/string", library("s", "/string", &["return 'text'"])),
        ("/false", library("n", "/false", &["return false"])),
        (
            "/later",
            library(
                "later",
                "/later",
                &[
                    "first = 'ran'",
                    "second = first .. ' then second'",
                    "return second .. ' then third'",
                ],
            ),
        ),
        (
            "/silent",
            library("silent", "/silent", &["quiet = 1", "quiet = quiet + 1"]),
        ),
        (
            "/early_fn",
            library(
                "early_fn",
                "/early_fn",
                &[
                    "local function early() return end\nearly()\nreached_fn = 'first'",
                    "return reached_fn .. ' then second'",
                ],
            ),
        ),
        (
            "/stop",
            library(
                "stop",
                "/stop",
                &[
                    "reached = 'first'",
                    "reached = 'second'\nreturn 'value of second'",
                    "reached = 'third'\nerror('the third block must not run')",
                ],
            ),
        ),
    ]);
    let value = returned(
        &vm,
        "local t = require '/table'\n\
         local f = require '/function'\n\
         return table.concat({\n\
           type(t) .. ':' .. t.name, f(), require '/string', tostring(require '/false'),\n\
           require '/later', tostring(require '/silent'), quiet, require '/early_fn',\n\
           require '/stop', reached,\n\
         }, '|')",
    );
    assert_eq!(
        value.as_deref(),
        Some(
            "table:tbl|fn|text|false|ran then second then third|true|2|first then second|\
             value of second|second"
        )
    );
}

#[test]
fn a_return_with_no_value_ends_the_load_with_true() {
    for ending in [
        "return nil",
        "return",
        "do return end",
        "if reached then return end",
        "local function nothing() end\nreturn nothing()",
        "return nil, 'a second value is dropped'",
    ] {
        let vm = library_vm(vec![(
            "/a",
            library(
                "a",
                "/a",
                &[
                    "reached = 'first'",
                    ending,
                    "reached = 'third'\nerror('the third block must not run')",
                ],
            ),
        )]);
        let value = returned(
            &vm,
            "local value = require '/a'\nreturn tostring(value) .. '|' .. reached",
        );
        assert_eq!(value.as_deref(), Some("true|first"), "{ending:?}");
    }
}

#[test]
fn library_globals_reach_the_caller_and_its_locals_stay_inside() {
    let vm = library_vm(vec![(
        "/a",
        library("a", "/a", &["local hidden = 'local'\nexported = 'global'"]),
    )]);
    let value = returned(
        &vm,
        "require '/a'\nreturn exported .. ':' .. tostring(hidden)",
    );
    assert_eq!(value.as_deref(), Some("global:nil"));
}

#[test]
fn cached_loads_return_saved_values_without_rerunning_across_paths_and_callers() {
    let counted = || {
        library(
            "a",
            "/a",
            &["loads = (loads or 0) + 1\nreturn { count = loads }"],
        )
    };
    let vm = library_vm(vec![
        ("/a", counted()),
        (" / a ", counted()),
        ("/b", library("b", "/b", &["return (require '/a').count"])),
        (
            "/nil_ret",
            library(
                "nil_ret",
                "/nil_ret",
                &["n_loads = (n_loads or 0) + 1\nreturn nil"],
            ),
        ),
        (
            "/false_ret",
            library(
                "false_ret",
                "/false_ret",
                &["f_loads = (f_loads or 0) + 1\nreturn false"],
            ),
        ),
        (
            "/a/helpers",
            library("a/helpers", "/a/helpers", &["return 'helper of a'"]),
        ),
        (
            "/b/helpers",
            library("b/helpers", "/b/helpers", &["return 'helper of b'"]),
        ),
    ]);
    let value = returned(
        &vm,
        "local first, second = require '/a', require ' / a '\n\
         local from_b = require '/b'\n\
         local n1, n2 = require '/nil_ret', require '/nil_ret'\n\
         local f1, f2 = require '/false_ret', require '/false_ret'\n\
         return table.concat({\n\
           tostring(first == second), loads, from_b,\n\
           tostring(n1) .. ':' .. tostring(n2) .. ':' .. n_loads,\n\
           tostring(f1) .. ':' .. tostring(f2) .. ':' .. f_loads,\n\
           (require '/a/helpers') .. '+' .. (require '/b/helpers'),\n\
         }, '|')",
    );
    assert_eq!(
        value.as_deref(),
        Some("true|1|1|true:true:1|false:false:1|helper of a+helper of b")
    );
}

#[test]
fn a_saved_table_with_an_eq_comes_back_and_its_eq_does_not_run() {
    let vm = library_vm(vec![(
        "/a",
        library(
            "a",
            "/a",
            &["loads = (loads or 0) + 1\n\
               return setmetatable({ count = loads }, { __eq = function()\n\
                 compared = (compared or 0) + 1\n\
                 return true\n\
               end })"],
        ),
    )]);
    let value = returned(
        &vm,
        "local first = require '/a'\n\
         local second = require '/a'\n\
         return first.count .. ':' .. second.count .. ':' .. loads .. ':' .. tostring(compared)",
    );
    assert_eq!(value.as_deref(), Some("1:1:1:nil"));
}

#[test]
fn direct_and_mutual_require_cycles_raise_naming_sections_in_order() {
    let vm = library_vm(vec![
        ("/a", library("a", "/a", &["require '/b'"])),
        ("/b", library("b", "/b", &["require '/a'"])),
        ("/Main", library("main", "/Main", &["require '/Main'"])),
    ]);
    let two = failure(&vm, "require '/a'");
    assert!(
        two.contains("require cycle: /a -> /b -> /a"),
        "the cycle must name both sections in order, got {two}"
    );
    let self_cycle = failure(&vm, "require '/Main'");
    assert!(
        self_cycle.contains("require cycle: /Main -> /Main"),
        "a self-require must close a cycle of one, got {self_cycle}"
    );
}

#[test]
fn a_failed_load_stays_out_of_the_cache_and_keeps_the_library_position() {
    let vm = library_vm(vec![
        (
            "/a",
            library(
                "a",
                "/a",
                &[
                    "runs = (runs or 0) + 1\npartial = 'kept'\nif broken then error('library fault') end\nreturn 'loaded'",
                ],
            ),
        ),
        (
            "/boom",
            library("boom", "/boom", &["\nerror('library fault')"]),
        ),
    ]);
    let value = returned(
        &vm,
        "broken = true\n\
         local ok, err = pcall(require, '/a')\n\
         local kept = partial\n\
         broken = false\n\
         return tostring(ok) .. '|' .. tostring(err) .. '|' .. kept .. '|' .. (require '/a') \
           .. '|' .. runs",
    );
    assert_eq!(
        value.as_deref(),
        Some("false|[string \"line 100\"]:3: library fault|kept|loaded|2")
    );
    let vm = library_vm(vec![(
        "/boom",
        library("boom", "/boom", &["\nerror('library fault')"]),
    )]);
    let error = failure(&vm, "require '/boom'");
    assert!(
        error.contains("library /boom:101: library fault"),
        "the raise must still name the library block, got {error}"
    );
}

#[test]
fn the_resolver_gets_each_path_as_written_during_a_load_and_after_it() {
    let (vm, calls) = require_vm(
        vec![
            (
                "/a",
                library(
                    "a",
                    "/a",
                    &["require '/a/helpers'\nfunction later() return require ' /a/late ' end"],
                ),
            ),
            (
                "/a/helpers",
                library("a/helpers", "/a/helpers", &["return 'h'"]),
            ),
            (" /a/late ", library("late", "/a/late", &["return 'l'"])),
        ],
        &null_emitter(),
    );
    assert_eq!(
        returned(&vm, "require '/a'\nreturn later()").as_deref(),
        Some("l")
    );
    assert_eq!(
        *calls.lock().expect("the calls lock must not be poisoned"),
        ["/a", "/a/helpers", " /a/late "]
    );
}

#[test]
fn a_path_that_is_not_a_string_raises_without_reaching_the_resolver() {
    let (vm, calls) = require_vm(Vec::new(), &null_emitter());
    let value = returned(
        &vm,
        "local ok, err = pcall(require, 42)\n\
         return tostring(ok) .. '|' .. tostring(err)",
    )
    .expect("the block must return its text");
    assert!(
        value.starts_with("false|")
            && value.contains("require takes a section path such as '/helpers', got integer"),
        "a number must raise the path-type error, got {value}"
    );
    assert!(
        calls
            .lock()
            .expect("the calls lock must not be poisoned")
            .is_empty(),
        "a number must never reach the resolver"
    );
}

#[test]
fn a_path_that_is_not_utf8_raises_without_reaching_the_resolver() {
    let (vm, calls) = require_vm(Vec::new(), &null_emitter());
    assert_eq!(
        returned(
            &vm,
            "local ok, err = pcall(require, 'a\\xff')\n\
             return tostring(ok) .. '|' .. tostring(err)",
        )
        .expect("the block must return its text"),
        "false|prompt:1: require path must be a valid UTF-8 string. The Lua code failed at \
         runtime. Fix the code at this location."
    );
    assert!(
        calls
            .lock()
            .expect("the calls lock must not be poisoned")
            .is_empty(),
        "such a path must never reach the resolver"
    );
}

#[test]
fn a_suspending_library_call_yields_from_the_callers_coroutine() {
    let vm = library_vm(vec![(
        "/a",
        library("a", "/a", &["answer = call('../worker', 'job')"]),
    )]);
    let block = program("require '/a'\nreturn answer");
    let CoroStep::Yielded(thread, values) = vm.start_block_coro(&block).expect("the block starts")
    else {
        panic!("the library's call must suspend the caller's block");
    };
    match vm.request_from_yield(&values) {
        YieldParse::Request(Request::Call { target, args, .. }) => {
            assert_eq!(target, "../worker");
            assert_eq!(args, Some(json!("job")));
        }
        other => panic!("expected a call request, got {other:?}"),
    }
    let step = vm
        .resume_block_coro(&block, &thread, (true, "worker said hi"))
        .expect("resuming finishes the load");
    assert!(
        matches!(step, CoroStep::Done(LuaBlockResult::Returned(Some(ref text))) if text == "worker said hi"),
        "the load must finish and the block return, got {step:?}"
    );
}

#[test]
fn cached_require_calls_load_only_once_while_resolving_each_path() {
    let calls = Calls::default();
    let loads = Calls::default();
    let lib = library("lib", "/lib", &["return { ok = true }"]);
    let entries = Arc::new(vec![("/lib", lib.clone()), (" / lib ", lib)]);
    let resolve = test_resolver(Arc::clone(&entries), &calls);
    let load = test_loader(entries, &loads);
    let vm = TestVm::new().shims().build();
    vm.install_require(
        resolve,
        load,
        |template, _, _| Ok(template.to_owned()),
        &null_emitter(),
        TEST_SECTION,
    )
    .expect("require must install");
    let same = returned(
        &vm,
        "local a = require '/lib'\n\
         local b = require ' / lib '\n\
         local c = require '/lib'\n\
         return tostring(a == b and b == c and a.ok)",
    );
    assert_eq!(same.as_deref(), Some("true"));
    assert_eq!(
        *calls.lock().expect("the calls lock must not be poisoned"),
        ["/lib", " / lib ", "/lib"],
        "resolve runs for each require call"
    );
    assert_eq!(
        *loads.lock().expect("the loads lock must not be poisoned"),
        ["lib"],
        "load runs only once on the initial cache miss"
    );
}
