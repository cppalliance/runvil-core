//! List configured models and ask one for a reply.

use std::collections::BTreeMap;

use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, ModelCatalog, ModelDescriptor, ModelId, ModelRole,
    ModelSelection, StreamEventSink,
};

use crate::{InferenceRequest, InferenceResponse};

/// Looks up `id` in `catalog` and reports a structured `RequirementsUnmet`
/// error when absent.
///
/// # Errors
/// Returns [`Error`] with [`ErrorCode::RequirementsUnmet`],
/// [`ErrorFact::Name`] set to `<server>/<name>`, and [`ErrorFact::Reason`] set
/// to `"model_absent"` when `id` is not present in `catalog`.
///
/// # Examples
/// ```text
/// let id = ModelId::new("local", "alpha")?;
/// let catalog = ModelCatalog::new([ModelDescriptor::new(id.clone(), "Alpha", None, None)])?;
/// let info = lookup_catalog_model(&catalog, &id, Some(ModelRole::Default))?;
/// assert_eq!(info.id(), &id);
/// ```
pub fn lookup_catalog_model<'a>(
    catalog: &'a ModelCatalog,
    id: &ModelId,
    role: Option<ModelRole>,
) -> Result<&'a ModelDescriptor, Error> {
    catalog.get(id).ok_or_else(|| {
        let label = format!("{}/{}", id.server(), id.name());
        let code = ErrorCode::RequirementsUnmet;
        let msg = match role {
            Some(r) => format!(
                "the model `{label}` requested for role `{}` is absent from the fetched catalog",
                r.as_str()
            ),
            None => format!("the selected model `{label}` is absent from the fetched catalog"),
        };
        let mut error = Error::new(code, msg, code.prose());
        error.facts.insert(ErrorFact::Name, label.into());
        error.facts.insert(ErrorFact::Reason, "model_absent".into());
        error
    })
}

/// Resolves every bound role in `selection` against `catalog`.
///
/// Copies each explicit binding from `selection.role_models`, then binds
/// [`ModelRole::Default`] from `selection.selected_model` when `Default` is
/// absent. Leaves [`ModelRole::Default`] unbound when neither is set; never
/// falls back to the first catalog entry.
///
/// # Errors
/// Returns [`Error`] with [`ErrorCode::RequirementsUnmet`] if any bound role
/// or `selected_model` names a [`ModelId`] absent from `catalog`.
///
/// # Examples
/// ```text
/// let id = ModelId::new("local", "alpha")?;
/// let catalog = ModelCatalog::new([ModelDescriptor::new(id.clone(), "Alpha", None, None)])?;
/// let selection = ModelSelection {
///     selected_model: Some(id.clone()),
///     ..ModelSelection::default()
/// };
/// let resolved = resolve_model_selection(&catalog, &selection)?;
/// assert_eq!(resolved[&ModelRole::Default].id(), &id);
/// assert!(resolve_model_selection(&catalog, &ModelSelection::default())?.is_empty());
/// ```
pub fn resolve_model_selection(
    catalog: &ModelCatalog,
    selection: &ModelSelection,
) -> Result<BTreeMap<ModelRole, ModelDescriptor>, Error> {
    let mut resolved = BTreeMap::new();
    for (&role, id) in &selection.role_models {
        resolved.insert(role, lookup_catalog_model(catalog, id, Some(role))?.clone());
    }
    if let std::collections::btree_map::Entry::Vacant(slot) = resolved.entry(ModelRole::Default)
        && let Some(id) = selection.selected_model.as_ref()
    {
        slot.insert(lookup_catalog_model(catalog, id, None)?.clone());
    }
    Ok(resolved)
}

/// Returns the [`ModelId`] assigned to `role`, falling back to
/// [`ModelRole::Default`] and then `selection.selected_model`.
///
/// Returns `None` when none of those bindings is present.
///
/// # Examples
/// ```text
/// let id = ModelId::new("local", "alpha")?;
/// let selection = ModelSelection {
///     selected_model: Some(id.clone()),
///     ..ModelSelection::default()
/// };
/// assert_eq!(resolve_role_id(&selection, ModelRole::Fast), Some(&id));
/// assert_eq!(resolve_role_id(&ModelSelection::default(), ModelRole::Default), None);
/// ```
#[must_use]
pub fn resolve_role_id(selection: &ModelSelection, role: ModelRole) -> Option<&ModelId> {
    selection
        .role_models
        .get(&role)
        .or_else(|| selection.role_models.get(&ModelRole::Default))
        .or(selection.selected_model.as_ref())
}

/// The interface the Harness or a standalone caller uses to list models and
/// request one reply at a time.
///
/// Implement it to connect a model service. Return configured choices from
/// memory, advertise whether you can stream previews, and return the finished
/// response from [`Self::infer`]. The Harness polls your futures as part of the
/// run. They must own their data, be safe to move between threads, and avoid
/// blocking the thread that polls them.
pub trait InferenceBroker: Send + Sync {
    /// Returns the broker's configured choices for run setup. The default
    /// leaves the selection and role map empty.
    ///
    /// This synchronous snapshot must come from memory alone, even for a
    /// replay. Keep credential lookup, discovery and transport setup out
    /// of this method.
    fn model_selection(&self) -> ModelSelection {
        ModelSelection::default()
    }

    /// Returns the ordered catalog from memory. The Host handles provider
    /// discovery and credential lookup before configuring the broker.
    fn catalog(&self) -> ModelCatalog;

    /// Tells whether the broker can deliver previews while a reply forms.
    fn supports_streaming(&self) -> bool;

    /// Runs one model round and returns the finished reply.
    ///
    /// A streaming broker delivers previews inline, one at a time, in order
    /// and only until the future ends or is dropped. The callback returns
    /// promptly without re-entering the broker. Only a successful final
    /// response provides actionable calls. Round identity stays local.
    fn infer(
        &self,
        request: InferenceRequest,
        on_event: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>>;
}

/// A broker for running prompts that do their work without a model.
///
/// It lists an empty catalog. With the default setup a prompt can run until it
/// asks for a model, which fails with
/// [`ModelRequired`](runvil_types::ErrorCode::ModelRequired). Selecting a specific
/// model fails setup with
/// [`RequirementsUnmet`](runvil_types::ErrorCode::RequirementsUnmet). A direct
/// inference call returns [`Unavailable`](runvil_types::ErrorCode::Unavailable)
/// without sending previews. The future returned by [`Self::infer`] is
/// ready the first time you poll it.
#[derive(Debug)]
pub struct OfflineBroker;

impl InferenceBroker for OfflineBroker {
    fn catalog(&self) -> ModelCatalog {
        ModelCatalog::empty()
    }

    fn supports_streaming(&self) -> bool {
        false
    }

    fn infer(
        &self,
        _request: InferenceRequest,
        _on_event: Option<StreamEventSink>,
    ) -> BoxFuture<'static, Result<InferenceResponse, Error>> {
        Box::pin(async { Err(Error::unavailable()) })
    }
}

#[cfg(test)]
mod tests {
    use std::task::{Context, Poll, Waker};

    use super::*;
    use runvil_types::{ErrorCode, ModelId, phrase};

    fn poll_ready<T>(mut future: BoxFuture<'static, T>) -> T {
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("future was not ready at the first poll"),
        }
    }

    #[test]
    fn the_offline_broker_has_an_empty_selection_and_catalog() {
        let selection = OfflineBroker.model_selection();
        assert!(selection.selected_model.is_none());
        assert!(selection.role_models.is_empty());
        assert_eq!(OfflineBroker.catalog(), ModelCatalog::empty());
    }

    #[test]
    fn the_offline_broker_refuses_a_round_as_unavailable_at_the_first_poll() {
        let request = InferenceRequest::prompt(
            ModelId::new("test", "m").expect("a literal model name is valid"),
            "hi",
        );
        let error = poll_ready(OfflineBroker.infer(request, None))
            .expect_err("the offline broker refuses every round");
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert_eq!(error.prose, phrase(ErrorCode::Unavailable));
    }

    #[test]
    fn the_offline_broker_says_it_does_not_stream() {
        assert!(!OfflineBroker.supports_streaming());
    }

    #[test]
    fn selection_resolution_leaves_unbound_catalog_entries_unselected() {
        let first = ModelId::new("test", "first").expect("valid first id");
        let second = ModelId::new("test", "second").expect("valid second id");
        let catalog = ModelCatalog::new([
            ModelDescriptor::new(first.clone(), "First", None, None),
            ModelDescriptor::new(second.clone(), "Second", None, None),
        ])
        .expect("distinct model ids");

        let empty = ModelSelection::default();
        assert!(
            resolve_model_selection(&catalog, &empty)
                .expect("empty selection succeeds")
                .is_empty()
        );
        assert_eq!(resolve_role_id(&empty, ModelRole::Default), None);
        assert_eq!(resolve_role_id(&empty, ModelRole::Fast), None);

        let selected_only = ModelSelection {
            selected_model: Some(second.clone()),
            role_models: BTreeMap::new(),
        };
        let resolved =
            resolve_model_selection(&catalog, &selected_only).expect("selected model resolves");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[&ModelRole::Default].id(), &second);
        assert_eq!(
            resolve_role_id(&selected_only, ModelRole::Fast),
            Some(&second)
        );

        let with_default = ModelSelection {
            selected_model: Some(second.clone()),
            role_models: BTreeMap::from([
                (ModelRole::Default, first.clone()),
                (ModelRole::Fast, second.clone()),
            ]),
        };
        let resolved =
            resolve_model_selection(&catalog, &with_default).expect("default role overrides");
        assert_eq!(resolved[&ModelRole::Default].id(), &first);
        assert_eq!(resolved[&ModelRole::Fast].id(), &second);
        assert_eq!(
            resolve_role_id(&with_default, ModelRole::Default),
            Some(&first)
        );
        assert_eq!(
            resolve_role_id(&with_default, ModelRole::Strong),
            Some(&first)
        );
        assert_eq!(
            resolve_role_id(&with_default, ModelRole::Fast),
            Some(&second)
        );

        let missing = ModelId::new("test", "missing").expect("valid missing id");
        let bad = ModelSelection {
            selected_model: None,
            role_models: BTreeMap::from([(ModelRole::Strong, missing)]),
        };
        let err = resolve_model_selection(&catalog, &bad).expect_err("absent role fails");
        assert_eq!(err.code, ErrorCode::RequirementsUnmet);
        assert_eq!(
            err.facts.get(&ErrorFact::Name),
            Some(&serde_json::json!("test/missing"))
        );
        assert_eq!(
            err.facts.get(&ErrorFact::Reason),
            Some(&serde_json::json!("model_absent"))
        );
        assert!(err.message.contains("strong"));
    }
}
