//! A successful attach or begin owns one matching teardown, even when
//! the Plugin returned a null pointer. Each child keeps its parent alive.

use std::ffi::c_void;
use std::fmt;
use std::sync::Arc;

use runvil_plugin_sys::{
    RV_HOST_ATTACH, RV_HOST_DETACH, RV_OK, RV_RUN_BEGIN, RV_RUN_END, RvAttachArgs, RvCall,
    RvRunBeginArgs, RvStatus, RvVerb,
};
use runvil_types::{Error, ErrorCode};

use crate::plugin::{HostResources, Plugin, new_call, read_resources, zero_str};
use crate::session::{self, Session, size_field};

#[cfg(test)]
#[path = "scope-tests.rs"]
mod tests;

/// One Host's attachment to a loaded Plugin. Dropping its last reference
/// sends `RV_HOST_DETACH` after all runs on this attachment have ended.
pub struct Attachment {
    plugin: Arc<Plugin>,
    plugin_host: *mut c_void,
}

// SAFETY: the contract permits detach on any thread. The pointer is
// opaque to the loader and the Plugin outlives detach.
unsafe impl Send for Attachment {}
// SAFETY: the contract allows simultaneous executions on one attachment.
// Shared references only copy the pointer back into calls to this Plugin.
unsafe impl Sync for Attachment {}

impl fmt::Debug for Attachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Attachment")
            .field("plugin", &self.plugin)
            .finish_non_exhaustive()
    }
}

/// One execution of a Plugin. All of its Packs share this handle.
/// The last reference sends `RV_RUN_END` before releasing the attachment.
pub struct RunHandle {
    host: Arc<Attachment>,
    plugin_run: *mut c_void,
    pub(crate) resources: HostResources,
}

// SAFETY: an execution may end on any thread. Only the Plugin interprets
// the pointer, and the attachment and Plugin outlive the execution.
unsafe impl Send for RunHandle {}
// SAFETY: the contract permits concurrent calls on the same execution.
// The loader only forwards the pointer; the resource readers are Sync.
unsafe impl Sync for RunHandle {}

impl fmt::Debug for RunHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunHandle")
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

impl Plugin {
    /// Attaches a new Host to this Plugin with empty resources (`"{}"`).
    ///
    /// # Errors
    /// Returns the Plugin's refusal, callback misuse or failing status.
    pub fn attach(self: &Arc<Self>) -> Result<Arc<Attachment>, Error> {
        self.attach_with(&HostResources::new())
    }

    /// Attaches a new Host with `resources` read before invoking `RV_HOST_ATTACH`.
    ///
    /// # Errors
    /// Returns a reader failure, refusal, callback misuse or failing status.
    pub fn attach_with(
        self: &Arc<Self>,
        resources: &HostResources,
    ) -> Result<Arc<Attachment>, Error> {
        let resource_text = read_resources(resources)?;
        attach_snapshot(self, &resource_text)
    }
}

/// Attaches a new Host using a pre-read JSON object snapshot so multiple
/// Plugins attached together observe the exact same environment.
///
/// # Errors
/// Returns the Plugin's refusal, callback misuse or failing status.
pub fn attach_snapshot(
    plugin: &Arc<Plugin>,
    resource_text: &str,
) -> Result<Arc<Attachment>, Error> {
    let mut call = RvCall {
        resources: session::rv_str(resource_text),
        ..new_call(RV_HOST_ATTACH, plugin.instance.plugin)
    };
    let (status, session) = session::open(RV_HOST_ATTACH, |ctx| {
        let args = RvAttachArgs {
            size: size_field::<RvAttachArgs>(),
            reserved: 0,
            ctx,
            refuse: session::refuse::<RV_HOST_ATTACH>,
            reserved_settings: zero_str(),
        };
        call.args = (&raw const args).cast();
        // SAFETY: this loaded Plugin owns the entry and instance.
        // The fresh call and arguments live until the entry returns.
        unsafe { (plugin.instance.entry)(&raw mut call) }
    });
    check_scope(plugin, "RV_HOST_ATTACH", status, session)?;
    Ok(Arc::new(Attachment {
        plugin: Arc::clone(plugin),
        plugin_host: call.plugin_host,
    }))
}

impl Attachment {
    fn new_call(&self, verb: RvVerb) -> RvCall {
        RvCall {
            plugin_host: self.plugin_host,
            ..new_call(verb, self.plugin.instance.plugin)
        }
    }

    /// Begins an execution with the resources authorized for its calls.
    ///
    /// # Errors
    /// Returns a reader failure, refusal, callback misuse or failing status.
    pub fn begin_run(self: &Arc<Self>, resources: HostResources) -> Result<Arc<RunHandle>, Error> {
        let resource_text = read_resources(&resources)?;
        begin_run_with_snapshot(self, resources, &resource_text)
    }
}

/// Begins a restore/replay execution sending `"{}"` on `RV_RUN_BEGIN` without
/// calling live readers, while retaining `resources` for any live continuation
/// tool calls executed after recorded playback ends.
///
/// # Errors
/// Returns a refusal, callback misuse or failing status.
pub fn begin_restore_run(
    attachment: &Arc<Attachment>,
    resources: HostResources,
) -> Result<Arc<RunHandle>, Error> {
    begin_run_with_snapshot(attachment, resources, "{}")
}

fn begin_run_with_snapshot(
    attachment: &Arc<Attachment>,
    resources: HostResources,
    resource_text: &str,
) -> Result<Arc<RunHandle>, Error> {
    let mut call = RvCall {
        resources: session::rv_str(resource_text),
        ..attachment.new_call(RV_RUN_BEGIN)
    };
    let (status, session) = session::open(RV_RUN_BEGIN, |ctx| {
        let args = RvRunBeginArgs {
            size: size_field::<RvRunBeginArgs>(),
            reserved: 0,
            ctx,
            refuse: session::refuse::<RV_RUN_BEGIN>,
        };
        call.args = (&raw const args).cast();
        // SAFETY: attachment keeps the successful attachment and loaded
        // Plugin alive. The call and arguments live through the entry.
        unsafe { (attachment.plugin.instance.entry)(&raw mut call) }
    });
    check_scope(&attachment.plugin, "RV_RUN_BEGIN", status, session)?;
    Ok(Arc::new(RunHandle {
        host: Arc::clone(attachment),
        plugin_run: call.plugin_run,
        resources,
    }))
}

fn check_scope(
    plugin: &Plugin,
    verb: &str,
    status: RvStatus,
    session: Session,
) -> Result<(), Error> {
    let message = if let Some(reason) = session.refusal {
        reason
    } else if let Some(misuse) = session.misuse {
        format!("the Plugin {} misused {verb}: {misuse}", plugin.name())
    } else if status != RV_OK {
        format!(
            "the Plugin {} answered {verb} with status {status}",
            plugin.name()
        )
    } else {
        return Ok(());
    };
    Err(Error::from_text(ErrorCode::ToolOther, message))
}

impl RunHandle {
    pub(crate) fn plugin(&self) -> &Arc<Plugin> {
        &self.host.plugin
    }

    pub(crate) fn new_call(&self, verb: RvVerb) -> RvCall {
        RvCall {
            plugin_run: self.plugin_run,
            ..self.host.new_call(verb)
        }
    }
}

impl Drop for RunHandle {
    fn drop(&mut self) {
        let mut call = self.new_call(RV_RUN_END);
        // SAFETY: only a successful begin creates a handle. Every Pack
        // retains it through delete, so this is its unique, final call.
        let _status = session::closed(|| unsafe { (self.plugin().instance.entry)(&raw mut call) });
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        let mut call = self.new_call(RV_HOST_DETACH);
        // SAFETY: only a successful attach creates an attachment. Every
        // run retains it through end, and self still owns the Plugin.
        let _status = session::closed(|| unsafe { (self.plugin.instance.entry)(&raw mut call) });
    }
}
