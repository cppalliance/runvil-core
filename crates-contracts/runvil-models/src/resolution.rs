//! Checks supplied IDs and follows a role to the first assignment.

use crate::ModelRequirements;
use runvil_types::{
    Error, ErrorCode, ErrorFact, ModelBinding, ModelBindingOptions, ModelCatalog, ModelDescriptor,
    ModelId, ModelRole, ModelSelection, RoleAssignment,
};
use std::num::NonZeroU32;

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

pub(crate) fn member_index(role: &ModelRole, offset: usize) -> Result<NonZeroU32, Error> {
    u32::try_from(offset)
        .ok()
        .and_then(|n| n.checked_add(1))
        .and_then(NonZeroU32::new)
        .ok_or_else(|| {
            Error::setup(
                "invalid_value",
                format!("too many members for role `{role}`"),
            )
        })
}

/// Checks assignments against the catalog without discarding their supplied shape.
///
/// Checks `selected_model` only when the explicit default is absent.
/// Scalar capability checks stay with prompt preflight and dispatch.
///
/// # Errors
/// Reports missing IDs, invalid options, list index overflow or a list for
/// `default`. Correct the named assignment before retrying.
pub fn resolve_model_selection(
    catalog: &ModelCatalog,
    selection: &ModelSelection,
) -> Result<(), Error> {
    ModelRequirements::default().check_selection(catalog, selection)
}

impl ModelRequirements {
    pub(crate) fn check_selection(
        &self,
        catalog: &ModelCatalog,
        selection: &ModelSelection,
    ) -> Result<(), Error> {
        for (role, value) in &selection.roles {
            match value {
                RoleAssignment::Scalar(member) => {
                    lookup_catalog_model(catalog, &member.id, Some(role))?;
                    member.options.validate_pending(None).map_err(|mut error| {
                        error.message = format!("role `{role}`: {}", error.message);
                        error
                    })?;
                }
                RoleAssignment::List(_) if role.is_default() => {
                    return Err(Error::setup(
                        "invalid_value",
                        "role `default` requires a scalar assignment",
                    ));
                }
                RoleAssignment::List(members) => {
                    for (offset, member) in members.iter().enumerate() {
                        let index = member_index(role, offset)?;
                        let indexed = |mut error: Error| {
                            let field = error
                                .facts
                                .get(&ErrorFact::Name)
                                .and_then(|value| value.as_str())
                                .filter(|_| error.code != ErrorCode::RequirementsUnmet)
                                .map(|name| format!(".{name}"))
                                .unwrap_or_default();
                            error.message = format!("{role}[{index}]{field}: {}", error.message);
                            if let Some(req) = self.get(role.as_str()) {
                                let site = &req.locations()[0];
                                error = runvil_types::place(error, site.file(), site.line());
                            }
                            error
                        };
                        let info = lookup_catalog_model(catalog, &member.id, Some(role))
                            .map_err(indexed)?;
                        if !member.options.is_empty() {
                            ModelBinding::catalog(info.clone())
                                .with_binding_options(member.options.clone())
                                .effective_options(false)
                                .map_err(indexed)?;
                        }
                    }
                }
            }
        }
        if !selection.roles.contains_key(ModelRole::DEFAULT)
            && let Some(id) = selection.selected_model.as_ref()
        {
            lookup_catalog_model(catalog, id, None)?;
        }
        Ok(())
    }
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
        if let Some(value) = selection.roles.get(current) {
            let member = value.as_scalar()?;
            return Some((
                &member.id,
                (!member.options.is_empty()).then_some(&member.options),
            ));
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
    use runvil_types::ModelRoleMember;
    use std::collections::BTreeMap;

    fn scalar(id: ModelId) -> RoleAssignment<ModelRoleMember> {
        RoleAssignment::Scalar(ModelRoleMember {
            id,
            options: ModelBindingOptions::new(),
        })
    }

    #[test]
    fn list_checks_name_the_offending_member() {
        let id = ModelId::new("test", "active").unwrap();
        let catalog =
            ModelCatalog::new([ModelDescriptor::new(id.clone(), "", None, None)]).unwrap();
        let good = ModelRoleMember {
            id,
            options: ModelBindingOptions::new(),
        };
        let mut selection = ModelSelection::default();
        let role = role("clerks");
        for members in [vec![], vec![good.clone()], vec![good.clone(), good.clone()]] {
            selection
                .roles
                .insert(role.clone(), RoleAssignment::List(members));
            resolve_model_selection(&catalog, &selection).unwrap();
            assert!(assignment(&selection, &role, |_| None).is_none());
        }
        for bad in [
            ModelRoleMember {
                id: ModelId::new("test", "missing").unwrap(),
                ..good.clone()
            },
            ModelRoleMember {
                options: ModelBindingOptions::new().with_effort("off"),
                ..good.clone()
            },
        ] {
            selection
                .roles
                .insert(role.clone(), RoleAssignment::List(vec![good.clone(), bad]));
            let err = resolve_model_selection(&catalog, &selection).unwrap_err();
            assert!(err.message.contains("clerks[2]"), "{err}");
        }
        selection.roles.clear();
        selection
            .roles
            .insert(ModelRole::default_role(), RoleAssignment::List(vec![]));
        assert!(resolve_model_selection(&catalog, &selection).is_err());
    }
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
        resolve_model_selection(&catalog, &empty).expect("empty selection succeeds");
        assert_eq!(assignment(&empty, &default, |_| None), None);
        assert_eq!(assignment(&empty, &writer, |_| None), None);

        let selected_only = ModelSelection {
            selected_model: Some(second.clone()),
            ..ModelSelection::default()
        };
        resolve_model_selection(&catalog, &selected_only).expect("selected model resolves");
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
            roles: BTreeMap::from([(writer.clone(), scalar(first.clone()))]),
        };
        resolve_model_selection(&catalog, &with_writer).expect("writer and default resolve");
        assert_eq!(
            assignment(&with_writer, &editor, |r| fallbacks.get(r)),
            Some((&first, None))
        );
        // Resolution stops at the first bound role in the fallback chain
        // so a bound role with empty options never inherits options from a further fallback.
        let default_opts = ModelBindingOptions::new().with_effort("high");
        let configured = RoleAssignment::Scalar(ModelRoleMember {
            id: second.clone(),
            options: default_opts.clone(),
        });
        let writer_plain = ModelSelection {
            selected_model: None,
            roles: BTreeMap::from([
                (default.clone(), configured.clone()),
                (writer.clone(), scalar(first.clone())),
            ]),
        };
        assert_eq!(
            assignment(&writer_plain, &editor, |r| fallbacks.get(r)),
            Some((&first, None))
        );
        let default_fallback_only = ModelSelection {
            selected_model: None,
            roles: BTreeMap::from([(default.clone(), configured)]),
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
            roles: BTreeMap::from([(judge, scalar(missing))]),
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
