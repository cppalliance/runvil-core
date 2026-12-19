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
