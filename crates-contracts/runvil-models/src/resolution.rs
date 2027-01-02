//! Checks supplied IDs and follows a role to the first assignment.

use runvil_types::{
    Error, ErrorCode, ErrorFact, ModelBindingOptions, ModelCatalog, ModelDescriptor, ModelId,
    ModelRole, ModelSelection,
};
use std::collections::BTreeMap;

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
/// use runvil_models::lookup_catalog_model;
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
/// use runvil_models::resolve_model_selection;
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

// An assignment with empty settings still terminates the search.
pub(crate) fn assignment<'a, 'b>(
    selection: &'a ModelSelection,
    role: &ModelRole,
    fallback_of: impl Fn(&ModelRole) -> Option<&'b ModelRole>,
) -> Option<(&'a ModelId, Option<&'a ModelBindingOptions>)> {
    let mut current = role;
    let mut visited = Vec::new();
    loop {
        if let Some(id) = selection.role_models.get(current) {
            return Some((id, selection.role_options.get(current)));
        }
        if current.is_default()
            && let Some(id) = &selection.selected_model
        {
            return Some((id, None));
        }
        if visited.contains(&current) {
            return None;
        }
        visited.push(current);
        current = fallback_of(current)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn role(name: &str) -> ModelRole {
        ModelRole::new(name).expect("valid static role")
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
        assert_eq!(assignment(&empty, &default, |_| None), None);
        assert_eq!(assignment(&empty, &writer, |_| None), None);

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
        assert_eq!(assignment(&selected_only, &writer, |_| None), None);
        // With explicit fallback to default, selected_model resolves cleanly.
        let fallbacks = BTreeMap::from([
            (editor.clone(), judge.clone()),
            (judge.clone(), writer.clone()),
            (writer.clone(), default.clone()),
        ]);
        assert_eq!(
            assignment(&selected_only, &editor, |r| fallbacks.get(r)),
            Some((&second, None))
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
            assignment(&with_writer, &editor, |r| fallbacks.get(r)),
            Some((&first, None))
        );
        // Resolution stops at the first bound role in the fallback chain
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
            assignment(&writer_plain, &editor, |r| fallbacks.get(r)),
            Some((&first, None))
        );
        let default_fallback_only = ModelSelection {
            selected_model: None,
            role_models: BTreeMap::from([(default.clone(), second.clone())]),
            role_options: BTreeMap::from([(default.clone(), default_opts.clone())]),
        };
        assert_eq!(
            assignment(&default_fallback_only, &editor, |r| fallbacks.get(r)),
            Some((&second, Some(&default_opts)))
        );

        // Cycle guard terminates cleanly on defensive cyclic fallback graphs.
        let cycle = BTreeMap::from([
            (writer.clone(), judge.clone()),
            (judge.clone(), writer.clone()),
        ]);

        assert_eq!(assignment(&empty, &writer, |r| cycle.get(r)), None);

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
