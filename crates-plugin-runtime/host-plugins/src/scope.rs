//! Host attachments (`AttachedPlugins`) and lazy per-Plugin execution scopes (`PluginRun`).

use std::any::Any;
use std::fmt;
use std::future::poll_fn;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::task::Poll;

use host_plugin_loader::{Attachment, RunHandle};
use host_resources::HostResources;
use runvil_plugin::{Pack, PackDescriptor};
use runvil_types::{Error, ErrorCode};
use serde_json::Value;

use crate::set::{PluginSet, PluginSlot, not_found_pack_error};

/// Reason reported when a Pack's `ready` future panics.
const READY_PANICKED: &str = "the Pack panicked in ready";

/// One Host's attachments to the Plugins in a [`PluginSet`].
///
/// Cloning an [`AttachedPlugins`] shares the underlying [`PluginSet`] and
/// per-Plugin [`Attachment`] handles. Dropping the last reference detaches
/// every attached Plugin after all [`PluginRun`]s on it have ended.
#[derive(Clone)]
pub struct AttachedPlugins {
    set: Arc<PluginSet>,
    attachments: Arc<[Result<Arc<Attachment>, Error>]>,
}

impl fmt::Debug for AttachedPlugins {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachedPlugins")
            .field("set", &self.set)
            .finish_non_exhaustive()
    }
}

impl PluginSet {
    /// Attaches every loaded Plugin using the installation's `HostResources`.
    /// Individual Plugin refusals are isolated to that Plugin's Packs.
    #[must_use]
    pub fn attach(self: &Arc<Self>) -> AttachedPlugins {
        self.attach_with(&self.resources)
    }

    /// Attaches every loaded Plugin, supplying `resources` to each
    /// `RV_HOST_ATTACH`. Individual Plugin refusals are isolated to that
    /// Plugin's Packs.
    #[must_use]
    pub fn attach_with(self: &Arc<Self>, resources: &HostResources) -> AttachedPlugins {
        let entries: Vec<_> = match host_plugin_loader::read_resources(resources) {
            Ok(snapshot) => self
                .plugins
                .iter()
                .map(|plugin| host_plugin_loader::attach_snapshot(plugin, &snapshot))
                .collect(),
            Err(error) => self.plugins.iter().map(|_| Err(error.clone())).collect(),
        };
        AttachedPlugins {
            set: Arc::clone(self),
            attachments: entries.into(),
        }
    }

    /// Validates `plugins` against the loaded Plugins and attaches only the
    /// named Plugins as an atomic unit using `resources`.
    ///
    /// Every name in `plugins` must match a single loaded Plugin by name. If
    /// validation or any selected attachment fails, any earlier attachments
    /// opened during this call are dropped immediately and the error is
    /// returned.
    ///
    /// # Errors
    /// Returns a setup or attachment [`Error`] when a Plugin name is unknown
    /// or ambiguous, or a selected Plugin refuses `RV_HOST_ATTACH`.
    pub fn attach_selected(
        self: &Arc<Self>,
        plugins: &[String],
        resources: &HostResources,
    ) -> Result<AttachedPlugins, Error> {
        let selected_set = self.selected_view(plugins)?;
        let snapshot = host_plugin_loader::read_resources(resources)?;
        let mut entries = Vec::with_capacity(selected_set.plugins.len());
        for plugin in &selected_set.plugins {
            entries.push(Ok(host_plugin_loader::attach_snapshot(plugin, &snapshot)?));
        }
        Ok(AttachedPlugins {
            set: selected_set,
            attachments: entries.into(),
        })
    }
}

impl AttachedPlugins {
    /// Returns the [`PluginSet`] view backing these attachments (filtered to
    /// selected Plugins when created with [`PluginSet::attach_selected`]).
    #[must_use]
    pub fn plugin_set(&self) -> &Arc<PluginSet> {
        &self.set
    }

    /// Accepted Packs visible on this attachment in fully qualified name order.
    pub fn packs(&self) -> impl Iterator<Item = &PackDescriptor> {
        self.set.packs()
    }

    /// Checks whether `pack` (`vendor/name` or bare Pack id) is available on
    /// this attachment: `None` when absent, `Some(Ok(descriptor))` when
    /// attached successfully or `Some(Err(reason))` when attachment failed.
    #[must_use]
    pub fn pack_state(&self, pack: &str) -> Option<Result<&PackDescriptor, String>> {
        let installed = self.set.packs.lookup(pack)?;
        Some(
            self.attachments[installed.slot.0]
                .as_ref()
                .map(|_| &installed.info)
                .map_err(ToString::to_string),
        )
    }

    /// Starts a new execution scope over these attachments with `resources`.
    /// Each C Plugin's `RV_RUN_BEGIN` is deferred lazily until a Pack of that
    /// Plugin is opened on the returned [`PluginRun`].
    #[must_use]
    pub fn begin_run(&self, resources: HostResources) -> PluginRun {
        let count = self.attachments.len();
        PluginRun {
            attached: self.clone(),
            resources,
            runs: vec![None; count],
            restore_runs: vec![None; count],
        }
    }
}

/// One execution scope across [`AttachedPlugins`].
///
/// Sibling Packs belonging to the same C Plugin share one lazily started
/// [`RunHandle`] within a [`PluginRun`]. Restored Packs use separate empty-resource
/// runs so replay never reads live `HostResources`. Dropping the [`PluginRun`] and
/// all [`Pack`]s opened from it ends every started Plugin run before releasing the
/// Host attachments.
pub struct PluginRun {
    attached: AttachedPlugins,
    resources: HostResources,
    runs: Vec<Option<Result<Arc<RunHandle>, Error>>>,
    restore_runs: Vec<Option<Result<Arc<RunHandle>, Error>>>,
}

impl fmt::Debug for PluginRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginRun")
            .field("attached", &self.attached)
            .field("resources", &self.resources)
            .finish_non_exhaustive()
    }
}

impl PluginRun {
    /// Opens `pack` (`vendor/name` or bare Pack id) for this run using this
    /// run's `HostResources` and awaits [`Pack::ready`], returning the ready
    /// [`Pack`] instance.
    ///
    /// # Errors
    /// Returns `NotFound` when `pack` is not installed, the attachment or run
    /// error when the owning C Plugin refused `RV_HOST_ATTACH` or
    /// `RV_RUN_BEGIN`, or an error from Pack creation or readiness.
    pub async fn pack(&mut self, pack: &str) -> Result<Arc<dyn Pack>, Error> {
        let instance = self.open_pack(pack, true)?;
        await_ready(&instance).await?;
        Ok(instance)
    }

    /// Opens `pack` (`vendor/name` or bare Pack id) with `resources` captured
    /// once for Pack creation and preparation, without replacing the run's
    /// default `HostResources`, and awaits [`Pack::ready`].
    ///
    /// # Errors
    /// As for [`Self::pack`].
    pub async fn pack_with(
        &mut self,
        pack: &str,
        resources: &HostResources,
    ) -> Result<Arc<dyn Pack>, Error> {
        let instance = self.open_pack_with(pack, true, resources)?;
        await_ready(&instance).await?;
        Ok(instance)
    }

    /// Instantiates `pack` (`vendor/name` or bare Pack id) synchronously
    /// without awaiting [`Pack::ready`], passing `"required"` when `required`
    /// is `true` and `"extra"` when `false` to C Plugins.
    ///
    /// # Errors
    /// Returns `NotFound` for an unknown Pack, or an attachment, run or creation error.
    pub fn open_pack(&mut self, pack: &str, required: bool) -> Result<Arc<dyn Pack>, Error> {
        self.create(pack, required, None)
    }

    /// Instantiates `pack` synchronously with `resources` captured once for
    /// Pack creation and preparation.
    ///
    /// # Errors
    /// As for [`Self::open_pack`].
    pub fn open_pack_with(
        &mut self,
        pack: &str,
        required: bool,
        resources: &HostResources,
    ) -> Result<Arc<dyn Pack>, Error> {
        self.create(pack, required, Some(resources))
    }

    /// Restores `pack` (`vendor/name` or bare Pack id) from `recorded_tools`
    /// and `metadata` without awaiting [`Pack::ready`].
    ///
    /// # Errors
    /// Returns `NotFound` for an unknown Pack, or an attachment, run or restoration error.
    pub fn restore_pack(
        &mut self,
        pack: &str,
        recorded_tools: &[Value],
        metadata: &Value,
    ) -> Result<Arc<dyn Pack>, Error> {
        let (slot, fqn) = self.resolve(pack)?;
        self.restore_run_for_slot(slot)?
            .restore_pack(&fqn, recorded_tools, metadata)
    }

    fn resolve(&self, pack: &str) -> Result<(PluginSlot, Arc<str>), Error> {
        let installed = self
            .attached
            .set
            .packs
            .lookup(pack)
            .ok_or_else(|| not_found_pack_error(pack))?;
        Ok((installed.slot, Arc::clone(&installed.info.fqn)))
    }

    fn run_for_slot(&mut self, PluginSlot(index): PluginSlot) -> Result<&Arc<RunHandle>, Error> {
        let attachment = self.attached.attachments[index]
            .as_ref()
            .map_err(Clone::clone)?;
        let resources = &self.resources;
        self.runs[index]
            .get_or_insert_with(|| attachment.begin_run(resources.clone()))
            .as_ref()
            .map_err(Clone::clone)
    }

    fn restore_run_for_slot(
        &mut self,
        PluginSlot(index): PluginSlot,
    ) -> Result<&Arc<RunHandle>, Error> {
        let attachment = self.attached.attachments[index]
            .as_ref()
            .map_err(Clone::clone)?;
        let resources = &self.resources;
        self.restore_runs[index]
            .get_or_insert_with(|| {
                host_plugin_loader::begin_restore_run(attachment, resources.clone())
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    fn create(
        &mut self,
        pack: &str,
        required: bool,
        resources: Option<&HostResources>,
    ) -> Result<Arc<dyn Pack>, Error> {
        let (slot, fqn) = self.resolve(pack)?;
        let run = self.run_for_slot(slot)?;
        match (required, resources) {
            (true, Some(res)) => run.new_pack_with(&fqn, res),
            (true, None) => run.new_pack(&fqn),
            (false, Some(res)) => run.extra_pack_with(&fqn, res),
            (false, None) => run.extra_pack(&fqn),
        }
    }
}

/// Awaits `pack.ready()`, catching panics during both future construction and
/// polling and turning them into a `ToolOther` [`Error`].
///
/// # Errors
/// Returns `pack.ready()`'s error, or a `ToolOther` error if `ready` panics.
pub async fn await_ready(pack: &Arc<dyn Pack>) -> Result<(), Error> {
    let mut ready = match catch_unwind(AssertUnwindSafe(|| pack.ready())) {
        Ok(ready) => ready,
        Err(panic) => {
            tracing::error!(panic = panic_message(&*panic), "Pack panicked in ready");
            return Err(Error::from_text(ErrorCode::ToolOther, READY_PANICKED));
        }
    };
    poll_fn(
        |cx| match catch_unwind(AssertUnwindSafe(|| ready.as_mut().poll(cx))) {
            Ok(Poll::Ready(result)) => Poll::Ready(result),
            Ok(Poll::Pending) => Poll::Pending,
            Err(panic) => {
                tracing::error!(panic = panic_message(&*panic), "Pack panicked in ready");
                Poll::Ready(Err(Error::from_text(ErrorCode::ToolOther, READY_PANICKED)))
            }
        },
    )
    .await
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.as_str()
    } else {
        "Box<dyn Any>"
    }
}
