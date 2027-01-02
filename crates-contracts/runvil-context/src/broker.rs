//! List configured models and ask one for a reply.

use std::collections::BTreeMap;

use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, ModelBindingOptions, ModelCatalog, ModelDescriptor,
    ModelId, ModelRole, ModelSelection, StreamEventSink,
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
/// use runvil_context::lookup_catalog_model;
/// use runvil_types::{ModelCatalog, ModelDescriptor, ModelId, ModelRole};
///
/// let id = ModelId::new("local", "alpha")?;
/// let catalog = ModelCatalog::new([ModelDescriptor::new(id.clone(), "Alpha", None, None)])?;
/// let role = ModelRole::default_role();
/// let info = lookup_catalog_model(&catalog, &id, Some(&role))?;
/// assert_eq!(info.id(), &id);
/// ```
pub fn lookup_catalog_model<'a>(
    catalog: &'a ModelCatalog,
    id: &ModelId,
    role: Option<&ModelRole>,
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
/// `"default"` from `selection.selected_model` when `"default"` is absent.
/// Leaves `"default"` unbound when neither is set; never falls back to the
/// first catalog entry.
///
/// # Errors
/// Returns [`Error`] with [`ErrorCode::RequirementsUnmet`] if any bound role
/// or `selected_model` names a [`ModelId`] absent from `catalog`.
///
/// # Examples
/// ```text
/// use runvil_context::resolve_model_selection;
/// use runvil_types::{ModelCatalog, ModelDescriptor, ModelId, ModelRole, ModelSelection};
///
/// let id = ModelId::new("local", "alpha")?;
/// let catalog = ModelCatalog::new([ModelDescriptor::new(id.clone(), "Alpha", None, None)])?;
/// let selection = ModelSelection {
///     selected_model: Some(id.clone()),
///     ..ModelSelection::default()
/// };
/// let resolved = resolve_model_selection(&catalog, &selection)?;
/// assert_eq!(resolved[&ModelRole::default_role()].id(), &id);
/// assert!(resolve_model_selection(&catalog, &ModelSelection::default())?.is_empty());
/// ```
pub fn resolve_model_selection(
    catalog: &ModelCatalog,
    selection: &ModelSelection,
) -> Result<BTreeMap<ModelRole, ModelDescriptor>, Error> {
    let mut resolved = BTreeMap::new();
    for (role, id) in &selection.role_models {
        resolved.insert(
            role.clone(),
            lookup_catalog_model(catalog, id, Some(role))?.clone(),
        );
    }
    if let std::collections::btree_map::Entry::Vacant(slot) =
        resolved.entry(ModelRole::default_role())
        && let Some(id) = selection.selected_model.as_ref()
    {
        slot.insert(lookup_catalog_model(catalog, id, None)?.clone());
    }
    Ok(resolved)
}

/// Walks `start` and its declared fallback chain with cycle protection,
/// returning the first value yielded by `lookup`.
fn resolve_with_fallback<'a, 'b, T>(
    start: &ModelRole,
    lookup: impl Fn(&ModelRole) -> Option<&'a T>,
    fallback_of: impl Fn(&ModelRole) -> Option<&'b ModelRole>,
) -> Option<&'a T> {
    if let Some(found) = lookup(start) {
        return Some(found);
    }
    let mut visited = vec![start.as_str()];
    let mut current = fallback_of(start)?;
    loop {
        if let Some(found) = lookup(current) {
            return Some(found);
        }
        if visited.contains(&current.as_str()) {
            return None;
        }
        visited.push(current.as_str());
        current = fallback_of(current)?;
    }
}

/// Returns the [`ModelId`] assigned to `role` or its declared fallback chain.
///
/// Checks `selection.role_models` for each role in the chain, consulting
/// `selection.selected_model` only when visiting `"default"`. Declared
/// non-default roles never fall back implicitly to `"default"`.
///
/// # Examples
/// ```text
/// use std::collections::BTreeMap;
///
/// use runvil_context::resolve_role_id;
/// use runvil_types::{ModelId, ModelRole, ModelSelection};
///
/// let id = ModelId::new("local", "alpha")?;
/// let writer = ModelRole::new("writer")?;
/// let judge = ModelRole::new("judge")?;
/// let selection = ModelSelection {
///     selected_model: None,
///     role_models: BTreeMap::from([(writer.clone(), id.clone())]),
///     ..ModelSelection::default()
/// };
/// let fallbacks = BTreeMap::from([(judge.clone(), writer.clone())]);
/// assert_eq!(
///     resolve_role_id(&selection, &judge, |r| fallbacks.get(r)),
///     Some(&id)
/// );
/// assert_eq!(
///     resolve_role_id(&selection, &judge, |_| None),
///     None
/// );
/// ```
#[must_use]
pub fn resolve_role_id<'a, 'b>(
    selection: &'a ModelSelection,
    role: &ModelRole,
    fallback_of: impl Fn(&ModelRole) -> Option<&'b ModelRole>,
) -> Option<&'a ModelId> {
    resolve_with_fallback(
        role,
        |current| {
            selection.role_models.get(current).or_else(|| {
                current
                    .is_default()
                    .then_some(selection.selected_model.as_ref())
                    .flatten()
            })
        },
        fallback_of,
    )
}

/// Returns the caller-supplied [`ModelBindingOptions`] for whichever role in
/// `role`'s fallback chain supplies its binding, or `None` when unbound or
/// bound without caller options.
///
/// Stops at the first bound role in `role` and its declared `fallback_of`
/// chain so a bound role with empty options never inherits options from a
/// further fallback target.
///
/// # Examples
/// ```text
/// use std::collections::BTreeMap;
///
/// use runvil_context::resolve_role_options;
/// use runvil_types::{ModelBindingOptions, ModelId, ModelRole, ModelSelection};
///
/// let id = ModelId::new("local", "alpha")?;
/// let writer = ModelRole::new("writer")?;
/// let judge = ModelRole::new("judge")?;
/// let opts = ModelBindingOptions::new().with_effort("high");
/// let selection = ModelSelection {
///     selected_model: None,
///     role_models: BTreeMap::from([(writer.clone(), id)]),
///     role_options: BTreeMap::from([(writer.clone(), opts.clone())]),
/// };
/// let fallbacks = BTreeMap::from([(judge.clone(), writer.clone())]);
/// assert_eq!(
///     resolve_role_options(&selection, &judge, |r| fallbacks.get(r)),
///     Some(&opts)
/// );
/// ```
#[must_use]
pub fn resolve_role_options<'a, 'b>(
    selection: &'a ModelSelection,
    role: &ModelRole,
    fallback_of: impl Fn(&ModelRole) -> Option<&'b ModelRole>,
) -> Option<&'a ModelBindingOptions> {
    let check_role = |current: &ModelRole| -> Option<Option<&'a ModelBindingOptions>> {
        if selection.role_models.contains_key(current) {
            Some(selection.role_options.get(current))
        } else if current.is_default() && selection.selected_model.is_some() {
            Some(None)
        } else {
            None
        }
    };
    if let Some(found) = check_role(role) {
        return found;
    }
    let mut visited = vec![role.as_str()];
    let mut current = fallback_of(role)?;
    loop {
        if let Some(found) = check_role(current) {
            return found;
        }
        if visited.contains(&current.as_str()) {
            return None;
        }
        visited.push(current.as_str());
        current = fallback_of(current)?;
    }
}

/// Returns the resolved [`ModelDescriptor`] assigned to `role` or its declared
/// fallback chain.
///
/// Declared non-default roles never fall back implicitly to `"default"`.
///
/// # Examples
/// ```text
/// use std::collections::BTreeMap;
///
/// use runvil_context::resolve_role_descriptor;
/// use runvil_types::{ModelDescriptor, ModelId, ModelRole};
///
/// let id = ModelId::new("local", "alpha")?;
/// let desc = ModelDescriptor::new(id, "Alpha", None, None);
/// let writer = ModelRole::new("writer")?;
/// let judge = ModelRole::new("judge")?;
/// let roles = BTreeMap::from([(writer.clone(), desc.clone())]);
/// let fallbacks = BTreeMap::from([(judge.clone(), writer.clone())]);
/// assert_eq!(
///     resolve_role_descriptor(&roles, &judge, |r| fallbacks.get(r)),
///     Some(&desc)
/// );
/// ```
#[must_use]
pub fn resolve_role_descriptor<'a, 'b>(
    roles: &'a BTreeMap<ModelRole, ModelDescriptor>,
    role: &ModelRole,
    fallback_of: impl Fn(&ModelRole) -> Option<&'b ModelRole>,
) -> Option<&'a ModelDescriptor> {
    resolve_with_fallback(role, |current| roles.get(current), fallback_of)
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

    use runvil_types::{ErrorCode, ModelId, phrase};

    use super::*;

    fn role(name: &str) -> ModelRole {
        ModelRole::new(name).expect("valid static role")
    }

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
    fn selection_resolution_leaves_unbound_roles_unselected_without_declared_fallback() {
        let first = ModelId::new("test", "first").expect("valid first id");
        let second = ModelId::new("test", "second").expect("valid second id");
        let catalog = ModelCatalog::new([
            ModelDescriptor::new(first.clone(), "First", None, None),
            ModelDescriptor::new(second.clone(), "Second", None, None),
        ])
        .expect("distinct model ids");

        let default = ModelRole::default_role();
        let writer = role("writer");
        let judge = role("judge");
        let editor = role("editor");

        let empty = ModelSelection::default();
        assert!(
            resolve_model_selection(&catalog, &empty)
                .expect("empty selection succeeds")
                .is_empty()
        );
        assert_eq!(resolve_role_id(&empty, &default, |_| None), None);
        assert_eq!(resolve_role_id(&empty, &writer, |_| None), None);

        let selected_only = ModelSelection {
            selected_model: Some(second.clone()),
            role_models: BTreeMap::new(),
            ..ModelSelection::default()
        };
        let resolved =
            resolve_model_selection(&catalog, &selected_only).expect("selected model resolves");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[&default].id(), &second);
        // Without explicit fallback, non-default roles do not inherit default.
        assert_eq!(resolve_role_id(&selected_only, &writer, |_| None), None);
        // With explicit fallback to default, selected_model resolves cleanly.
        let fallbacks = BTreeMap::from([
            (editor.clone(), judge.clone()),
            (judge.clone(), writer.clone()),
            (writer.clone(), default.clone()),
        ]);
        assert_eq!(
            resolve_role_id(&selected_only, &editor, |r| fallbacks.get(r)),
            Some(&second)
        );
        assert_eq!(
            resolve_role_descriptor(&resolved, &editor, |r| fallbacks.get(r))
                .map(ModelDescriptor::id),
            Some(&second)
        );

        let with_writer = ModelSelection {
            selected_model: Some(second.clone()),
            role_models: BTreeMap::from([(writer.clone(), first.clone())]),
            ..ModelSelection::default()
        };
        let resolved =
            resolve_model_selection(&catalog, &with_writer).expect("writer and default resolve");
        assert_eq!(resolved[&default].id(), &second);
        assert_eq!(resolved[&writer].id(), &first);
        assert_eq!(
            resolve_role_id(&with_writer, &editor, |r| fallbacks.get(r)),
            Some(&first)
        );
        assert_eq!(
            resolve_role_descriptor(&resolved, &judge, |r| fallbacks.get(r))
                .map(ModelDescriptor::id),
            Some(&first)
        );

        // `resolve_role_options` stops at the first bound role in the fallback chain
        // so a bound role with empty options never inherits options from a further fallback.
        let default_opts = ModelBindingOptions::new().with_effort("high");
        let writer_plain = ModelSelection {
            selected_model: None,
            role_models: BTreeMap::from([
                (default.clone(), second.clone()),
                (writer.clone(), first.clone()),
            ]),
            role_options: BTreeMap::from([(default.clone(), default_opts.clone())]),
        };
        assert_eq!(
            resolve_role_options(&writer_plain, &editor, |r| fallbacks.get(r)),
            None
        );
        let default_fallback_only = ModelSelection {
            selected_model: None,
            role_models: BTreeMap::from([(default.clone(), second.clone())]),
            role_options: BTreeMap::from([(default.clone(), default_opts.clone())]),
        };
        assert_eq!(
            resolve_role_options(&default_fallback_only, &editor, |r| fallbacks.get(r)),
            Some(&default_opts)
        );

        // Cycle guard terminates cleanly on defensive cyclic fallback graphs.
        let cycle = BTreeMap::from([
            (writer.clone(), judge.clone()),
            (judge.clone(), writer.clone()),
        ]);
        assert_eq!(resolve_role_id(&empty, &writer, |r| cycle.get(r)), None);
        assert_eq!(
            resolve_role_options(&empty, &writer, |r| cycle.get(r)),
            None
        );
        assert_eq!(
            resolve_role_descriptor(&BTreeMap::new(), &writer, |r| cycle.get(r)),
            None
        );

        let missing = ModelId::new("test", "missing").expect("valid missing id");
        let bad = ModelSelection {
            selected_model: None,
            role_models: BTreeMap::from([(judge, missing)]),
            ..ModelSelection::default()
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
        assert!(err.message.contains("judge"));
    }
}
