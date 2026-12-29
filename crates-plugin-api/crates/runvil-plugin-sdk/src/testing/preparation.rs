//! Exercise ownership and wake-ups through the same ABI as third party Plugins.

use super::load_with;
use crate::{
    BoxFuture, Pack, PackInfo, Plugin, PluginHost, PluginRun, Preparation, Refusal, ToolCall,
    ToolError, ToolInfo, ToolOutput,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::Poll;

struct Installation;
struct View(bool);
struct Catalog {
    refuse: bool,
    ready: Arc<AtomicBool>,
}

static DROPPED: AtomicUsize = AtomicUsize::new(0);

impl Plugin for Installation {
    const NAME: &'static str = "example";
    const VERSION: &'static str = "1.0.0";
    const PACKS: &'static [PackInfo] = &[PackInfo::new("example/tools")];

    fn load(resources: &str) -> Result<Self, Refusal> {
        if resources == "{}" {
            return Err(Refusal::new("requires startup resources"));
        }
        assert_eq!(resources, r#"{"account":"test"}"#);
        Ok(Self)
    }

    fn attach_host(&self, resources: &str) -> Result<Option<Box<dyn PluginHost>>, Refusal> {
        let refuse = match resources {
            r#"{"allow":true}"# => false,
            r#"{"allow":false}"# => true,
            _ => return Err(Refusal::new("missing selection")),
        };
        Ok(Some(Box::new(View(refuse))))
    }
}

impl PluginHost for View {
    fn begin_run(&self, _resources: &str) -> Result<Box<dyn PluginRun>, Refusal> {
        Ok(Box::new(Self(self.0)))
    }
}

impl PluginRun for View {
    fn new_pack(&self, name: &str, _resources: &str) -> Result<Box<dyn Pack>, Refusal> {
        assert_eq!(name, "example/tools");
        Ok(Box::new(Catalog {
            refuse: self.0,
            ready: Arc::default(),
        }))
    }
}

impl Drop for Catalog {
    fn drop(&mut self) {
        DROPPED.fetch_add(1, Ordering::SeqCst);
    }
}

impl Pack for Catalog {
    fn prepare(
        &self,
        mode: Preparation,
        resources: &str,
    ) -> Option<BoxFuture<'static, Result<Value, Refusal>>> {
        assert!(matches!(mode, Preparation::Required));
        assert_eq!(resources, r#"{"account":"test"}"#);
        let mut first = true;
        let refuse = self.refuse;
        let ready = self.ready.clone();
        Some(Box::pin(std::future::poll_fn(move |cx| {
            if std::mem::take(&mut first) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            if refuse {
                return Poll::Ready(Err(Refusal::new("catalog unavailable")));
            }
            assert!(!ready.swap(true, Ordering::SeqCst));
            Poll::Ready(Ok(json!({"generation":1})))
        })))
    }

    fn tools(&self) -> Vec<ToolInfo> {
        assert!(self.ready.load(Ordering::SeqCst));
        vec![ToolInfo::new("find", "Find", json!({"type":"object"}))]
    }

    fn call<'a>(&'a self, _: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
        unreachable!()
    }
}

#[test]
fn render_context_redacts_resources_in_debug() {
    let cx = crate::RenderContext::new("0.0", "{}").with_resources(r#"{"secret":"do-not-print"}"#);
    assert_eq!(cx.resources(), r#"{"secret":"do-not-print"}"#);
    assert!(!format!("{cx:?}").contains("do-not-print"));
}

struct RestoreCheck;
struct RestorePack;

impl Plugin for RestoreCheck {
    const NAME: &'static str = "restore-check";
    const VERSION: &'static str = "1";
    const PACKS: &'static [PackInfo] = &[PackInfo::new("example/restore")];

    fn load(_resources: &str) -> Result<Self, Refusal> {
        Ok(Self)
    }

    fn new_pack(&self, _pack: &str, resources: &str) -> Result<Box<dyn Pack>, Refusal> {
        assert_eq!(resources, "{}");
        Ok(Box::new(RestorePack))
    }
}

impl Pack for RestorePack {
    fn tools(&self) -> Vec<ToolInfo> {
        Vec::new()
    }

    fn prepare(
        &self,
        mode: Preparation,
        resources: &str,
    ) -> Option<BoxFuture<'static, Result<Value, Refusal>>> {
        assert!(matches!(mode, Preparation::Restore { .. }));
        assert_eq!(resources, "{}");
        None
    }

    fn call<'a>(&'a self, _: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
        unreachable!()
    }
}

#[test]
fn restore_receives_empty_resources_even_when_call_carries_live_data() {
    use runvil_plugin_sys::{
        RV_OK, RV_PACK_DELETE, RV_PACK_NEW, RV_PLUGIN_LOAD, RV_PLUGIN_UNLOAD, RvCall, RvHost,
        RvLoadArgs, RvPackInfo, RvPackNewArgs, RvPluginInfo, RvStatus, RvStr, RvToolInfo, RvWaker,
    };
    use std::ffi::c_void;
    use std::ptr;

    unsafe extern "C" fn noop_refuse(_: *mut c_void, _: RvStr) -> RvStatus {
        RV_OK
    }
    unsafe extern "C" fn noop_describe(_: *mut c_void, _: *const RvPluginInfo) -> RvStatus {
        RV_OK
    }
    unsafe extern "C" fn noop_insert(_: *mut c_void, _: *const RvPackInfo) -> RvStatus {
        RV_OK
    }
    unsafe extern "C" fn noop_add(_: *mut c_void, _: *const RvToolInfo) -> RvStatus {
        RV_OK
    }
    extern "C" fn noop_wake(_: *mut c_void) {}

    fn send(call: &mut RvCall) -> RvStatus {
        // SAFETY: callers construct valid contract structs that outlive entry.
        unsafe { crate::entry::<RestoreCheck>(call) }
    }

    let host = RvHost {
        size: crate::entry::size_field::<RvHost>(),
        api_major: runvil_plugin_sys::RV_API_MAJOR,
        api_minor: runvil_plugin_sys::RV_API_MINOR,
        reserved: 0,
    };
    let load_args = RvLoadArgs {
        size: crate::entry::size_field::<RvLoadArgs>(),
        reserved: 0,
        ctx: ptr::null_mut(),
        refuse: noop_refuse,
        describe_plugin: noop_describe,
        insert_pack: noop_insert,
        reserved_credentials: RvStr {
            ptr: ptr::null(),
            len: 0,
        },
    };
    let mut call = RvCall {
        size: crate::entry::size_field::<RvCall>(),
        verb: RV_PLUGIN_LOAD,
        host: &raw const host,
        plugin: ptr::null_mut(),
        pack_run: ptr::null_mut(),
        args: (&raw const load_args).cast(),
        tool_call: ptr::null_mut(),
        plugin_host: ptr::null_mut(),
        plugin_run: ptr::null_mut(),
        resources: crate::entry::rv_str(r#"{"secret":"live"}"#),
    };
    assert_eq!(send(&mut call), RV_OK);
    let pack_args = RvPackNewArgs {
        size: crate::entry::size_field::<RvPackNewArgs>(),
        reserved: 0,
        ctx: ptr::null_mut(),
        pack: crate::entry::rv_str("example/restore"),
        refuse: noop_refuse,
        add_tool: noop_add,
        preparation: crate::entry::rv_str(r#"{"restore":{"tools":[],"metadata":null}}"#),
        waker: RvWaker {
            ctx: ptr::null_mut(),
            wake: noop_wake,
        },
        set_metadata: noop_refuse,
    };
    call.verb = RV_PACK_NEW;
    call.args = (&raw const pack_args).cast();
    assert_eq!(send(&mut call), RV_OK);
    call.verb = RV_PACK_DELETE;
    call.args = ptr::null();
    assert_eq!(send(&mut call), RV_OK);
    call.verb = RV_PLUGIN_UNLOAD;
    assert_eq!(send(&mut call), RV_OK);
}

#[test]
fn one_installation_has_independent_views_and_deletes_each_pending_pack_once() {
    let plugin = load_with::<Installation>(r#"{"account":"test"}"#).unwrap();
    assert!(plugin.attach_host().is_err());
    let allowed = plugin.attach_with(r#"{"allow":true}"#).unwrap();
    let denied = plugin.attach_with(r#"{"allow":false}"#).unwrap();
    let run = allowed.begin_run().unwrap();
    let pack = run
        .new_pack_with("example/tools", r#"{"account":"test"}"#)
        .unwrap();
    assert_eq!(pack.tools()[0].name, "find");
    assert_eq!(pack.catalog_metadata(), &json!({"generation":1}));
    assert_eq!(DROPPED.load(Ordering::SeqCst), 0);
    assert!(
        denied
            .begin_run()
            .unwrap()
            .new_pack_with("example/tools", r#"{"account":"test"}"#)
            .is_err()
    );
    assert_eq!(DROPPED.load(Ordering::SeqCst), 1);
    drop(pack);
    assert_eq!(DROPPED.load(Ordering::SeqCst), 2);
}
