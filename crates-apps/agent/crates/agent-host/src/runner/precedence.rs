//! Single owner of Host role-to-deployment precedence across request, workspace, and Host defaults.

use std::collections::BTreeMap;

use runvil_types::{Error, ErrorCode, ErrorFact, ModelRole, ModelSelection, with_fact};

/// Provenance of one resolved role or default model binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BindingOrigin {
    /// Explicit per-run `--role <name>=<slug>` or MCP `roles` entry.
    RequestRole,
    /// Explicit per-run `--model <slug>` or MCP `model` override.
    RequestModel,
    /// Workspace `runvil.toml` `[models]` entry.
    Workspace,
    /// Host startup default (`RUNVIL_MODEL` or `SharedRuntime` startup default).
    HostDefault,
    /// Credential-store role binding saved via `runvil models role`.
    Stored,
    /// Selection reported by a running `runvil serve` daemon via `GET /v1/models`.
    Daemon,
}

/// Whether a failure resolving a binding aborts setup or lets the binding be skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BindingRequirement {
    /// An invalid route or missing credential fails run setup immediately.
    Mandatory,
    /// An unavailable secondary role is skipped so healthy bindings can still run.
    Optional,
}

/// One resolved `<endpoint>/<model>` binding together with its provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RoleBinding {
    /// Raw `<endpoint>/<model>` selector string.
    pub(super) slug: String,
    /// Which precedence layer supplied this binding.
    pub(super) origin: BindingOrigin,
}

impl RoleBinding {
    /// Returns whether resolving this binding for `role` is mandatory or optional.
    #[must_use]
    pub(super) const fn requirement(&self, role: ModelRole) -> BindingRequirement {
        match self.origin {
            BindingOrigin::RequestRole
            | BindingOrigin::RequestModel
            | BindingOrigin::Workspace
            | BindingOrigin::HostDefault => BindingRequirement::Mandatory,
            BindingOrigin::Stored | BindingOrigin::Daemon => match role {
                ModelRole::Default => BindingRequirement::Mandatory,
                ModelRole::Strong | ModelRole::Small | ModelRole::Fast | ModelRole::Creative => {
                    BindingRequirement::Optional
                }
            },
        }
    }
}

/// Unmerged role and default layers supplied to [`resolve_role_bindings`].
#[derive(Debug, Default)]
pub(super) struct RoleLayers<'a> {
    /// Explicit per-run `--model` or MCP `model` override.
    pub(super) request_model: Option<&'a str>,
    /// Explicit per-run `--role` or MCP `roles` map.
    pub(super) request_roles: Option<&'a BTreeMap<String, String>>,
    /// Workspace `runvil.toml` `[models]` map.
    pub(super) workspace_roles: Option<&'a BTreeMap<String, String>>,
    /// Host startup default (`RUNVIL_MODEL` or `SharedRuntime` startup default).
    pub(super) host_default_model: Option<&'a str>,
    /// Stored credential-store roles (`runvil models role`).
    pub(super) stored_roles: Option<&'a BTreeMap<String, String>>,
    /// Selection reported by `runvil serve` (`GET /v1/models`).
    pub(super) daemon_selection: Option<&'a ModelSelection>,
}

/// Canonical role and default bindings resolved from [`RoleLayers`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ResolvedRoleBindings {
    /// Default model supplied via `--model`, `RUNVIL_MODEL`, or daemon `selected_model`.
    pub(super) selected_model: Option<RoleBinding>,
    /// Explicit role bindings keyed by [`ModelRole`].
    pub(super) role_models: BTreeMap<ModelRole, RoleBinding>,
}

impl ResolvedRoleBindings {
    /// Returns every bound selector string (selected model first, then roles in `ModelRole` order).
    pub(super) fn all_slugs(&self) -> impl Iterator<Item = &str> {
        self.selected_model
            .iter()
            .map(|binding| binding.slug.as_str())
            .chain(
                self.role_models
                    .values()
                    .map(|binding| binding.slug.as_str()),
            )
    }

    /// Renders the merged bindings as a flat role-name to selector map for workspace inspection.
    #[must_use]
    pub(super) fn into_string_map(self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for (role, binding) in self.role_models {
            out.insert(role.as_str().to_owned(), binding.slug);
        }
        if let Some(selected) = self.selected_model {
            out.entry(String::from("default")).or_insert(selected.slug);
        }
        out
    }
}

/// Parses a raw role-name map into validated [`ModelRole`] entries, skipping blank values.
///
/// # Errors
/// Returns a `provider_config` setup [`Error`] when any non-blank entry names an unknown role.
pub(super) fn parse_role_entries(
    raw_roles: &BTreeMap<String, String>,
) -> Result<Vec<(ModelRole, String)>, Error> {
    let mut out = Vec::with_capacity(raw_roles.len());
    for (role_str, target) in raw_roles {
        let trimmed_target = target.trim();
        if trimmed_target.is_empty() {
            continue;
        }
        let Some(role) = ModelRole::ALL
            .into_iter()
            .find(|r| r.as_str().eq_ignore_ascii_case(role_str.trim()))
        else {
            let err = Error::setup(
                "provider_config",
                format!(
                    "unknown model role `{role_str}` (expected default, strong, small, fast, or creative)"
                ),
            )
            .with_prose(ErrorCode::InvalidValue.prose());
            return Err(with_fact(err, ErrorFact::Reason, "provider_config"));
        };
        out.push((role, trimmed_target.to_owned()));
    }
    Ok(out)
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|value| !value.is_empty())
}

/// Resolves effective role and default bindings in strict precedence order:
///
/// - `default`: `request --role default` -> `request --model` -> `workspace [models].default`
///   -> `RUNVIL_MODEL` / Host default -> `stored default` -> `daemon default`
/// - non-default roles: `request --role <r>` -> `workspace [models].<r>` -> `stored <r>`
///   -> `daemon <r>`
///
/// # Errors
/// Returns a `provider_config` setup [`Error`] if any map contains an unknown role name.
pub(super) fn resolve_role_bindings(
    layers: &RoleLayers<'_>,
) -> Result<ResolvedRoleBindings, Error> {
    let request_roles = layers
        .request_roles
        .map(parse_role_entries)
        .transpose()?
        .unwrap_or_default();
    let workspace_roles = layers
        .workspace_roles
        .map(parse_role_entries)
        .transpose()?
        .unwrap_or_default();
    let stored_roles = layers
        .stored_roles
        .map(parse_role_entries)
        .transpose()?
        .unwrap_or_default();

    let mut resolved = ResolvedRoleBindings::default();

    // 1. Request layer: explicit `--model` and `--role` overrides.
    if let Some(slug) = non_empty_trimmed(layers.request_model) {
        resolved.selected_model = Some(RoleBinding {
            slug: slug.to_owned(),
            origin: BindingOrigin::RequestModel,
        });
    }
    for (role, slug) in request_roles {
        resolved.role_models.insert(
            role,
            RoleBinding {
                slug,
                origin: BindingOrigin::RequestRole,
            },
        );
    }

    // 2. Workspace layer (`runvil.toml` `[models]`).
    // Explicit request `--model` or `--role default` beats workspace `default`.
    for (role, slug) in workspace_roles {
        if role == ModelRole::Default && resolved.selected_model.is_some() {
            continue;
        }
        resolved.role_models.entry(role).or_insert(RoleBinding {
            slug,
            origin: BindingOrigin::Workspace,
        });
    }

    // 3. Host default layer: `RUNVIL_MODEL` / startup default beats stored/daemon `default`,
    //    never overriding an explicit request or workspace `default`.
    let has_default =
        resolved.selected_model.is_some() || resolved.role_models.contains_key(&ModelRole::Default);
    if !has_default && let Some(slug) = non_empty_trimmed(layers.host_default_model) {
        resolved.selected_model = Some(RoleBinding {
            slug: slug.to_owned(),
            origin: BindingOrigin::HostDefault,
        });
    }

    // 4. Stored credential-store roles (`runvil models role`).
    let has_default =
        resolved.selected_model.is_some() || resolved.role_models.contains_key(&ModelRole::Default);
    for (role, slug) in stored_roles {
        if role == ModelRole::Default && has_default {
            continue;
        }
        resolved.role_models.entry(role).or_insert(RoleBinding {
            slug,
            origin: BindingOrigin::Stored,
        });
    }

    // 5. Daemon selection defaults (`GET /v1/models`).
    if let Some(daemon) = layers.daemon_selection {
        let has_default = resolved.selected_model.is_some()
            || resolved.role_models.contains_key(&ModelRole::Default);
        for (&role, id) in &daemon.role_models {
            if role == ModelRole::Default && has_default {
                continue;
            }
            resolved
                .role_models
                .entry(role)
                .or_insert_with(|| RoleBinding {
                    slug: format!("{}/{}", id.server(), id.name()),
                    origin: BindingOrigin::Daemon,
                });
        }
        let has_default = resolved.selected_model.is_some()
            || resolved.role_models.contains_key(&ModelRole::Default);
        if !has_default && let Some(id) = daemon.selected_model.as_ref() {
            resolved.selected_model = Some(RoleBinding {
                slug: format!("{}/{}", id.server(), id.name()),
                origin: BindingOrigin::Daemon,
            });
        }
    }

    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use runvil_types::ModelId;

    use super::*;

    fn id(server: &str, name: &str) -> ModelId {
        ModelId::new(server, name).expect("valid static model id")
    }

    #[test]
    fn precedence_matrix_orders_request_workspace_host_default_stored_and_daemon() {
        let daemon = ModelSelection {
            selected_model: Some(id("daemon", "selected")),
            role_models: BTreeMap::from([
                (ModelRole::Default, id("daemon", "default")),
                (ModelRole::Strong, id("daemon", "strong")),
                (ModelRole::Small, id("daemon", "small")),
                (ModelRole::Fast, id("daemon", "fast")),
                (ModelRole::Creative, id("daemon", "creative")),
            ]),
        };
        let stored = BTreeMap::from([
            (String::from("default"), String::from("stored/default")),
            (String::from("strong"), String::from("stored/strong")),
            (String::from("fast"), String::from("stored/fast")),
        ]);
        let workspace = BTreeMap::from([
            (String::from("default"), String::from("ws/default")),
            (String::from("fast"), String::from("ws/fast")),
            (String::from("small"), String::from("ws/small")),
        ]);
        let request = BTreeMap::from([(String::from("fast"), String::from("req/fast"))]);

        // Without request `--model`, workspace `default` beats `RUNVIL_MODEL`, stored, and daemon.
        let ws_default = resolve_role_bindings(&RoleLayers {
            request_model: None,
            request_roles: Some(&request),
            workspace_roles: Some(&workspace),
            host_default_model: Some("env/default"),
            stored_roles: Some(&stored),
            daemon_selection: Some(&daemon),
        })
        .expect("valid layers");
        assert!(ws_default.selected_model.is_none());
        assert_eq!(
            ws_default.role_models[&ModelRole::Default].slug,
            "ws/default"
        );
        assert_eq!(
            ws_default.role_models[&ModelRole::Default].origin,
            BindingOrigin::Workspace
        );
        assert_eq!(ws_default.role_models[&ModelRole::Fast].slug, "req/fast");
        assert_eq!(
            ws_default.role_models[&ModelRole::Fast].origin,
            BindingOrigin::RequestRole
        );
        assert_eq!(ws_default.role_models[&ModelRole::Small].slug, "ws/small");
        assert_eq!(
            ws_default.role_models[&ModelRole::Strong].slug,
            "stored/strong"
        );
        assert_eq!(
            ws_default.role_models[&ModelRole::Strong].requirement(ModelRole::Strong),
            BindingRequirement::Optional
        );
        assert_eq!(
            ws_default.role_models[&ModelRole::Creative].slug,
            "daemon/creative"
        );

        // Request `--model` beats workspace `default`.
        let req_model = resolve_role_bindings(&RoleLayers {
            request_model: Some("req/model"),
            request_roles: Some(&request),
            workspace_roles: Some(&workspace),
            host_default_model: Some("env/default"),
            stored_roles: Some(&stored),
            daemon_selection: Some(&daemon),
        })
        .expect("valid layers");
        assert_eq!(
            req_model.selected_model.as_ref().map(|b| b.slug.as_str()),
            Some("req/model")
        );
        assert!(!req_model.role_models.contains_key(&ModelRole::Default));

        // Request `--role default` beats request `--model` in effective role map.
        let req_with_default = BTreeMap::from([
            (String::from("default"), String::from("req/default")),
            (String::from("fast"), String::from("req/fast")),
        ]);
        let req_role_default = resolve_role_bindings(&RoleLayers {
            request_model: Some("req/model"),
            request_roles: Some(&req_with_default),
            workspace_roles: Some(&workspace),
            host_default_model: Some("env/default"),
            stored_roles: Some(&stored),
            daemon_selection: Some(&daemon),
        })
        .expect("valid layers");
        assert_eq!(
            req_role_default.role_models[&ModelRole::Default].slug,
            "req/default"
        );
        assert_eq!(req_role_default.into_string_map()["default"], "req/default");
    }

    #[test]
    fn host_default_stored_daemon_and_empty_layers_fall_back_in_order() {
        let daemon = ModelSelection {
            selected_model: Some(id("daemon", "selected")),
            role_models: BTreeMap::from([(ModelRole::Default, id("daemon", "default"))]),
        };
        let stored = BTreeMap::from([
            (String::from("default"), String::from("stored/default")),
            (String::from("strong"), String::from("stored/strong")),
        ]);

        // Without request or workspace `default`, `host_default_model` beats stored and daemon.
        let host_default = resolve_role_bindings(&RoleLayers {
            request_model: None,
            request_roles: None,
            workspace_roles: None,
            host_default_model: Some("env/default"),
            stored_roles: Some(&stored),
            daemon_selection: Some(&daemon),
        })
        .expect("valid layers");
        assert_eq!(
            host_default
                .selected_model
                .as_ref()
                .map(|b| b.slug.as_str()),
            Some("env/default")
        );
        assert!(!host_default.role_models.contains_key(&ModelRole::Default));

        // Without host default, stored `default` beats daemon `default` and is Mandatory.
        let stored_default = resolve_role_bindings(&RoleLayers {
            request_model: None,
            request_roles: None,
            workspace_roles: None,
            host_default_model: None,
            stored_roles: Some(&stored),
            daemon_selection: Some(&daemon),
        })
        .expect("valid layers");
        assert_eq!(
            stored_default.role_models[&ModelRole::Default].slug,
            "stored/default"
        );
        assert_eq!(
            stored_default.role_models[&ModelRole::Default].requirement(ModelRole::Default),
            BindingRequirement::Mandatory
        );

        // With only daemon `selected_model`, daemon fills `selected_model`.
        let daemon_selected_only = ModelSelection {
            selected_model: Some(id("daemon", "only")),
            role_models: BTreeMap::new(),
        };
        let from_daemon = resolve_role_bindings(&RoleLayers {
            daemon_selection: Some(&daemon_selected_only),
            ..RoleLayers::default()
        })
        .expect("valid layers");
        assert_eq!(
            from_daemon.selected_model.as_ref().map(|b| b.slug.as_str()),
            Some("daemon/only")
        );

        // Completely empty layers yield empty bindings cleanly.
        let empty = resolve_role_bindings(&RoleLayers::default()).expect("empty layers");
        assert!(empty.selected_model.is_none());
        assert!(empty.role_models.is_empty());
    }

    #[test]
    fn unknown_role_name_is_rejected_with_provider_config() {
        let bad = BTreeMap::from([(String::from("reviewer"), String::from("openai/gpt-5"))]);
        let err = resolve_role_bindings(&RoleLayers {
            request_roles: Some(&bad),
            ..RoleLayers::default()
        })
        .expect_err("unknown role must fail");
        assert_eq!(
            err.facts.get(&ErrorFact::Reason).and_then(|v| v.as_str()),
            Some("provider_config")
        );
    }
}
