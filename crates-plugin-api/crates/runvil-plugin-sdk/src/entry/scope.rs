//! Host attachments and Plugin runs. Each C handle points at a sized
//! holder, so only the Plugin needs to know the trait object's layout.

use std::panic::{self, AssertUnwindSafe};

use runvil_plugin_sys::{RV_ERR_MISUSE, RV_OK, RvAttachArgs, RvCall, RvRunBeginArgs, RvStatus};

use super::{args, contain, panic_message, refuse};
use crate::{Plugin, PluginHost, PluginRun, Refusal};

struct Host(Box<dyn PluginHost>);
pub(super) struct Run(pub(super) Box<dyn PluginRun>);

fn construct<T>(action: &str, f: impl FnOnce() -> Result<T, Refusal>) -> Result<T, Refusal> {
    match panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(result) => result,
        Err(payload) => {
            let reason = Refusal::new(format!(
                "the Plugin panicked while {action}: {}",
                panic_message(&*payload)
            ));
            contain(move || drop(payload));
            Err(reason)
        }
    }
}

/// Attaches this Host, leaving the handle NULL for the default factory.
///
/// # Safety
/// The Host supplies a live load of `P` and `RvAttachArgs` for this call.
pub(super) unsafe fn attach<P: Plugin>(call: &mut RvCall) -> RvStatus {
    // SAFETY: the Host lends this verb's arguments for the call.
    let args = match unsafe { args::<RvAttachArgs>(call) } {
        Ok(args) => args,
        Err(status) => return status,
    };
    if args.reserved != 0
        || !super::is_zero_str(args.reserved_settings)
        || !call.plugin_host.is_null()
        || !call.plugin_run.is_null()
    {
        return RV_ERR_MISUSE;
    }
    // SAFETY: the Host keeps the load of `P` alive through detach.
    let Some(plugin) = (unsafe { call.plugin.cast::<P>().as_ref() }) else {
        return RV_ERR_MISUSE;
    };
    // SAFETY: the Host lends `call->resources` for this call.
    let resources = match unsafe { super::read_resources(call) } {
        Ok(resources) => resources,
        Err(status) => return status,
    };
    match construct("attaching a Host", || plugin.attach_host(resources)) {
        Ok(Some(host)) => call.plugin_host = Box::into_raw(Box::new(Host(host))).cast(),
        Ok(None) => {}
        // SAFETY: these are the open attachment's callback and context.
        Err(reason) => return unsafe { refuse(args.refuse, args.ctx, &reason) },
    }
    RV_OK
}

/// Begins one execution on this attachment.
///
/// # Safety
/// The Host supplies `RvRunBeginArgs` and the still-live output of `attach`.
pub(super) unsafe fn begin(call: &mut RvCall) -> RvStatus {
    // SAFETY: the Host lends this verb's arguments for the call.
    let args = match unsafe { args::<RvRunBeginArgs>(call) } {
        Ok(args) => args,
        Err(status) => return status,
    };
    if args.reserved != 0 || call.plugin.is_null() || !call.plugin_run.is_null() {
        return RV_ERR_MISUSE;
    }
    // SAFETY: the Host keeps this attachment alive through the run.
    let Some(host) = (unsafe { call.plugin_host.cast::<Host>().as_ref() }) else {
        return RV_OK;
    };
    // SAFETY: the Host lends `call->resources` for this call.
    let resources = match unsafe { super::read_resources(call) } {
        Ok(resources) => resources,
        Err(status) => return status,
    };
    match construct("beginning a run", || host.0.begin_run(resources)) {
        Ok(run) => call.plugin_run = Box::into_raw(Box::new(Run(run))).cast(),
        // SAFETY: these are the open run's callback and context.
        Err(reason) => return unsafe { refuse(args.refuse, args.ctx, &reason) },
    }
    RV_OK
}

/// Ends a run after all its Packs are gone.
///
/// # Safety
/// `plugin_run` is the output of `begin`, returned once for exclusive cleanup.
pub(super) unsafe fn end(call: &RvCall) -> RvStatus {
    if !call.args.is_null()
        || call.plugin.is_null()
        || call.plugin_host.is_null() != call.plugin_run.is_null()
    {
        return RV_ERR_MISUSE;
    }
    if !call.plugin_run.is_null() {
        // SAFETY: `begin` allocated this holder and no Pack still uses it.
        let run = unsafe { Box::from_raw(call.plugin_run.cast::<Run>()) };
        contain(move || drop(run));
    }
    RV_OK
}

/// Detaches a Host after all its runs end.
///
/// # Safety
/// `plugin_host` is the output of `attach`, returned once for exclusive cleanup.
pub(super) unsafe fn detach(call: &RvCall) -> RvStatus {
    if !call.args.is_null() || call.plugin.is_null() || !call.plugin_run.is_null() {
        return RV_ERR_MISUSE;
    }
    if !call.plugin_host.is_null() {
        // SAFETY: `attach` allocated this holder and every run has ended.
        let host = unsafe { Box::from_raw(call.plugin_host.cast::<Host>()) };
        contain(move || drop(host));
    }
    RV_OK
}
