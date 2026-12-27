//! The library-load reports: a first load's start and end, nothing for a
//! cached call, and a fresh pair on every retry after a failure.

use super::*;

/// The library-load reports alone, each as its kind and library.
fn library_loads(recorder: &Recorder) -> Vec<(String, String)> {
    recorder
        .observations()
        .into_iter()
        .filter_map(|(_, observation)| match observation {
            Observation::Library { kind, library } => Some((kind, library)),
            _ => None,
        })
        .collect()
}

/// The `(kind, library)` record of one library-load report.
fn load(kind: &str, library: &str) -> (String, String) {
    (format!("lua_library_load_{kind}"), library.to_owned())
}

#[test]
fn a_failed_template_transfer_ends_the_load_and_does_not_block_jump() {
    let recorder = Recorder::default();
    let mut big = library("big", "/big", &["return 'ok'"]);
    big.blocks = vec![big.blocks[0].clone(); 64];
    let vm = TestVm::new()
        .emitter(recorder.emitter())
        .with_libraries(vec![("/big", big)])
        .build();
    let lua = vm.lua();
    let load_big: mlua::Function = lua.load("return require '/big'").into_function().unwrap();
    let mut failed = false;
    let mut done = false;
    for room in (8192..256 * 1024).step_by(512) {
        lua.gc_collect().unwrap();
        let limit = lua.set_memory_limit(lua.used_memory() + room).unwrap();
        let outcome = load_big.call::<String>(());
        lua.set_memory_limit(limit).unwrap();
        let events = library_loads(&recorder);
        assert_eq!(
            events.len() % 2,
            0,
            "unfinished load with {room} bytes free: {outcome:?}"
        );
        if let Ok(text) = outcome {
            assert_eq!(text, "ok");
            done = true;
            break;
        }
        failed |= events.last() == Some(&load("failed", "/big"));
    }
    assert!(failed && done, "observe failure and a successful retry");
    let outcome = vm.start_block_coro(&program("jump '../after'"));
    assert!(
        matches!(
            outcome,
            Ok(CoroStep::Done(LuaBlockResult::Jump(ref path, _))) if path == "../after"
        ),
        "the failed load must leave no active depth, got {outcome:?}"
    );
}

#[test]
fn library_loads_report_start_and_outcome_on_first_load_and_retries_only() {
    let recorder = Recorder::default();
    let vm = TestVm::new()
        .emitter(recorder.emitter())
        .with_libraries(vec![
            ("/a", library("a", "/a", &["require '/b'"])),
            ("/b", library("b", "/b", &["return 'b'"])),
            ("/bad", library("bad", "/bad", &["error('fault')"])),
        ])
        .build();
    returned(
        &vm,
        "require '/a'\nrequire '/a'\nrequire '/b'\n\
         pcall(require, '/bad')\npcall(require, '/bad')",
    );
    assert_eq!(
        library_loads(&recorder),
        [
            load("started", "/a"),
            load("started", "/b"),
            load("succeeded", "/b"),
            load("succeeded", "/a"),
            load("started", "/bad"),
            load("failed", "/bad"),
            load("started", "/bad"),
            load("failed", "/bad"),
        ]
    );
}
