//! Single owner of Host role-to-deployment precedence across request, workspace, and Host defaults.

use std::collections::BTreeMap;

use runvil_harness::prompt::ModelRequirements;
use runvil_types::{
    Error, ErrorCode, ErrorFact, ModelBindingOptions, ModelRole, ModelSelection, with_fact,
};

use super::RoleBindingSpec;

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
    /// Credential-store default model saved via `runvil models default`.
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

/// One resolved `<endpoint>/<model>` binding together with its caller options and provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RoleBinding {
    /// Raw `<endpoint>/<model>` selector string.
    pub(super) slug: String,
    /// Caller-supplied per-binding invocation defaults (`runvil.toml` `[models]`, MCP `roles`, or CLI `--role`).
    pub(super) options: ModelBindingOptions,
    /// Which precedence layer supplied this binding.
    pub(super) origin: BindingOrigin,
}

impl RoleBinding {
    /// Returns whether resolving this binding for `role` is mandatory or optional.
    #[must_use]
    pub(super) fn requirement(&self, role: &ModelRole) -> BindingRequirement {
        match self.origin {
            BindingOrigin::RequestRole
            | BindingOrigin::RequestModel
            | BindingOrigin::Workspace
            | BindingOrigin::HostDefault => BindingRequirement::Mandatory,
            BindingOrigin::Stored | BindingOrigin::Daemon => {
                if role.is_default() {
                    BindingRequirement::Mandatory
                } else {
                    BindingRequirement::Optional
                }
            }
        }
    }
}

/// Unmerged role and default layers supplied to [`resolve_role_bindings`].
#[derive(Debug, Default)]
pub(super) struct RoleLayers<'a> {
    /// Explicit per-run `--model` or MCP `model` override.
    pub(super) request_model: Option<&'a str>,
    /// Explicit per-run `--role` or MCP `roles` map.
    pub(super) request_roles: Option<&'a BTreeMap<String, RoleBindingSpec>>,
    /// Workspace `runvil.toml` `[models]` map.
    pub(super) workspace_roles: Option<&'a BTreeMap<String, RoleBindingSpec>>,
    /// Host startup default (`RUNVIL_MODEL` or `SharedRuntime` startup default).
    pub(super) host_default_model: Option<&'a str>,
    /// Stored credential-store default model (`runvil models default`).
    pub(super) stored_default_model: Option<&'a str>,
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

    /// Renders the merged bindings as a flat role-name to selector map for startup default inspection.
    #[must_use]
    pub(super) fn into_string_map(self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for (role, binding) in self.role_models {
            out.insert(role.as_str().to_owned(), binding.slug);
        }
        if let Some(selected) = self.selected_model {
            out.entry(String::from(ModelRole::DEFAULT))
                .or_insert(selected.slug);
        }
        out
    }

    /// Renders the merged bindings preserving caller invocation options for workspace inspection.
    #[must_use]
    pub(super) fn into_role_map(self) -> BTreeMap<String, RoleBindingSpec> {
        let mut out = BTreeMap::new();
        for (role, binding) in self.role_models {
            let spec = RoleBindingSpec::new(binding.slug.clone(), binding.options)
                .unwrap_or_else(|_| RoleBindingSpec::model_only(binding.slug));
            out.insert(role.as_str().to_owned(), spec);
        }
        if let Some(selected) = self.selected_model {
            out.entry(String::from(ModelRole::DEFAULT))
                .or_insert_with(|| RoleBindingSpec::model_only(selected.slug));
        }
        out
    }
}

/// Request and workspace role maps narrowed to the roles declared by a prompt graph.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ScopedRoles {
    /// Validated per-run role overrides accepted for the prompt graph.
    pub(super) request_roles: BTreeMap<String, RoleBindingSpec>,
    /// Workspace `[models]` entries retained for `"default"` and declared prompt roles.
    pub(super) workspace_roles: BTreeMap<String, RoleBindingSpec>,
}

fn parse_role_name(role_str: &str) -> Result<ModelRole, Error> {
    let canonical = role_str.trim().to_ascii_lowercase();
    ModelRole::new(canonical).map_err(|_| {
        let err = Error::setup(
            "provider_config",
            format!(
                "invalid model role `{role_str}`: expected 1 to 64 lowercase ASCII characters matching [a-z][a-z0-9_-]{{0,63}}"
            ),
        )
        .with_prose(ErrorCode::InvalidValue.prose());
        with_fact(err, ErrorFact::Reason, "provider_config")
    })
}

fn validate_spec_options(role: &ModelRole, spec: &RoleBindingSpec) -> Result<(), Error> {
    spec.options().validate_pending(None).map_err(|err| {
        let wrapped = Error::setup(
            "provider_config",
            format!(
                "invalid options for role `{}`: {}",
                role.as_str(),
                err.message
            ),
        )
        .with_prose(ErrorCode::InvalidValue.prose());
        with_fact(wrapped, ErrorFact::Reason, "provider_config")
    })
}

/// Validates `request_roles` against `requirements` and filters `workspace_roles`
/// to `"default"` plus roles declared anywhere in the prompt graph.
///
/// # Errors
/// Returns a `provider_config` setup [`Error`] when any non-blank entry in
/// `request_roles` has an invalid role name, invalid options, or names a role
/// not declared by the prompt graph (other than `"default"`), or when
/// `workspace_roles` contains an invalid role name or invalid options on an
/// in-scope role.
pub(super) fn scope_roles_for_prompt(
    request_roles: &BTreeMap<String, RoleBindingSpec>,
    workspace_roles: &BTreeMap<String, RoleBindingSpec>,
    requirements: &ModelRequirements,
) -> Result<ScopedRoles, Error> {
    let mut scoped_request = BTreeMap::new();
    for (role_str, target) in request_roles {
        let trimmed_target = target.model().trim();
        if trimmed_target.is_empty() {
            continue;
        }
        let role = parse_role_name(role_str)?;
        if !role.is_default() && !requirements.contains(role.as_str()) {
            let valid = requirements.valid_role_names().join(", ");
            let err = Error::setup(
                "provider_config",
                format!(
                    "unknown model role `{}` for this prompt (valid roles: {valid})",
                    role.as_str()
                ),
            )
            .with_prose(ErrorCode::InvalidValue.prose());
            return Err(with_fact(err, ErrorFact::Reason, "provider_config"));
        }
        validate_spec_options(&role, target)?;
        let normalized = RoleBindingSpec::new(trimmed_target, target.options().clone())
            .unwrap_or_else(|_| RoleBindingSpec::model_only(trimmed_target));
        scoped_request.insert(role.as_str().to_owned(), normalized);
    }

    let mut scoped_workspace = BTreeMap::new();
    for (role_str, target) in workspace_roles {
        let trimmed_target = target.model().trim();
        if trimmed_target.is_empty() {
            continue;
        }
        let role = parse_role_name(role_str)?;
        if role.is_default() || requirements.contains(role.as_str()) {
            validate_spec_options(&role, target)?;
            let normalized = RoleBindingSpec::new(trimmed_target, target.options().clone())
                .unwrap_or_else(|_| RoleBindingSpec::model_only(trimmed_target));
            scoped_workspace.insert(role.as_str().to_owned(), normalized);
        }
    }

    Ok(ScopedRoles {
        request_roles: scoped_request,
        workspace_roles: scoped_workspace,
    })
}

/// Parses a raw role-name map into validated [`ModelRole`] entries, skipping blank values.
///
/// # Errors
/// Returns a `provider_config` setup [`Error`] when any non-blank entry has an
/// invalid role name or invalid options.
pub(super) fn parse_role_entries(
    raw_roles: &BTreeMap<String, RoleBindingSpec>,
) -> Result<Vec<(ModelRole, RoleBindingSpec)>, Error> {
    let mut out = Vec::with_capacity(raw_roles.len());
    for (role_str, target) in raw_roles {
        let trimmed_target = target.model().trim();
        if trimmed_target.is_empty() {
            continue;
        }
        let role = parse_role_name(role_str)?;
        validate_spec_options(&role, target)?;
        let normalized = RoleBindingSpec::new(trimmed_target, target.options().clone())
            .unwrap_or_else(|_| RoleBindingSpec::model_only(trimmed_target));
        out.push((role, normalized));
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
/// - non-default roles: `request --role <r>` -> `workspace [models].<r>` -> `daemon <r>`
///
/// # Errors
/// Returns a `provider_config` setup [`Error`] if any map contains an invalid role name.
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

    let mut resolved = ResolvedRoleBindings::default();

    // 1. Request layer: explicit `--model` and `--role` overrides.
    if let Some(slug) = non_empty_trimmed(layers.request_model) {
        resolved.selected_model = Some(RoleBinding {
            slug: slug.to_owned(),
            options: ModelBindingOptions::new(),
            origin: BindingOrigin::RequestModel,
        });
    }
    for (role, spec) in request_roles {
        resolved.role_models.insert(
            role,
            RoleBinding {
                slug: spec.model().to_owned(),
                options: spec.options().clone(),
                origin: BindingOrigin::RequestRole,
            },
        );
    }

    // 2. Workspace layer (`runvil.toml` `[models]`).
    // Explicit request `--model` or `--role default` beats workspace `default`.
    for (role, spec) in workspace_roles {
        if role.is_default() && resolved.selected_model.is_some() {
            continue;
        }
        resolved
            .role_models
            .entry(role)
            .or_insert_with(|| RoleBinding {
                slug: spec.model().to_owned(),
                options: spec.options().clone(),
                origin: BindingOrigin::Workspace,
            });
    }

    // 3. Host default layer: `RUNVIL_MODEL` / startup default beats stored/daemon `default`,
    //    never overriding an explicit request or workspace `default`.
    let has_default =
        resolved.selected_model.is_some() || resolved.role_models.contains_key(ModelRole::DEFAULT);
    if !has_default && let Some(slug) = non_empty_trimmed(layers.host_default_model) {
        resolved.selected_model = Some(RoleBinding {
            slug: slug.to_owned(),
            options: ModelBindingOptions::new(),
            origin: BindingOrigin::HostDefault,
        });
    }

    // 4. Stored credential-store default model (`runvil models default`).
    let has_default =
        resolved.selected_model.is_some() || resolved.role_models.contains_key(ModelRole::DEFAULT);
    if !has_default && let Some(slug) = non_empty_trimmed(layers.stored_default_model) {
        resolved.role_models.insert(
            ModelRole::default_role(),
            RoleBinding {
                slug: slug.to_owned(),
                options: ModelBindingOptions::new(),
                origin: BindingOrigin::Stored,
            },
        );
    }

    // 5. Daemon selection defaults (`GET /v1/models`).
    if let Some(daemon) = layers.daemon_selection {
        let has_default = resolved.selected_model.is_some()
            || resolved.role_models.contains_key(ModelRole::DEFAULT);
        for (role, assignment) in &daemon.roles {
            if (role.is_default() && has_default) || resolved.role_models.contains_key(role) {
                continue;
            }
            let member = assignment.as_scalar().ok_or_else(|| {
                Error::setup(
                    "invalid_value",
                    format!("daemon role `{role}`: ordered model lists cannot be executed yet"),
                )
            })?;
            resolved.role_models.insert(
                role.clone(),
                RoleBinding {
                    slug: format!("{}/{}", member.id.server(), member.id.name()),
                    options: member.options.clone(),
                    origin: BindingOrigin::Daemon,
                },
            );
        }
        let has_default = resolved.selected_model.is_some()
            || resolved.role_models.contains_key(ModelRole::DEFAULT);
        if !has_default && let Some(id) = daemon.selected_model.as_ref() {
            resolved.selected_model = Some(RoleBinding {
                slug: format!("{}/{}", id.server(), id.name()),
                options: ModelBindingOptions::new(),
                origin: BindingOrigin::Daemon,
            });
        }
    }

    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use runvil_harness::Prompt;
    use runvil_harness::harness::FindTextPrompt;
    use runvil_types::{ModelId, ModelRoleMember, RoleAssignment};

    use super::*;

    fn id(server: &str, name: &str) -> ModelId {
        ModelId::new(server, name).expect("valid static model id")
    }

    fn role(name: &str) -> ModelRole {
        ModelRole::new(name).expect("valid static role")
    }

    #[test]
    fn precedence_matrix_orders_request_workspace_host_default_stored_and_daemon() {
        let daemon = ModelSelection {
            selected_model: Some(id("daemon", "selected")),
            roles: ["default", "judge", "editor", "writer"]
                .map(|name| {
                    let member = ModelRoleMember {
                        id: id("daemon", name),
                        options: ModelBindingOptions::new(),
                    };
                    (role(name), RoleAssignment::Scalar(member))
                })
                .into(),
        };
        let workspace = BTreeMap::from([
            (String::from("default"), RoleBindingSpec::from("ws/default")),
            (String::from("writer"), RoleBindingSpec::from("ws/writer")),
            (
                String::from("editor"),
                RoleBindingSpec::new("ws/editor", ModelBindingOptions::new().with_effort("high"))
                    .expect("valid"),
            ),
        ]);
        let request =
            BTreeMap::from([(String::from("writer"), RoleBindingSpec::from("req/writer"))]);

        // Without request `--model`, workspace `default` beats `RUNVIL_MODEL`, stored, and daemon.
        let ws_default = resolve_role_bindings(&RoleLayers {
            request_model: None,
            request_roles: Some(&request),
            workspace_roles: Some(&workspace),
            host_default_model: Some("env/default"),
            stored_default_model: Some("stored/default"),
            daemon_selection: Some(&daemon),
        })
        .expect("valid layers");
        assert!(ws_default.selected_model.is_none());
        assert_eq!(ws_default.role_models["default"].slug, "ws/default");
        assert_eq!(
            ws_default.role_models["default"].origin,
            BindingOrigin::Workspace
        );
        assert_eq!(ws_default.role_models["writer"].slug, "req/writer");
        assert_eq!(
            ws_default.role_models["writer"].origin,
            BindingOrigin::RequestRole
        );
        assert_eq!(ws_default.role_models["editor"].slug, "ws/editor");
        assert_eq!(ws_default.role_models["judge"].slug, "daemon/judge");
        assert_eq!(
            ws_default.role_models["judge"].requirement(&role("judge")),
            BindingRequirement::Optional
        );

        // Request `--model` beats workspace `default`.
        let req_model = resolve_role_bindings(&RoleLayers {
            request_model: Some("req/model"),
            request_roles: Some(&request),
            workspace_roles: Some(&workspace),
            host_default_model: Some("env/default"),
            stored_default_model: Some("stored/default"),
            daemon_selection: Some(&daemon),
        })
        .expect("valid layers");
        assert_eq!(
            req_model.selected_model.as_ref().map(|b| b.slug.as_str()),
            Some("req/model")
        );
        assert!(!req_model.role_models.contains_key("default"));

        // Request `--role default` beats request `--model` in effective role map,
        // and plain request `editor` replaces workspace `editor` options in full.
        let req_with_default = BTreeMap::from([
            (
                String::from("default"),
                RoleBindingSpec::from("req/default"),
            ),
            (String::from("writer"), RoleBindingSpec::from("req/writer")),
            (String::from("editor"), RoleBindingSpec::from("req/editor")),
        ]);
        let req_role_default = resolve_role_bindings(&RoleLayers {
            request_model: Some("req/model"),
            request_roles: Some(&req_with_default),
            workspace_roles: Some(&workspace),
            host_default_model: Some("env/default"),
            stored_default_model: Some("stored/default"),
            daemon_selection: Some(&daemon),
        })
        .expect("valid layers");
        assert_eq!(req_role_default.role_models["default"].slug, "req/default");
        assert!(req_role_default.role_models["editor"].options.is_empty());
        assert_eq!(req_role_default.into_string_map()["default"], "req/default");
    }

    #[test]
    fn host_default_stored_daemon_and_empty_layers_fall_back_in_order() {
        let daemon = ModelSelection {
            selected_model: Some(id("daemon", "selected")),
            roles: BTreeMap::from([(
                ModelRole::default_role(),
                RoleAssignment::Scalar(ModelRoleMember {
                    id: id("daemon", "default"),
                    options: runvil_types::ModelBindingOptions::new(),
                }),
            )]),
        };

        // Without request or workspace `default`, `host_default_model` beats stored and daemon.
        let host_default = resolve_role_bindings(&RoleLayers {
            request_model: None,
            request_roles: None,
            workspace_roles: None,
            host_default_model: Some("env/default"),
            stored_default_model: Some("stored/default"),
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
        assert!(!host_default.role_models.contains_key("default"));

        // Without host default, stored `default` beats daemon `default` and is Mandatory.
        let stored_default = resolve_role_bindings(&RoleLayers {
            request_model: None,
            request_roles: None,
            workspace_roles: None,
            host_default_model: None,
            stored_default_model: Some("stored/default"),
            daemon_selection: Some(&daemon),
        })
        .expect("valid layers");
        assert_eq!(stored_default.role_models["default"].slug, "stored/default");
        assert_eq!(
            stored_default.role_models["default"].requirement(&ModelRole::default_role()),
            BindingRequirement::Mandatory
        );

        // With only daemon `selected_model`, daemon fills `selected_model`.
        let daemon_selected_only = ModelSelection {
            selected_model: Some(id("daemon", "only")),
            roles: BTreeMap::new(),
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
    fn invalid_role_grammar_is_rejected_with_provider_config() {
        let bad = BTreeMap::from([(String::from("1bad"), RoleBindingSpec::from("openai/gpt-5"))]);
        let err = resolve_role_bindings(&RoleLayers {
            request_roles: Some(&bad),
            ..RoleLayers::default()
        })
        .expect_err("invalid role must fail");
        assert_eq!(
            err.facts.get(&ErrorFact::Reason).and_then(|v| v.as_str()),
            Some("provider_config")
        );
    }

    #[test]
    fn scope_roles_for_prompt_rejects_unknown_request_roles_and_filters_workspace_roles() {
        let finder = FindTextPrompt::new(
            "main.md",
            "---\nrunvil: 0\nname: main\ndescription: Test\nmodels:\n  writer: {}\n---\n\n## Run\n\nHi\n",
        );
        let prompt = Prompt::parse(&*finder, "main.md").expect("valid prompt");
        let reqs = prompt.model_requirements();

        let request = BTreeMap::from([
            (
                String::from("default"),
                RoleBindingSpec::from("openai/gpt-5"),
            ),
            (
                String::from("writer"),
                RoleBindingSpec::from("anthropic/claude"),
            ),
        ]);
        let workspace = BTreeMap::from([
            (
                String::from("default"),
                RoleBindingSpec::from("unsloth/default"),
            ),
            (
                String::from("writer"),
                RoleBindingSpec::from("unsloth/writer"),
            ),
            (
                String::from("unused_job"),
                RoleBindingSpec::from("unconfigured/nope"),
            ),
        ]);
        let scoped = scope_roles_for_prompt(&request, &workspace, reqs).expect("declared roles");
        assert_eq!(scoped.request_roles, request);
        assert_eq!(
            scoped.workspace_roles,
            BTreeMap::from([
                (
                    String::from("default"),
                    RoleBindingSpec::from("unsloth/default")
                ),
                (
                    String::from("writer"),
                    RoleBindingSpec::from("unsloth/writer")
                ),
            ])
        );

        let unknown =
            BTreeMap::from([(String::from("judge"), RoleBindingSpec::from("openai/gpt-5"))]);
        let err = scope_roles_for_prompt(&unknown, &workspace, reqs)
            .expect_err("undeclared request role must fail");
        assert_eq!(
            err.facts.get(&ErrorFact::Reason).and_then(|v| v.as_str()),
            Some("provider_config")
        );
        assert!(err.message.contains("judge"), "{err}");
        assert!(err.message.contains("default"), "{err}");
        assert!(err.message.contains("writer"), "{err}");
    }
}
