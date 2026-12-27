//! Tests for refusals: a backend that refuses acquisition, at acquire,
//! through a mount, and at spawn, and an identity whose tool call has
//! ended while its scope stays open.

use std::fmt;
use std::sync::atomic::AtomicUsize;

use super::*;
use crate::{MemoryBackend, Store};

/// The error a refusing backend's acquire returns: the trait's contract
/// allows refusal, so the handle must surface it as an error rather
/// than panic.
fn refusal() -> VfsError {
    VfsError::Backend {
        message: "the backend refuses acquisition".to_owned(),
    }
}

#[test]
fn a_view_copies_its_origin_only_after_scope_and_backend_accept() -> Result<(), VfsError> {
    let (caller, scope) = VfsRef::default().acquire_scope(Origin::at("tool", "prompt", 7))?;
    let cx = AcquireContext::new(caller.id, Arc::clone(&caller.scope));
    let mut copies = 0;
    let mut copy_origin = || {
        copies += 1;
        caller.origin.clone()
    };
    let rejecting = VfsRef::new(TestFs::default().on_acquire(|_| Err(refusal())));
    assert!(matches!(
        rejecting.acquire_access(&cx, &mut copy_origin, true),
        Err(VfsError::Backend { .. })
    ));
    let store = Store::new();
    let view = store.0.acquire_access(&cx, &mut copy_origin, true)?;
    assert_eq!(view.origin, caller.origin);
    assert_eq!(store.view(&caller)?.origin, caller.origin);
    scope.end();
    assert!(matches!(
        store.0.acquire_access(&cx, copy_origin, true),
        Err(VfsError::ScopeEnded { .. })
    ));
    assert_eq!(copies, 1);
    Ok(())
}

#[test]
fn a_backend_refusal_fails_acquire_with_an_error_instead_of_panicking() {
    let vfs = VfsRef::new(TestFs::default().on_acquire(|_| Err(refusal())));
    match access(&vfs) {
        Err(VfsError::Backend { message }) => {
            assert_eq!(message, "the backend refuses acquisition");
        }
        other => panic!("expected a backend refusal, got {other:?}"),
    }
}

#[test]
fn a_mounted_handle_whose_backend_refuses_releases_the_identity_it_joined() -> Result<(), VfsError>
{
    let vfs = VfsRef::builder()
        .mount("/", TestFs::default())
        .mount(
            "/m",
            VfsRef::new(TestFs::default().on_acquire(|_| Err(refusal()))),
        )
        .checking_claims()
        .build();
    let caller = access(&vfs)?;
    caller.write("/a.txt", b"1")?;
    match caller.read("/m/x.txt") {
        Err(VfsError::Backend { message }) => {
            assert_eq!(message, "the backend refuses acquisition");
        }
        other => panic!("expected a backend refusal, got {other:?}"),
    }
    let scope = Arc::clone(&caller.scope);
    drop(caller);
    // The refused mount's join was released, so the scope ends with
    // the caller's last access and its claims stop conflicting.
    assert_eq!(scope.live.load(Ordering::Acquire), 0);
    let fresh = access(&vfs)?;
    fresh.write("/a.txt", b"2")?;
    Ok(())
}

#[test]
fn a_retained_context_cannot_reopen_a_released_identity() -> Result<(), VfsError> {
    use crate::Vfs;

    let saved = Arc::new(Mutex::new(None));
    let latest = Arc::clone(&saved);
    let vfs = handle(TestFs::default().on_acquire(move |cx| {
        *latest.lock().unwrap() = Some(cx.clone());
        Ok(())
    }));
    let (parent, scope) = vfs.acquire_scope(test_origin())?;
    let child = scope.spawn(&parent, test_origin())?;
    child.write("/child", b"done")?;
    let cx = saved.lock().unwrap().take().unwrap();
    assert_eq!(cx.id(), child.id());
    child.close()?;

    let backend = TestFs::default();
    let mut wrapped = VfsRef::new(backend.clone());
    let late = Vfs::acquire(&mut wrapped, &cx);
    let refused = matches!(&late, Err(VfsError::ScopeEnded { path }) if path == "/");
    drop(late);
    assert!(!parent.scope.ended(), "the parent's session is still live");
    assert!(refused);
    assert!(backend.calls().is_empty());

    // A late join still orders the child's last write before the parent's read.
    scope.join(parent.id(), cx.id());
    assert_eq!(parent.read("/child")?, b"done");
    Ok(())
}

#[test]
fn a_backend_refusal_fails_spawn_and_releases_the_refused_child() -> Result<(), VfsError> {
    // The backend refuses exactly its second acquisition: the spawn
    // is the second.
    let vended = AtomicUsize::new(0);
    let vfs = VfsRef::new(TestFs::default().on_acquire(move |_| {
        if vended.fetch_add(1, Ordering::Relaxed) == 1 {
            return Err(refusal());
        }
        Ok(())
    }));
    let parent = access(&vfs)?;
    let store = Store::new();
    store.view(&parent)?.write("f.txt", b"1")?;
    match parent.spawn(test_origin()) {
        Err(VfsError::Backend { message }) => {
            assert_eq!(message, "the backend refuses acquisition");
        }
        other => panic!("expected a backend refusal, got {other:?}"),
    }
    // The refused child's reference was released, so only the
    // parent keeps the scope live, and the parent's write to a store
    // still conflicts with another live scope's.
    assert_eq!(parent.scope.live.load(Ordering::Acquire), 1);
    let other = access(&vfs)?;
    let message = conflict_message(store.view(&other)?.write("f.txt", b"2"));
    assert!(message.contains("f.txt"), "{message}");
    Ok(())
}

#[test]
fn ended_access_refuses_before_descendant_inspection() -> Result<(), VfsError> {
    for end_scope in [false, true] {
        let backend = TestFs::default().on_acquire(|_| Err(refusal()));
        let vfs = VfsRef::builder().mount("/", backend.clone()).build();
        let (owner, scope) = vfs.acquire_scope(test_origin())?;
        let child = scope.spawn(&owner, test_origin())?;
        if end_scope {
            scope.end();
        } else {
            scope.end_access(Some(owner.id()), child.id());
        }
        let ended = VfsError::ScopeEnded {
            path: "/dir".to_owned(),
        };
        assert_eq!(child.remove("/dir", true), Err(ended.clone()));
        assert_eq!(child.rename("/dir", "/moved"), Err(ended));
        assert!(backend.calls().is_empty(), "the mount stays unopened");
    }
    Ok(())
}

#[test]
fn an_ended_identity_refuses_operations_and_spawns_while_the_scope_stays_open()
-> Result<(), VfsError> {
    fn refused<T: fmt::Debug>(result: Result<T, VfsError>, expected: &str) {
        match result {
            Err(VfsError::ScopeEnded { path }) => assert_eq!(path, expected),
            other => panic!("expected an ended-call refusal on {expected}, got {other:?}"),
        }
    }

    let vfs = handle(MemoryBackend::new());
    let (owner, scope) = vfs.acquire_scope(test_origin())?;
    let call = scope.spawn(&owner, test_origin())?;
    call.write("/a.txt", b"call")?;
    scope.end_access(Some(owner.id()), call.id());
    refused(call.read("/a.txt"), "/a.txt");
    refused(call.write("/b.txt", b"late"), "/b.txt");
    refused(call.spawn(test_origin()), "/");
    // The scope stays open: the end joined the call's write into the
    // owner, and the owner still spawns.
    assert!(!owner.scope.ended());
    assert_eq!(owner.read("/a.txt")?, b"call");
    assert!(!owner.exists("/b.txt")?);
    owner.spawn(test_origin())?.write("/c.txt", b"arm")?;
    Ok(())
}
