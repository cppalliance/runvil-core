//! Successful scopes own one teardown each, even when the Plugin returns
//! NULL. The fake Host is single-threaded, so children retain parents by `Rc`.

use std::ffi::c_void;
use std::rc::Rc;

use runvil_plugin_sys::{
    RV_HOST_ATTACH, RV_HOST_DETACH, RV_RUN_BEGIN, RV_RUN_END, RvAttachArgs, RvCall, RvRunBeginArgs,
    RvStatus, RvStr,
};

use super::session::{self, ATTACH, BEGIN, Verb};
use super::{Failure, Loaded, new_call};
use crate::entry::size_field;

extern "C" fn refuse_attach(ctx: *mut c_void, reason: RvStr) -> RvStatus {
    session::refuse(ctx, &ATTACH, reason)
}

extern "C" fn refuse_begin(ctx: *mut c_void, reason: RvStr) -> RvStatus {
    session::refuse(ctx, &BEGIN, reason)
}

/// A successful Host attachment. The last reference sends `RV_HOST_DETACH`.
#[derive(Debug)]
pub struct Attachment<'a> {
    loaded: &'a Loaded,
    plugin_host: *mut c_void,
}

impl Loaded {
    /// Sends `RV_HOST_ATTACH` for a fresh Host.
    ///
    /// # Errors
    /// Returns the Plugin's refusal, misuse or unexpected status.
    pub fn attach_host(&self) -> Result<Rc<Attachment<'_>>, Failure> {
        self.attach_with("{}")
    }

    /// Attach with the Host's JSON object resources.
    /// # Errors
    /// Returns the attachment refusal or protocol failure.
    pub fn attach_with(&self, resources: &str) -> Result<Rc<Attachment<'_>>, Failure> {
        let mut call = RvCall {
            resources: crate::entry::rv_str(resources),
            ..new_call(RV_HOST_ATTACH, self.plugin)
        };
        let (status, mut session) = session::open(Verb::Attach, |ctx| {
            let args = RvAttachArgs {
                size: size_field::<RvAttachArgs>(),
                reserved: 0,
                ctx,
                refuse: refuse_attach,
                reserved_settings: RvStr {
                    ptr: std::ptr::null(),
                    len: 0,
                },
            };
            call.args = (&raw const args).cast();
            // SAFETY: `load_entry` requires a conforming entry. The
            // Plugin and attachment arguments are live through the call.
            unsafe { (self.entry)(&raw mut call) }
        });
        session.rejection(status)?;
        Ok(Rc::new(Attachment {
            loaded: self,
            plugin_host: call.plugin_host,
        }))
    }
}

impl<'a> Attachment<'a> {
    fn new_call(&self, verb: u32) -> RvCall {
        RvCall {
            plugin_host: self.plugin_host,
            ..new_call(verb, self.loaded.plugin)
        }
    }

    /// Sends `RV_RUN_BEGIN` for one execution on this Host with `"{}"` resources.
    ///
    /// # Errors
    /// Returns the Plugin's refusal, misuse or unexpected status.
    pub fn begin_run(self: &Rc<Self>) -> Result<Rc<Run<'a>>, Failure> {
        self.begin_run_with("{}")
    }

    /// Sends `RV_RUN_BEGIN` for one execution on this Host with `resources`.
    ///
    /// # Errors
    /// Returns the Plugin's refusal, misuse or unexpected status.
    pub fn begin_run_with(self: &Rc<Self>, resources: &str) -> Result<Rc<Run<'a>>, Failure> {
        let mut call = RvCall {
            resources: crate::entry::rv_str(resources),
            ..self.new_call(RV_RUN_BEGIN)
        };
        let (status, mut session) = session::open(Verb::Begin, |ctx| {
            let args = RvRunBeginArgs {
                size: size_field::<RvRunBeginArgs>(),
                reserved: 0,
                ctx,
                refuse: refuse_begin,
            };
            call.args = (&raw const args).cast();
            // SAFETY: `self` keeps the load and attachment live and the
            // arguments are valid for this call on its own thread.
            unsafe { (self.loaded.entry)(&raw mut call) }
        });
        session.rejection(status)?;
        Ok(Rc::new(Run {
            host: Rc::clone(self),
            plugin_run: call.plugin_run,
        }))
    }
}

impl Drop for Attachment<'_> {
    fn drop(&mut self) {
        let mut call = self.new_call(RV_HOST_DETACH);
        // SAFETY: the last reference returns the attachment once, after all runs.
        session::closed(|| unsafe { (self.loaded.entry)(&raw mut call) });
    }
}

/// A successful Plugin run. The last reference sends `RV_RUN_END`.
#[derive(Debug)]
pub struct Run<'a> {
    host: Rc<Attachment<'a>>,
    plugin_run: *mut c_void,
}

impl<'a> Run<'a> {
    pub(super) fn loaded(&self) -> &'a Loaded {
        self.host.loaded
    }

    pub(super) fn new_call(&self, verb: u32) -> RvCall {
        RvCall {
            plugin_run: self.plugin_run,
            ..self.host.new_call(verb)
        }
    }
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        let mut call = self.new_call(RV_RUN_END);
        // SAFETY: the last reference returns the run once, after all Packs.
        session::closed(|| unsafe { (self.loaded().entry)(&raw mut call) });
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::ptr;

    use runvil_plugin_sys::{
        RV_ERR_MISUSE, RV_HOST_ATTACH, RV_HOST_DETACH, RV_PACK_DELETE, RV_PACK_HELP, RV_PACK_NEW,
        RV_PACK_RENDER, RV_PLUGIN_LOAD, RV_PLUGIN_UNLOAD, RV_RUN_BEGIN, RV_RUN_END, RV_TOOL_CALL,
        RV_TOOL_CANCEL, RvCall, RvStatus,
    };

    use super::{Verb, refuse_attach, refuse_begin, session};
    use crate::entry::rv_str;
    use crate::testing::{fixture, load_entry};

    thread_local! {
        static CALLS: RefCell<Vec<(u32, usize, usize, bool)>> = const { RefCell::new(Vec::new()) };
    }

    /// Records the input handles before the fixture writes its outputs.
    ///
    /// # Safety
    /// The fake Host must supply a valid call to the raw fixture.
    unsafe extern "C" fn trace<const HOST: usize, const RUN: usize>(call: *mut RvCall) -> RvStatus {
        // SAFETY: the fake Host lends an exclusive call. The two markers
        // are opaque and neither the Host nor the fixture dereferences them.
        let input = unsafe { &mut *call };
        CALLS.with_borrow_mut(|calls| {
            calls.push((
                input.verb,
                input.plugin_host.addr(),
                input.plugin_run.addr(),
                input.args.is_null(),
            ));
        });
        match input.verb {
            RV_HOST_ATTACH => input.plugin_host = ptr::without_provenance_mut(HOST),
            RV_RUN_BEGIN => input.plugin_run = ptr::without_provenance_mut(RUN),
            _ => {}
        }
        // SAFETY: the fixture receives the fake Host's verb and arguments.
        unsafe { fixture::entry(call) }
    }

    fn exercise<const HOST: usize, const RUN: usize>() {
        // SAFETY: `trace` follows the contract and never unwinds.
        let loaded = unsafe { load_entry(trace::<HOST, RUN>) }.unwrap();
        let pack = loaded.new_pack("acme/fixture").unwrap();
        loaded.pack_tools("acme/fixture").unwrap();
        pack.render("0", "{}", pack.tools()).unwrap();
        let mut call = pack.start("parks", "{}");
        assert_eq!(call.step(), Ok(None));
        assert_eq!(call.step(), Ok(None));
        drop(call);
        drop(pack);
        drop(loaded);
        assert_eq!(
            CALLS.take(),
            [
                (RV_PLUGIN_LOAD, 0, 0, false),
                (RV_HOST_ATTACH, 0, 0, false),
                (RV_RUN_BEGIN, HOST, 0, false),
                (RV_PACK_NEW, HOST, RUN, false),
                (RV_PACK_HELP, 0, 0, false),
                (RV_PACK_RENDER, HOST, RUN, false),
                (RV_TOOL_CALL, HOST, RUN, false),
                (RV_TOOL_CALL, HOST, RUN, false),
                (RV_TOOL_CANCEL, HOST, RUN, true),
                (RV_PACK_DELETE, HOST, RUN, true),
                (RV_RUN_END, HOST, RUN, true),
                (RV_HOST_DETACH, HOST, 0, true),
                (RV_PLUGIN_UNLOAD, 0, 0, true),
            ]
        );
    }

    #[test]
    fn scope_handles_follow_execution_verbs_even_when_null() {
        exercise::<0, 0>();
        exercise::<2, 3>();
        exercise::<0, 3>();
        exercise::<2, 0>();
    }

    #[test]
    fn scope_callbacks_check_the_verb_and_context_before_reading_the_reason() {
        let reason = rv_str("declined");
        for (verb, callback) in [
            (Verb::Begin, refuse_attach as extern "C" fn(_, _) -> _),
            (Verb::Attach, refuse_begin),
        ] {
            let (status, session) = session::open(verb, |ctx| callback(ctx, reason));
            assert_eq!(status, RV_ERR_MISUSE);
            assert_eq!(session.refusal, None);
            let (status, session) = session::open(verb, |_| callback(ptr::null_mut(), reason));
            assert_eq!(status, RV_ERR_MISUSE);
            assert_eq!(session.refusal, None);
        }
    }
}
