//! Tests for the load boundary: the `RvHost` table, what `describe_plugin`,
//! `refuse`, and `insert_pack` accept, what they answer `RV_ERR_MISUSE`,
//! which `ctx` they answer, and which failure the loader reports when a
//! Plugin misuses them.

use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::HOST;
use crate::fakes::*;

const BAD_NAME: &str = "the name is not one name segment, such as `acme-url`";
const BAD_PACK_NAME: &str =
    "the Pack's name is not a vendor and a Pack id joined by `/`, such as `acme/url`";
const OTHER_CTX: &str =
    "a load function was handed a ctx other than the open RV_PLUGIN_LOAD call's";

#[track_caller]
fn check_load_misuse(
    label: &str,
    detail: &str,
    misuse_fn: impl FnMut(*mut RvCall) -> RvStatus + 'static,
) {
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_clone = Arc::clone(&seen);
    let mut misuse_fn = misuse_fn;
    let entry = script_load(move |call| {
        let status = misuse_fn(call);
        seen_clone.store(status as usize, Ordering::SeqCst);
        RV_OK
    });
    let err = failure(entry);
    assert_eq!(
        err.message,
        format!("the Plugin misused the load functions: {detail}"),
        "{label}"
    );
    assert_eq!(reason(&err), Some("misuse"), "{label}");
    assert_eq!(
        seen.load(Ordering::SeqCst),
        RV_ERR_MISUSE as usize,
        "{label}"
    );
    let (unloads, _, _, well_formed) = scripted_counts();
    assert_eq!(unloads, 0, "{label}");
    assert!(well_formed, "{label}");
}

#[test]
fn describe_plugin_and_refuse_misuses_fail_load_without_unloading() {
    type Case = (&'static str, &'static str, fn(*mut RvCall) -> RvStatus);
    let cases: &[Case] = &[
        (
            "name over 64 bytes",
            "the name is longer than 64 bytes",
            |call| describe(call, &"a".repeat(65), "1.0.0"),
        ),
        (
            "name null with nonzero length",
            "the name has a NULL pointer and a nonzero length",
            |call| {
                describe_info(
                    call,
                    &info(
                        RvStr {
                            ptr: ptr::null(),
                            len: 4,
                        },
                        rv_str("1.0.0"),
                    ),
                )
            },
        ),
        ("null empty name", BAD_NAME, |call| {
            describe_info(
                call,
                &info(
                    RvStr {
                        ptr: ptr::null(),
                        len: 0,
                    },
                    rv_str("1.0.0"),
                ),
            )
        }),
        ("two-segment name", BAD_NAME, |call| {
            describe(call, "acme/url", "1.0.0")
        }),
        ("uppercase name", BAD_NAME, |call| {
            describe(call, "Acme", "1.0.0")
        }),
        ("non-utf8 name", "the name is not UTF-8", |call| {
            describe_info(call, &info(rv_str_bytes(&[0xff, 0xfe]), rv_str("1.0.0")))
        }),
        ("empty version", "the version is empty", |call| {
            describe(call, "acme-url", "")
        }),
        (
            "version over 64 bytes",
            "the version is longer than 64 bytes",
            |call| describe(call, "acme-url", &"1".repeat(65)),
        ),
        (
            "version with control char",
            "the version has a control character",
            |call| describe(call, "acme-url", "1.0\n0"),
        ),
        (
            "version null with nonzero length",
            "the version has a NULL pointer and a nonzero length",
            |call| {
                describe_info(
                    call,
                    &info(
                        rv_str("acme-url"),
                        RvStr {
                            ptr: ptr::null(),
                            len: 3,
                        },
                    ),
                )
            },
        ),
        (
            "zero RvPluginInfo size",
            "the info's size is shorter than RvPluginInfo",
            |call| {
                describe_info(
                    call,
                    &RvPluginInfo {
                        size: 0,
                        ..info(rv_str("acme-url"), rv_str("1.0.0"))
                    },
                )
            },
        ),
        (
            "one-byte-short RvPluginInfo size",
            "the info's size is shorter than RvPluginInfo",
            |call| {
                let whole = info(rv_str("acme-url"), rv_str("1.0.0"));
                describe_info(
                    call,
                    &RvPluginInfo {
                        size: whole.size - 1,
                        ..whole
                    },
                )
            },
        ),
        (
            "nonzero reserved field",
            "the info's reserved field is not zero",
            |call| {
                describe_info(
                    call,
                    &RvPluginInfo {
                        reserved: 1,
                        ..info(rv_str("acme-url"), rv_str("1.0.0"))
                    },
                )
            },
        ),
        (
            "null RvPluginInfo",
            "describe_plugin was handed a NULL info",
            |call| describe_as(call, ctx(call), ptr::null()),
        ),
        (
            "misaligned RvPluginInfo",
            "describe_plugin was handed a misaligned info",
            |call| describe_as(call, ctx(call), ptr::without_provenance(1)),
        ),
        (
            "second description",
            "describe_plugin was called twice",
            |call| {
                describe(call, "acme-url", "1.0.0");
                describe(call, "acme-url", "1.0.0")
            },
        ),
        (
            "refusal reason over 1024 bytes",
            "the refusal reason is longer than 1024 bytes",
            |call| refuse(call, &"r".repeat(1025)),
        ),
        (
            "refusal reason not utf8",
            "the refusal reason is not UTF-8",
            |call| refuse_as(call, ctx(call), rv_str_bytes(&[0xc3, 0x28])),
        ),
        (
            "refusal reason null with nonzero length",
            "the refusal reason has a NULL pointer and a nonzero length",
            |call| {
                refuse_as(
                    call,
                    ctx(call),
                    RvStr {
                        ptr: ptr::null(),
                        len: 5,
                    },
                )
            },
        ),
        ("other stack ctx", OTHER_CTX, |call| {
            let mut other = 0_u64;
            let other: *mut c_void = (&raw mut other).cast();
            describe_as(call, other, &info(rv_str("acme-url"), rv_str("1.0.0")))
        }),
        ("null ctx", OTHER_CTX, |call| {
            refuse_as(call, ptr::null_mut(), rv_str("no"))
        }),
    ];

    for &(label, detail, func) in cases {
        check_load_misuse(label, detail, func);
    }
}

#[test]
fn insert_pack_and_cross_verb_misuses_fail_load_without_unloading() {
    type Case = (&'static str, &'static str, fn(*mut RvCall) -> RvStatus);
    let cases: &[Case] = &[
        ("pack without vendor", BAD_PACK_NAME, |call| {
            insert_pack(call, "url", "")
        }),
        ("pack with three segments", BAD_PACK_NAME, |call| {
            insert_pack(call, "acme/url/extra", "")
        }),
        ("pack with empty segment", BAD_PACK_NAME, |call| {
            insert_pack(call, "acme/", "")
        }),
        ("pack with uppercase letter", BAD_PACK_NAME, |call| {
            insert_pack(call, "acme/Url", "")
        }),
        ("pack segment over 64 bytes", BAD_PACK_NAME, |call| {
            insert_pack(call, &format!("acme/{}", "a".repeat(65)), "")
        }),
        (
            "pack name over 129 bytes",
            "the Pack's name is longer than 129 bytes",
            |call| insert_pack(call, &"a".repeat(130), ""),
        ),
        (
            "pack name not utf8",
            "the Pack's name is not UTF-8",
            |call| insert_pack_info(call, &pack_info(rv_str_bytes(&[0xff, 0xfe]), rv_str(""))),
        ),
        (
            "duplicate pack name",
            "two Packs of one Plugin share a name",
            |call| {
                insert_pack(call, "acme/url", "");
                insert_pack(call, "acme/url", "again")
            },
        ),
        (
            "pack description over 1024 bytes",
            "the Pack's description is longer than 1024 bytes",
            |call| insert_pack(call, "acme/url", &"d".repeat(1025)),
        ),
        (
            "pack description with control char",
            "the Pack's description has a control character",
            |call| insert_pack(call, "acme/url", "two\nlines"),
        ),
        (
            "short RvPackInfo size",
            "the info's size is shorter than RvPackInfo",
            |call| {
                insert_pack_info(
                    call,
                    &RvPackInfo {
                        size: 8,
                        ..pack_info(rv_str("acme/url"), rv_str(""))
                    },
                )
            },
        ),
        (
            "nonzero reserved field in RvPackInfo",
            "the info's reserved field is not zero",
            |call| {
                insert_pack_info(
                    call,
                    &RvPackInfo {
                        reserved: 1,
                        ..pack_info(rv_str("acme/url"), rv_str(""))
                    },
                )
            },
        ),
        (
            "null RvPackInfo",
            "insert_pack was handed a NULL info",
            |call| insert_pack_info(call, ptr::null()),
        ),
        (
            "misaligned RvPackInfo",
            "insert_pack was handed a misaligned info",
            |call| insert_pack_info(call, ptr::without_provenance(1)),
        ),
        (
            "pack function called during load",
            "a Pack function was called outside RV_PACK_NEW",
            |call| {
                let encoded = default_tool_json("fetch");
                let tool = tool_info_json(&encoded);
                // SAFETY: `add_tool` checks the open verb before reading `tool`.
                unsafe { crate::pack::add_tool::<RV_PACK_NEW>(ctx(call), &raw const tool) }
            },
        ),
        (
            "finish called during load",
            "a tool call function was called outside RV_TOOL_CALL",
            |call| {
                let res = result(RV_RESULT_TRUSTED, rv_str("done"));
                // SAFETY: `finish` checks the open verb before reading `res`.
                unsafe { crate::call::finish(ctx(call), &raw const res) }
            },
        ),
    ];

    for &(label, detail, func) in cases {
        check_load_misuse(label, detail, move |call| {
            describe(call, "acme-url", "1.0.0");
            func(call)
        });
    }
}

fake!(kept, |call| describe(call, "kept-one", "1.0.0"));

#[test]
fn cross_plugin_ctx_other_thread_ctx_and_stashed_load_ctx_are_misuse() {
    // 1. Another loaded plugin's ctx
    let kept = loaded(kept::entry);
    let kept_addr = kept::LOAD_CTX.load(Ordering::SeqCst).addr();
    let plug_addr = Arc::new(AtomicUsize::new(0));
    let seen_plug = Arc::clone(&plug_addr);
    check_load_misuse("another loaded plugin ctx", OTHER_CTX, move |call| {
        seen_plug.store(ctx(call).addr(), Ordering::SeqCst);
        let kept_ctx = ptr::without_provenance_mut::<c_void>(kept_addr);
        describe_as(call, kept_ctx, &info(rv_str("acme-url"), rv_str("1.0.0")))
    });
    assert_ne!(plug_addr.load(Ordering::SeqCst), kept_addr);
    assert_eq!(kept.name(), "kept-one");
    assert_eq!(kept::UNLOADS.load(Ordering::SeqCst), 0);

    // 2. Load function called from another thread during load
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_thread = Arc::clone(&seen);
    let plugin = loaded(script_load(move |call| {
        let address = ctx(call).addr();
        let (described, refused) = std::thread::spawn(move || {
            let other_ctx = ptr::with_exposed_provenance_mut::<c_void>(address);
            // SAFETY: `refuse` validates thread-local session before reading `other_ctx`.
            let refused = unsafe {
                crate::session::refuse::<RV_PLUGIN_LOAD>(other_ctx, rv_str("from another thread"))
            };
            (describe_with(other_ctx, "acme-url", "1.0.0"), refused)
        })
        .join()
        .expect("the thread finishes");
        seen_thread.store(
            usize::from(described == RV_ERR_MISUSE && refused == RV_ERR_MISUSE),
            Ordering::SeqCst,
        );
        describe(call, "acme-url", "1.0.0")
    }));
    assert_eq!(seen.load(Ordering::SeqCst), 1);
    assert_eq!(plugin.name(), "acme-url");

    // 3. Stashed ctx after successful load and after rejected load
    let stashed = kept::LOAD_CTX.load(Ordering::SeqCst);
    assert!(!stashed.is_null());
    assert_eq!(describe_with(stashed, "other", "2.0.0"), RV_ERR_MISUSE);
    // SAFETY: `refuse` validates open session before reading `stashed`.
    let refused_late =
        unsafe { crate::session::refuse::<RV_PLUGIN_LOAD>(stashed, rv_str("too late")) };
    assert_eq!(refused_late, RV_ERR_MISUSE);
    assert_eq!(kept.name(), "kept-one");

    let rejected_addr = Arc::new(AtomicUsize::new(0));
    let seen_rejected = Arc::clone(&rejected_addr);
    drop(failure(script_load(move |call| {
        seen_rejected.store(ctx(call).addr(), Ordering::SeqCst);
        refuse(call, "no")
    })));
    let rejected_ctx = ptr::without_provenance_mut::<c_void>(rejected_addr.load(Ordering::SeqCst));
    assert!(!rejected_ctx.is_null());
    assert_eq!(
        describe_with(rejected_ctx, "acme-url", "1.0.0"),
        RV_ERR_MISUSE
    );
}

#[test]
fn boundary_lengths_refusal_precedence_and_host_table_shape_hold() {
    // 1. Exact 64-byte name & version, and exact 64/64 pack name & 1024-byte pack description
    let mut packs = runvil_plugin::PackRegistry::new();
    let resources = super::HostResources::new();
    let plugin = insert_into(
        &mut packs,
        script_load(|call| {
            describe(call, &"a".repeat(64), &"1".repeat(64));
            insert_pack(
                call,
                &format!("{}/{}", "v".repeat(64), "p".repeat(64)),
                &"d".repeat(1024),
            )
        }),
        &resources,
    )
    .expect("the Plugin loads");
    assert_eq!(plugin.name(), "a".repeat(64));
    assert_eq!(plugin.version(), "1".repeat(64));
    let fqn = format!("{}/{}", "v".repeat(64), "p".repeat(64));
    let description = packs
        .list()
        .find(|info| info.fqn.as_ref() == fqn)
        .map(|info| info.description.as_ref());
    assert_eq!(description, Some("d".repeat(1024).as_str()));
    assert!(scripted_counts().3);

    // 2. Exact 1024-byte refusal reason, empty refusal reason, second refusal, and precedence
    let err = failure(script_load(|call| refuse(call, &"r".repeat(1024))));
    assert_eq!(
        err.message,
        format!("the Plugin refused: {}", "r".repeat(1024))
    );

    let err = failure(script_load(|call| {
        let s = refuse_as(
            call,
            ctx(call),
            RvStr {
                ptr: ptr::null(),
                len: 0,
            },
        );
        assert_eq!(s, RV_ERR_REFUSED);
        RV_ERR_REFUSED
    }));
    assert_eq!(err.message, "the Plugin refused: ");

    let err = failure(script_load(|call| {
        refuse(call, "first");
        assert_eq!(refuse(call, "second"), RV_ERR_MISUSE);
        RV_ERR_REFUSED
    }));
    assert_eq!(err.message, "the Plugin refused: first");

    let err = failure(script_load(|call| {
        describe(call, "", "1.0.0");
        refuse(call, "no thanks")
    }));
    assert_eq!(err.message, "the Plugin refused: no thanks");

    let err = failure(script_load(|call| {
        describe(call, "", "1.0.0");
        ODD_STATUS
    }));
    assert_eq!(
        err.message,
        format!("the Plugin misused the load functions: {BAD_NAME}")
    );

    let err = failure(script_load(|call| {
        assert_eq!(describe(call, "Not A Name", "1.0.0"), RV_ERR_MISUSE);
        describe(call, "acme-url", "1.0.0")
    }));
    assert_eq!(
        err.message,
        format!("the Plugin misused the load functions: {BAD_NAME}")
    );

    // 3. Host table shape
    assert_eq!(
        (HOST.api_major, HOST.api_minor, HOST.reserved, HOST.size),
        (0, 12, 0, 16)
    );
    assert_eq!(usize::try_from(HOST.size), Ok(size_of::<RvHost>()));
}
