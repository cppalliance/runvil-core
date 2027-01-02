//! Single owner of Host role-to-deployment precedence across request, workspace, and Host defaults.

use std::collections::BTreeMap;

use runvil_harness::prompt::ModelRequirements;
use runvil_types::{Error, ErrorCode, ErrorFact, ModelRole, ModelSelection, with_fact};

use super::{RoleAssignment, RoleBindingSpec, role_spec};

/// Provenance of one resolved role or default model binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BindingOrigin {
    /// Explicit per-run `--role <name>=<slug>` or MCP `roles` entry.
    RequestRole,
    /// Workspace `runvil.toml` `[models]` entry.
    Workspace,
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

/// A whole assignment inherits one origin, even when the list is empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RoleBinding {
    pub(super) assignment: RoleAssignment,
    /// Which precedence layer supplied this binding.
    pub(super) origin: BindingOrigin,
}

impl RoleBinding {
    /// Returns whether resolving this binding for `role` is mandatory or optional.
    #[must_use]
    pub(super) fn requirement(&self, role: &ModelRole) -> BindingRequirement {
        match self.origin {
            BindingOrigin::RequestRole | BindingOrigin::Workspace => BindingRequirement::Mandatory,
            BindingOrigin::Stored | BindingOrigin::Daemon => {
                if role.is_default() || matches!(self.assignment, RoleAssignment::List(_)) {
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
    pub(super) request_roles: Option<&'a BTreeMap<String, RoleAssignment>>,
    /// Workspace `runvil.toml` `[models]` map.
    pub(super) workspace_roles: Option<&'a BTreeMap<String, RoleAssignment>>,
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
    pub(super) selected_model: Option<String>,
    /// Explicit role bindings keyed by [`ModelRole`].
    pub(super) role_models: BTreeMap<ModelRole, RoleBinding>,
}

impl ResolvedRoleBindings {
    /// Returns every bound selector string (selected model first, then roles in `ModelRole` order).
    pub(super) fn all_slugs(&self) -> impl Iterator<Item = &str> {
        self.selected_model.iter().map(String::as_str).chain(
            self.role_models
                .values()
                .flat_map(|binding| role_spec::members(&binding.assignment))
                .map(RoleBindingSpec::model),
        )
    }

    pub(super) fn default_slug(&self) -> Option<&str> {
        self.role_models
            .get(ModelRole::DEFAULT)
            .and_then(|b| b.assignment.as_scalar())
            .map(RoleBindingSpec::model)
            .or(self.selected_model.as_deref())
    }

    pub(super) fn into_role_map(self) -> BTreeMap<String, RoleAssignment> {
        let mut out: BTreeMap<_, _> = self
            .role_models
            .into_iter()
            .map(|(role, b)| (role.as_str().to_owned(), b.assignment))
            .collect();
        if let Some(selected) = self.selected_model {
            out.entry(String::from(ModelRole::DEFAULT))
                .or_insert_with(|| RoleAssignment::Scalar(selected.into()));
        }
        out
    }
}

/// Request and workspace role maps narrowed to the roles declared by a prompt graph.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ScopedRoles {
    /// Validated per-run role overrides accepted for the prompt graph.
    pub(super) request_roles: BTreeMap<String, RoleAssignment>,
    /// Workspace `[models]` entries retained for `"default"` and declared prompt roles.
    pub(super) workspace_roles: BTreeMap<String, RoleAssignment>,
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
    request_roles: &BTreeMap<String, RoleAssignment>,
    workspace_roles: &BTreeMap<String, RoleAssignment>,
    requirements: &ModelRequirements,
) -> Result<ScopedRoles, Error> {
    let mut scoped_request = BTreeMap::new();
    for (role, target) in parse_role_entries(request_roles)? {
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
        scoped_request.insert(role.as_str().to_owned(), target);
    }
    let mut scoped_workspace = BTreeMap::new();
    for (name, assignment) in workspace_roles {
        let role = parse_role_name(name)?;
        if role.is_default() || requirements.contains(role.as_str()) {
            scoped_workspace.insert(role.as_str().to_owned(), assignment.clone());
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
    raw_roles: &BTreeMap<String, RoleAssignment>,
) -> Result<Vec<(ModelRole, RoleAssignment)>, Error> {
    let mut out = Vec::with_capacity(raw_roles.len());
    for (name, assignment) in raw_roles {
        if assignment
            .as_scalar()
            .is_some_and(RoleBindingSpec::is_blank)
        {
            continue;
        }
        let role = parse_role_name(name)?;
        if let RoleAssignment::List(members) = assignment {
            if role.is_default() {
                return Err(Error::setup(
                    "provider_config",
                    "default requires a scalar model",
                ));
            }
            if let Some(i) = members.iter().position(RoleBindingSpec::is_blank) {
                return Err(Error::setup(
                    "provider_config",
                    format!("{role}[{}]: expected endpoint/model", i + 1),
                ));
            }
        }
        out.push((role, assignment.clone()));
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
    let mut resolved = ResolvedRoleBindings {
        selected_model: non_empty_trimmed(layers.request_model).map(str::to_owned),
        ..Default::default()
    };
    for (roles, origin) in [
        (layers.request_roles, BindingOrigin::RequestRole),
        (layers.workspace_roles, BindingOrigin::Workspace),
    ] {
        let Some(roles) = roles else {
            continue;
        };
        for (role, assignment) in parse_role_entries(roles)? {
            if role.is_default() {
                if origin == BindingOrigin::Workspace && resolved.selected_model.is_some() {
                    continue;
                }
                resolved.selected_model = None;
            }
            resolved
                .role_models
                .entry(role)
                .or_insert(RoleBinding { assignment, origin });
        }
    }
    if resolved.default_slug().is_none() {
        if let Some(slug) = non_empty_trimmed(layers.host_default_model) {
            resolved.selected_model = Some(slug.to_owned());
        } else if let Some(slug) = non_empty_trimmed(layers.stored_default_model) {
            resolved.role_models.insert(
                ModelRole::default_role(),
                RoleBinding {
                    assignment: RoleAssignment::Scalar(slug.into()),
                    origin: BindingOrigin::Stored,
                },
            );
        }
    }
    if let Some(daemon) = layers.daemon_selection {
        resolved.inherit_daemon(daemon)?;
    }
    Ok(resolved)
}

impl ResolvedRoleBindings {
    pub(super) fn inherits(&self, role: &ModelRole) -> bool {
        !(self.role_models.contains_key(role) || role.is_default() && self.selected_model.is_some())
    }

    pub(super) fn inherit_daemon(&mut self, daemon: &ModelSelection) -> Result<(), Error> {
        for (role, assignment) in &daemon.roles {
            if !self.inherits(role) {
                continue;
            }
            let spec = |member: &runvil_types::ModelRoleMember| {
                RoleBindingSpec::new(
                    format!("{}/{}", member.id.server(), member.id.name()),
                    member.options.clone(),
                )
                .map_err(|message| Error::setup("provider_config", message))
            };
            let assignment = match assignment {
                runvil_types::RoleAssignment::Scalar(m) => RoleAssignment::Scalar(spec(m)?),
                runvil_types::RoleAssignment::List(_) if role.is_default() => {
                    return Err(Error::setup(
                        "provider_config",
                        "default requires a scalar model",
                    ));
                }
                runvil_types::RoleAssignment::List(ms) => RoleAssignment::List(
                    ms.iter()
                        .enumerate()
                        .map(|(i, m)| spec(m).map_err(|e| role_spec::indexed(e, role, i)))
                        .collect::<Result<_, _>>()?,
                ),
            };
            self.role_models.insert(
                role.clone(),
                RoleBinding {
                    assignment,
                    origin: BindingOrigin::Daemon,
                },
            );
        }
        if self.default_slug().is_none()
            && let Some(id) = &daemon.selected_model
        {
            self.selected_model = Some(format!("{}/{}", id.server(), id.name()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use runvil_harness::Prompt;
    use runvil_harness::harness::FindTextPrompt;
    use runvil_types::{ModelBindingOptions, ModelId, ModelRoleMember};

    use super::*;

    fn scalar(slug: &str) -> RoleAssignment {
        RoleAssignment::Scalar(slug.into())
    }

    fn spec(binding: &RoleBinding) -> &RoleBindingSpec {
        binding.assignment.as_scalar().unwrap()
    }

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
                    (role(name), runvil_types::RoleAssignment::Scalar(member))
                })
                .into(),
        };
        let workspace = BTreeMap::from([
            (String::from("default"), scalar("ws/default")),
            (String::from("writer"), scalar("ws/writer")),
            (
                String::from("editor"),
                RoleAssignment::Scalar(
                    RoleBindingSpec::new(
                        "ws/editor",
                        ModelBindingOptions::new().with_effort("high"),
                    )
                    .expect("valid"),
                ),
            ),
        ]);
        let request = BTreeMap::from([(String::from("writer"), scalar("req/writer"))]);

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
        assert_eq!(ws_default.default_slug(), Some("ws/default"));
        assert_eq!(
            ws_default.role_models["default"].origin,
            BindingOrigin::Workspace
        );
        assert_eq!(
            spec(&ws_default.role_models["writer"]).model(),
            "req/writer"
        );
        assert_eq!(
            ws_default.role_models["writer"].origin,
            BindingOrigin::RequestRole
        );
        assert_eq!(spec(&ws_default.role_models["editor"]).model(), "ws/editor");
        assert_eq!(
            spec(&ws_default.role_models["judge"]).model(),
            "daemon/judge"
        );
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
        assert_eq!(req_model.selected_model.as_deref(), Some("req/model"));
        assert!(!req_model.role_models.contains_key("default"));

        // Request `--role default` beats request `--model` in effective role map,
        // and plain request `editor` replaces workspace `editor` options in full.
        let req_with_default = BTreeMap::from([
            (String::from("default"), scalar("req/default")),
            (String::from("writer"), scalar("req/writer")),
            (String::from("editor"), scalar("req/editor")),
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
        assert_eq!(
            spec(&req_role_default.role_models["default"]).model(),
            "req/default"
        );
        assert!(
            spec(&req_role_default.role_models["editor"])
                .options()
                .is_empty()
        );
        assert_eq!(req_role_default.default_slug().unwrap(), "req/default");
        assert_eq!(
            req_role_default.all_slugs().collect::<Vec<_>>(),
            ["req/default", "req/editor", "daemon/judge", "req/writer"]
        );
    }

    #[test]
    fn blank_default_does_not_shadow_the_request_model() {
        let blank = BTreeMap::from([("default".into(), scalar(" "))]);
        let workspace = BTreeMap::from([("default".into(), scalar("ws/default"))]);
        let unshadowed = resolve_role_bindings(&RoleLayers {
            request_model: Some("req/model"),
            request_roles: Some(&blank),
            workspace_roles: Some(&workspace),
            ..RoleLayers::default()
        })
        .unwrap();
        assert_eq!(unshadowed.default_slug(), Some("req/model"));
    }

    #[test]
    fn host_default_stored_daemon_and_empty_layers_fall_back_in_order() {
        let daemon = ModelSelection {
            selected_model: Some(id("daemon", "selected")),
            roles: BTreeMap::from([(
                ModelRole::default_role(),
                runvil_types::RoleAssignment::Scalar(ModelRoleMember {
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
        assert_eq!(host_default.selected_model.as_deref(), Some("env/default"));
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
        assert_eq!(
            stored_default.role_models["default"]
                .assignment
                .as_scalar()
                .unwrap()
                .model(),
            "stored/default"
        );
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
        assert_eq!(from_daemon.selected_model.as_deref(), Some("daemon/only"));

        // Completely empty layers yield empty bindings cleanly.
        let empty = resolve_role_bindings(&RoleLayers::default()).expect("empty layers");
        assert!(empty.selected_model.is_none());
        assert!(empty.role_models.is_empty());
    }

    #[test]
    fn invalid_role_grammar_is_rejected_with_provider_config() {
        let bad = BTreeMap::from([(String::from("1bad"), scalar("openai/gpt-5"))]);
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
            (String::from("default"), scalar("openai/gpt-5")),
            (String::from("writer"), scalar("anthropic/claude")),
        ]);
        let workspace = BTreeMap::from([
            (String::from("default"), scalar("unsloth/default")),
            (String::from("writer"), scalar("unsloth/writer")),
            (String::from("unused_job"), scalar("unconfigured/nope")),
        ]);
        let scoped = scope_roles_for_prompt(&request, &workspace, reqs).expect("declared roles");
        assert_eq!(scoped.request_roles, request);
        assert_eq!(
            scoped.workspace_roles,
            BTreeMap::from([
                (String::from("default"), scalar("unsloth/default")),
                (String::from("writer"), scalar("unsloth/writer")),
            ])
        );

        let unknown = BTreeMap::from([(String::from("judge"), scalar("openai/gpt-5"))]);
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
