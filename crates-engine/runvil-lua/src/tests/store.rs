//! The `store` table as a block calls it: each operation's result, the
//! line bounds of `read` and `read_numbered`, the store failure an
//! operation the block does not catch ends it with, and writes seen in
//! the store the block driver answers in.

use super::*;

#[test]
fn a_chunk_that_does_not_compile_is_an_error_not_a_panic() {
    run("local =", &json!({})).expect_err("malformed Lua must come back as a failure");
}

#[test]
fn store_write_append_str_replace_exists_and_delete() {
    let vm = TestVm::new().shims().build();
    for (source, want) in [
        ("return tostring(store.exists('missing.txt'))", "false"),
        (
            "store.write('a.txt', 'first\\nsecond')\n\
             return tostring(store.exists('a.txt')) .. '|' .. store.read_numbered('a.txt')",
            "true|1| first\n2| second",
        ),
        (
            "store.append('log.txt', 'one\\n')\n\
             store.append('log.txt', 'two')\n\
             return store.read_numbered('log.txt')",
            "1| one\n2| two",
        ),
        (
            "store.write('a.txt', 'the quick brown fox')\n\
             store.str_replace('a.txt', 'quick', 'slow')\n\
             return store.read_numbered('a.txt')",
            "1| the slow brown fox",
        ),
        (
            "store.delete('a.txt')\nreturn tostring(store.exists('a.txt'))",
            "false",
        ),
    ] {
        assert_eq!(
            drive_scalar(&vm, source).unwrap().as_deref(),
            Some(want),
            "{source}"
        );
    }
    vm.assert_block_raises(&[(
        "return store.read('a.txt')",
        ErrorCode::NotFound,
        "file not found in store: a.txt",
    )]);
}

#[test]
fn store_read_and_read_numbered_slice_lines_and_pad_numbers_symmetrically() {
    let vm = TestVm::new().shims().build();
    let store = store_view(&vm.access);
    for (seed, bounds, plain_want, numbered_want) in [
        ("first\nsecond", "", "first\nsecond", "1| first\n2| second"),
        ("one\ntwo\nthree", ", 2", "two\nthree", "2| two\n3| three"),
        ("one\ntwo\nthree", ", 2, 2", "two", "2| two"),
        (
            "one\ntwo\nthree",
            ", 2.0, 3.0",
            "two\nthree",
            "2| two\n3| three",
        ),
        (
            "one\ntwo\nthree",
            ", 2, 99",
            "two\nthree",
            "2| two\n3| three",
        ),
        ("one\ntwo\nthree", ", 99", "", ""),
        ("one\ntwo\nthree", ", 99, 150", "", ""),
        (
            "one\r\ntwo\r\nthree\r\n",
            ", 2, 3",
            "two\r\nthree",
            "2| two\n3| three",
        ),
    ] {
        store
            .write("a.txt", seed.as_bytes())
            .expect("the memory store can seed a file");
        let plain = drive_scalar(&vm, &format!("return store.read('a.txt'{bounds})"))
            .expect("store.read runs");
        assert_eq!(plain.as_deref(), Some(plain_want), "read({bounds})");
        let numbered = drive_scalar(&vm, &format!("return store.read_numbered('a.txt'{bounds})"))
            .expect("store.read_numbered runs");
        assert_eq!(
            numbered.as_deref(),
            Some(numbered_want),
            "read_numbered({bounds})"
        );
    }

    let mut thousand = String::new();
    for n in 1..=1000 {
        use std::fmt::Write as _;
        let _ = writeln!(thousand, "line{n}");
    }
    store
        .write("a.txt", thousand.as_bytes())
        .expect("the memory store can seed a 1000-line file");
    for (bounds, plain_want, numbered_want) in [
        (", 84, 85", "line84\nline85", "84| line84\n85| line85"),
        (", 98, 99", "line98\nline99", "98| line98\n99| line99"),
        (", 99, 100", "line99\nline100", " 99| line99\n100| line100"),
        (
            ", 998, 999",
            "line998\nline999",
            "998| line998\n999| line999",
        ),
        (
            ", 999, 1000",
            "line999\nline1000",
            " 999| line999\n1000| line1000",
        ),
    ] {
        let plain = drive_scalar(&vm, &format!("return store.read('a.txt'{bounds})"))
            .expect("store.read runs");
        assert_eq!(plain.as_deref(), Some(plain_want), "read({bounds})");
        let numbered = drive_scalar(&vm, &format!("return store.read_numbered('a.txt'{bounds})"))
            .expect("store.read_numbered runs");
        assert_eq!(
            numbered.as_deref(),
            Some(numbered_want),
            "read_numbered({bounds})"
        );
    }
}

#[test]
fn store_read_and_read_numbered_refuse_invalid_ranges_and_bounds_symmetrically() {
    let vm = TestVm::new().shims().build();
    store_view(&vm.access)
        .write("a.txt", b"one\ntwo\nthree")
        .expect("the memory store can seed a file");
    for op in ["store.read", "store.read_numbered"] {
        for (bounds, code, expected) in [
            (
                ", 0",
                ErrorCode::InvalidRange,
                "invalid line range for a.txt: start must be at least 1",
            ),
            (
                ", -1",
                ErrorCode::InvalidRange,
                "invalid line range for a.txt: start must be at least 1",
            ),
            (
                ", 1, 0",
                ErrorCode::InvalidRange,
                "invalid line range for a.txt: end must not be before start",
            ),
            (
                ", 3, 2",
                ErrorCode::InvalidRange,
                "invalid line range for a.txt: end must not be before start",
            ),
            (
                ", nil, 1",
                ErrorCode::InvalidRange,
                "invalid line range for a.txt: start is required when end is given",
            ),
            (
                ", 1.5",
                ErrorCode::LuaRuntime,
                "start must be an integer, got number",
            ),
            (
                ", 1, 2.5",
                ErrorCode::LuaRuntime,
                "end must be an integer, got number",
            ),
            (
                ", '2'",
                ErrorCode::LuaRuntime,
                "start must be an integer, got string",
            ),
            (
                ", math.huge",
                ErrorCode::LuaRuntime,
                "start must be an integer, got number",
            ),
        ] {
            vm.assert_block_raises(&[(&format!("return {op}('a.txt'{bounds})"), code, expected)]);
        }
    }
}

#[test]
fn store_glob_returns_a_sorted_array() {
    let out = run(
            "store.write('src/b.rs', '')\nstore.write('src/a.rs', '')\nlocal g = store.glob('src/*.rs')\nreturn g[1] .. ',' .. g[2]",
            &json!({}),
        )
        .unwrap();
    assert_eq!(out.returned.as_deref(), Some("src/a.rs,src/b.rs"));
}

#[test]
fn a_directory_glob_on_an_empty_store_returns_an_empty_array() {
    // The store's root is not a stored path, so no pattern returns it.
    let out = run(
        "local before = #store.glob('*/')\nstore.write('dir/a.txt', '')\nlocal g = store.glob('*/')\nreturn before .. ',' .. #g .. ',' .. g[1]",
        &json!({}),
    )
    .unwrap();
    assert_eq!(out.returned.as_deref(), Some("0,1,dir"));
}

#[test]
fn an_uncaught_store_failure_ends_the_block_as_that_store_failure() {
    // An ambiguous `str_replace` anchor is a `VfsError::Anchor`: the block
    // that does not catch it ends with the store failure itself, under its
    // own code and the model-facing message, on the line of the call.
    let err = run(
        "store.write('a.txt', 'na na na')\nstore.str_replace('a.txt', 'na', 'la')",
        &json!({}),
    )
    .expect_err("an ambiguous anchor must raise");
    assert_eq!(
        (err.code, err.message.as_str()),
        (
            ErrorCode::Anchor,
            "anchor \"na\" occurs 3 times in a.txt, expected exactly one; \
             include more surrounding text so it matches once",
        ),
    );
    let call_line = NonZeroU32::new(2).expect("2 is non-zero");
    assert_eq!(
        err.at,
        Some(runvil_engine_types::error::SourceLoc::line(
            "prompt", call_line
        )),
        "the failure is placed on the line of the store call"
    );
}

#[test]
fn store_writes_are_visible_in_the_shared_store() {
    // The block driver performs the write in the test's store, so a write
    // from Lua reads back through a view of that store under the same
    // access once the block ends.
    let access = fresh_access();
    let store = store_view(&access);
    run_with("store.write('shared.txt', 'from lua')", &access).unwrap();
    assert_eq!(
        store
            .read_string("shared.txt")
            .expect("the file the chunk wrote reads back"),
        "from lua",
        "a Lua write must land in the shared store"
    );
}
