//! Outbound MCP server definitions, target resolution, and destination-bound secrets.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

use aws_lc_rs::digest::{SHA256, digest};
use runvil_types::{Error, SecretString};
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use serde_json::{Map, Value, json};
use url::{Host, Url};

use crate::CredentialSource;

/// Prefix shared by all per-server MCP secret accounts in storage.
pub(crate) const MCP_SECRET_PREFIX: &str = "mcp:";
const MAX_MCP_SERVERS: usize = 128;
const MAX_MCP_NAME_BYTES: usize = 256;
const MAX_MCP_VALUE_CHARS: usize = 4096;

/// HTTP headers reserved by the MCP client (legacy and 2026-07-28).
const RESERVED_HEADERS: [&str; 10] = [
    "accept",
    "mcp-session-id",
    "last-event-id",
    "mcp-protocol-version",
    "mcp-method",
    "mcp-name",
    "host",
    "content-type",
    "content-length",
    "transfer-encoding",
];

const fn default_true() -> bool {
    true
}

/// Stored byte usage of the compressed `config` account against the keyring limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ConfigUsage {
    /// Bytes stored in the `config` account, including its version header.
    pub used_bytes: usize,
    /// Native keyring blob threshold before spilling to the encrypted vault.
    pub limit_bytes: usize,
}

/// Saved non-secret transport details for an outbound MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum McpTarget {
    /// Streamable HTTP endpoint and its configured header names (without values).
    Remote {
        /// Configured URL template (may contain `${env:NAME}` or `${userHome}`).
        url: String,
        /// Sorted header names whose values live in the separate secret account.
        #[serde(default)]
        header_keys: Vec<String>,
    },
    /// Local stdio executable and its configured environment variable names.
    Local {
        /// Executable name or path (may contain `${env:NAME}` or `${userHome}`).
        command: String,
        /// Literal arguments passed without shell interpretation.
        #[serde(default)]
        args: Vec<String>,
        /// Optional working directory (may contain `${env:NAME}` or `${userHome}`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        /// Sorted environment variable names whose values live in the separate secret account.
        #[serde(default)]
        env_keys: Vec<String>,
    },
}

/// Per-server execution overrides. Omitted fields use the MCP Plugin's defaults.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerLimits {
    /// Startup deadline in whole seconds (1 to 86,400).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub startup_timeout: Option<u64>,
    /// Deadline per dispatched call in whole seconds (1 to 86,400).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_timeout: Option<u64>,
    /// Maximum simultaneous calls (1 to 65,535).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrent_calls: Option<u64>,
    /// Waiting slots (0 to 65,535). Requires `max_concurrent_calls`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_capacity: Option<u64>,
    /// Maximum UTF-8 result size in bytes (1 to 16,777,216).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_result_bytes: Option<u64>,
}

// Serde treats null as an absent Option and can quote bad values in errors.
// The Plugin accepts only whole numbers for keys that are present.
fn input_limits<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<McpServerLimits>, D::Error> {
    let value = Value::deserialize(deserializer)?;
    if !value
        .as_object()
        .is_some_and(|fields| fields.values().all(Value::is_u64))
    {
        return Err(D::Error::custom(
            "MCP limits must be an object of unsigned integers",
        ));
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(|_| D::Error::custom("unknown MCP limit"))
}

fn saved_limits<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<McpServerLimits>, D::Error> {
    checked_limits(input_limits(deserializer)?).map_err(D::Error::custom)
}

#[expect(
    clippy::ref_option,
    reason = "Serde passes the entire field by reference"
)]
fn omit_limits(limits: &Option<McpServerLimits>) -> bool {
    limits.is_none_or(|limits| limits == McpServerLimits::default())
}

pub(crate) fn checked_limits(
    limits: Option<McpServerLimits>,
) -> Result<Option<McpServerLimits>, Error> {
    let Some(limits) = limits else {
        return Ok(None);
    };
    let invalid = |message| Error::setup("invalid_mcp_limits", message);
    let valid = |value: Option<u64>, max| value.is_none_or(|n| (1..=max).contains(&n));
    if !valid(limits.startup_timeout, 86_400) {
        return Err(invalid("startupTimeout must be 1 to 86400 whole seconds"));
    }
    if !valid(limits.call_timeout, 86_400) {
        return Err(invalid("callTimeout must be 1 to 86400 whole seconds"));
    }
    if !valid(limits.max_concurrent_calls, 65_535) {
        return Err(invalid(
            "maxConcurrentCalls must be an integer from 1 to 65535",
        ));
    }
    if let Some(queued) = limits.queue_capacity {
        if limits.max_concurrent_calls.is_none() {
            return Err(invalid("queueCapacity requires maxConcurrentCalls"));
        }
        if queued > 65_535 {
            return Err(invalid("queueCapacity must be an integer from 0 to 65535"));
        }
    }
    if !valid(limits.max_result_bytes, 16_777_216) {
        return Err(invalid("maxResultBytes must be 1 to 16777216 bytes"));
    }
    Ok((limits != McpServerLimits::default()).then_some(limits))
}

/// Saved non-secret MCP server configuration stored inside the `config` account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerSpec {
    /// Whether Host startup connects to this server.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Execution overrides, independent of the approved destination.
    #[serde(
        default,
        deserialize_with = "saved_limits",
        skip_serializing_if = "omit_limits"
    )]
    pub limits: Option<McpServerLimits>,
    /// Transport and destination template for this server.
    #[serde(flatten)]
    pub target: McpTarget,
}

/// One header or environment entry submitted when creating or updating a server.
#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct McpKeyValue {
    /// Header name (for remote HTTP) or environment variable name (for local stdio).
    pub key: String,
    /// Replacement value, or `None` to preserve the stored value for the same destination.
    pub value: Option<String>,
}

impl fmt::Debug for McpKeyValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpKeyValue")
            .field("key", &self.key)
            .field("has_value", &self.value.is_some())
            .finish()
    }
}

/// Transport fields submitted when creating or editing an MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum McpTargetInput {
    /// Streamable HTTP endpoint and ordered header rows (checked for duplicates).
    Remote {
        /// Endpoint URL or `${env:NAME}` / `${userHome}` template.
        url: String,
        /// Submitted headers; duplicates are rejected before map conversion.
        #[serde(default)]
        headers: Vec<McpKeyValue>,
    },
    /// Local stdio command and ordered environment rows (checked for duplicates).
    Local {
        /// Executable name or path.
        command: String,
        /// Literal arguments passed directly to the process.
        #[serde(default)]
        args: Vec<String>,
        /// Optional working directory.
        #[serde(default)]
        cwd: Option<String>,
        /// Submitted environment entries; duplicates are rejected before map conversion.
        #[serde(default)]
        env: Vec<McpKeyValue>,
    },
}

/// Full input for creating or replacing an outbound MCP server definition.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct McpServerInput {
    /// Initial or replacement enabled state (`None` defaults to `true` on create and keeps current on update).
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Replace all execution overrides. Omit to keep them on update, or pass `{}` to clear.
    #[serde(default, deserialize_with = "input_limits")]
    pub limits: Option<McpServerLimits>,
    /// Transport details and optional secret edits.
    #[serde(flatten)]
    pub target: McpTargetInput,
}

/// Display-safe MCP server status row with masked credential hints.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct McpServerStatus {
    /// Case-sensitive MCP namespace name.
    pub name: String,
    /// Saved non-secret definition.
    pub spec: McpServerSpec,
    /// Masked previews keyed by header or environment variable name.
    pub secret_hints: BTreeMap<String, String>,
    /// Storage backend holding the stored secret account, if present.
    pub source: CredentialSource,
    /// Whether stored credentials are bound to a different resolved destination.
    pub saved_for_other_target: bool,
    /// Target resolution error when the destination cannot currently be resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_error: Option<String>,
    /// Non-blocking warnings (such as non-loopback `http://` or missing local executable).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl fmt::Debug for McpServerStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hint_keys: Vec<&str> = self.secret_hints.keys().map(String::as_str).collect();
        f.debug_struct("McpServerStatus")
            .field("name", &self.name)
            .field("spec", &self.spec)
            .field("secret_hint_keys", &hint_keys)
            .field("source", &self.source)
            .field("saved_for_other_target", &self.saved_for_other_target)
            .field("target_error", &self.target_error)
            .field("warnings", &self.warnings)
            .finish()
    }
}

/// Storage locations and status returned after creating or updating a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedMcpServer {
    /// Updated masked status row.
    pub status: McpServerStatus,
    /// Backend that accepted the settings record.
    pub settings_storage: crate::StorageKind,
    /// Backend that accepted the secret record, if secrets were written.
    pub secrets_storage: Option<crate::StorageKind>,
}

/// Approved, already-expanded remote HTTP destination for a reachability probe.
#[derive(Clone)]
pub struct ResolvedMcpHttp {
    /// Exact expanded HTTP(S) URL (preserving trailing slashes).
    pub url: String,
    /// Approved, already-expanded header values.
    pub headers: BTreeMap<String, SecretString>,
    /// Non-blocking warnings for this URL (such as non-loopback `http://`).
    pub warnings: Vec<String>,
}

impl fmt::Debug for ResolvedMcpHttp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedMcpHttp")
            .field("header_count", &self.headers.len())
            .field("warning_count", &self.warnings.len())
            .finish_non_exhaustive()
    }
}

/// Resolved transport target with all variables expanded once and canonicalized.
#[derive(Clone)]
pub enum ResolvedMcpTarget {
    /// Resolved remote HTTP endpoint and expanded headers.
    Remote {
        /// Exact expanded URL preserving trailing slashes.
        url: String,
        /// Expanded header values.
        headers: BTreeMap<String, SecretString>,
    },
    /// Resolved local stdio process and expanded environment.
    Local {
        /// Canonical executable path.
        command: PathBuf,
        /// Expanded literal arguments.
        args: Vec<String>,
        /// Canonical working directory.
        cwd: PathBuf,
        /// Expanded environment values.
        env: BTreeMap<String, SecretString>,
    },
}

impl fmt::Debug for ResolvedMcpTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Remote { headers, .. } => f
                .debug_struct("Remote")
                .field("header_count", &headers.len())
                .finish_non_exhaustive(),
            Self::Local { args, env, .. } => f
                .debug_struct("Local")
                .field("arg_count", &args.len())
                .field("env_count", &env.len())
                .finish_non_exhaustive(),
        }
    }
}

/// Fully resolved enabled MCP server ready for Plugin startup and redaction.
#[derive(Clone)]
pub struct ResolvedMcpServer {
    /// Exact namespace name.
    pub name: String,
    /// Execution overrides for the MCP Plugin.
    pub limits: Option<McpServerLimits>,
    /// Already-expanded target and approved credentials.
    pub target: ResolvedMcpTarget,
    /// Storage backend that supplied the secrets, or `Unset` when none were used.
    pub source: CredentialSource,
    /// Non-blocking warnings observed during resolution.
    pub warnings: Vec<String>,
}

impl fmt::Debug for ResolvedMcpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedMcpServer")
            .field("name", &self.name)
            .field("limits", &self.limits)
            .field("target", &self.target)
            .field("source", &self.source)
            .field("warning_count", &self.warnings.len())
            .finish()
    }
}

impl ResolvedMcpServer {
    /// Converts this resolved entry into the trusted `mcpResolvedServers` JSON object.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = match json!(self.limits) {
            Value::Object(fields) => fields,
            _ => Map::new(),
        };
        match &self.target {
            ResolvedMcpTarget::Remote { url, headers } => {
                obj.insert("url".to_owned(), Value::String(url.clone()));
                if !headers.is_empty() {
                    let hdrs = headers
                        .iter()
                        .map(|(k, v)| (k.clone(), Value::String(v.expose_secret().to_owned())))
                        .collect();
                    obj.insert("headers".to_owned(), Value::Object(hdrs));
                }
            }
            ResolvedMcpTarget::Local {
                command,
                args,
                cwd,
                env,
            } => {
                obj.insert(
                    "command".to_owned(),
                    Value::String(command.to_string_lossy().into_owned()),
                );
                if !args.is_empty() {
                    obj.insert(
                        "args".to_owned(),
                        Value::Array(args.iter().cloned().map(Value::String).collect()),
                    );
                }
                obj.insert(
                    "cwd".to_owned(),
                    Value::String(cwd.to_string_lossy().into_owned()),
                );
                if !env.is_empty() {
                    let vars = env
                        .iter()
                        .map(|(k, v)| (k.clone(), Value::String(v.expose_secret().to_owned())))
                        .collect();
                    obj.insert("env".to_owned(), Value::Object(vars));
                }
            }
        }
        Value::Object(obj)
    }

    /// Returns every effective credential value for registration with a redactor.
    #[must_use]
    pub fn secret_values(&self) -> Vec<&SecretString> {
        match &self.target {
            ResolvedMcpTarget::Remote { headers, .. } => headers.values().collect(),
            ResolvedMcpTarget::Local { env, .. } => env.values().collect(),
        }
    }
}

type EnvReader<'a> = Box<dyn Fn(&str) -> Option<String> + 'a>;

/// Environment snapshot used to expand templates and resolve local executables.
pub struct McpEnv<'a> {
    read_env: EnvReader<'a>,
    home: Option<PathBuf>,
    path: Option<OsString>,
    current_dir: Option<PathBuf>,
}

impl fmt::Debug for McpEnv<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpEnv")
            .field("has_home", &self.home.is_some())
            .field("has_path", &self.path.is_some())
            .field("has_current_dir", &self.current_dir.is_some())
            .finish_non_exhaustive()
    }
}

impl<'a> McpEnv<'a> {
    /// Captures the current process environment, home directory, `PATH`, and working directory.
    #[must_use]
    pub fn from_process() -> Self {
        Self {
            read_env: Box::new(|name| env::var(name).ok()),
            home: env::home_dir(),
            path: env::var_os("PATH"),
            current_dir: env::current_dir().ok(),
        }
    }

    /// Creates an isolated environment with no inherited variables, home, `PATH`, or working directory.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            read_env: Box::new(|_| None),
            home: None,
            path: None,
            current_dir: None,
        }
    }

    /// Replaces the environment variable reader.
    #[must_use]
    pub fn with_env(mut self, read_env: impl Fn(&str) -> Option<String> + 'a) -> Self {
        self.read_env = Box::new(read_env);
        self
    }

    /// Sets the home directory used for `${userHome}` expansion.
    #[must_use]
    pub fn with_home(mut self, home: Option<PathBuf>) -> Self {
        self.home = home;
        self
    }

    /// Sets the `PATH` searched for unqualified local executables.
    #[must_use]
    pub fn with_path(mut self, path: Option<OsString>) -> Self {
        self.path = path;
        self
    }

    /// Sets the fallback working directory when a local entry omits `cwd`.
    #[must_use]
    pub fn with_current_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.current_dir = dir;
        self
    }
}

/// Destination-bound secret map stored in a server's `mcp:<sha256>` account.
#[derive(Serialize, Deserialize)]
pub(crate) struct SavedMcpSecrets {
    pub(crate) destination: String,
    pub(crate) values: BTreeMap<String, String>,
}

/// Non-blocking result of validating and resolving an MCP target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpTargetCheck {
    /// Non-blocking warnings (such as non-loopback `http://`).
    pub warnings: Vec<String>,
    /// Resolution failure message when the destination cannot currently be resolved.
    pub error: Option<String>,
}

pub(crate) enum ResolvedDest {
    Remote {
        url: String,
        destination: String,
        warnings: Vec<String>,
    },
    Local {
        command: PathBuf,
        args: Vec<String>,
        cwd: PathBuf,
        destination: String,
        warnings: Vec<String>,
    },
}

impl ResolvedDest {
    pub(crate) fn destination(&self) -> &str {
        match self {
            Self::Remote { destination, .. } | Self::Local { destination, .. } => destination,
        }
    }

    pub(crate) fn warnings(&self) -> &[String] {
        match self {
            Self::Remote { warnings, .. } | Self::Local { warnings, .. } => warnings,
        }
    }
}

pub(crate) fn mcp_secret_account(name: &str) -> String {
    format!("{MCP_SECRET_PREFIX}{}", sha256_hex(name.as_bytes()))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let sum = digest(&SHA256, bytes);
    let mut out = String::with_capacity(sum.as_ref().len() * 2);
    for byte in sum.as_ref() {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(crate) fn encode_mcp_secrets(secrets: &SavedMcpSecrets) -> Result<Vec<u8>, Error> {
    serde_json::to_vec(secrets).map_err(|_| {
        Error::setup(
            "mcp_secret_encode",
            "could not encode MCP server credentials",
        )
    })
}

pub(crate) fn decode_mcp_secrets(bytes: &[u8]) -> Result<SavedMcpSecrets, Error> {
    serde_json::from_slice(bytes).map_err(|_| {
        Error::setup(
            "invalid_secret",
            "invalid stored MCP server credentials; re-enter and save them",
        )
    })
}

pub(crate) fn validate_mcp_name(raw: &str) -> Result<String, Error> {
    let name = raw.trim();
    if name.is_empty() || name.len() > MAX_MCP_NAME_BYTES {
        return Err(Error::setup(
            "invalid_mcp_name",
            "MCP server name must be 1 to 256 UTF-8 bytes",
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(Error::setup(
            "invalid_mcp_name",
            "MCP server name must not contain control characters",
        ));
    }
    Ok(name.to_owned())
}

pub(crate) fn ensure_server_capacity(count: usize) -> Result<(), Error> {
    if count >= MAX_MCP_SERVERS {
        return Err(Error::setup(
            "too_many_mcp_servers",
            "cannot store more than 128 MCP servers",
        ));
    }
    Ok(())
}

/// Validates input shape, duplicate keys, reserved headers, and supplied secret values.
pub(crate) fn validate_target_input(
    input: &McpTargetInput,
) -> Result<(McpTarget, BTreeMap<String, Option<String>>), Error> {
    match input {
        McpTargetInput::Remote { url, headers } => {
            let trimmed_url = url.trim();
            validate_url_template(trimmed_url)?;
            let map = validate_header_rows(headers)?;
            let header_keys = map.keys().cloned().collect();
            Ok((
                McpTarget::Remote {
                    url: trimmed_url.to_owned(),
                    header_keys,
                },
                map,
            ))
        }
        McpTargetInput::Local {
            command,
            args,
            cwd,
            env,
        } => {
            let trimmed_cmd = command.trim();
            if trimmed_cmd.is_empty() || trimmed_cmd.chars().any(char::is_control) {
                return Err(Error::setup(
                    "invalid_mcp_command",
                    "MCP command must be non-empty without control characters",
                ));
            }
            validate_template_syntax(trimmed_cmd, "command")?;
            for arg in args {
                if arg.contains('\0') {
                    return Err(Error::setup(
                        "invalid_mcp_args",
                        "MCP arguments must not contain NUL characters",
                    ));
                }
                validate_template_syntax(arg, "argument")?;
            }
            let normalized_cwd = match cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(dir) => {
                    if dir.chars().any(char::is_control) {
                        return Err(Error::setup(
                            "invalid_mcp_cwd",
                            "MCP working directory must not contain control characters",
                        ));
                    }
                    validate_template_syntax(dir, "working directory")?;
                    Some(dir.to_owned())
                }
                None => None,
            };
            let map = validate_env_rows(env)?;
            let env_keys = map.keys().cloned().collect();
            Ok((
                McpTarget::Local {
                    command: trimmed_cmd.to_owned(),
                    args: args.clone(),
                    cwd: normalized_cwd,
                    env_keys,
                },
                map,
            ))
        }
    }
}

/// Checks an unsaved target input using `env` without reading or writing storage.
#[must_use]
pub fn check_mcp_target(input: &McpTargetInput, env: &McpEnv<'_>) -> McpTargetCheck {
    let Ok((target, _)) = validate_target_input(input) else {
        return McpTargetCheck {
            warnings: Vec::new(),
            error: Some("invalid MCP target configuration".to_owned()),
        };
    };
    match resolve_target(&target, env) {
        Ok(resolved) => McpTargetCheck {
            warnings: resolved.warnings().to_vec(),
            error: None,
        },
        Err(err) => McpTargetCheck {
            warnings: Vec::new(),
            error: Some(err.message),
        },
    }
}

fn validate_url_template(raw: &str) -> Result<(), Error> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(Error::setup(
            "invalid_url",
            "enter an absolute HTTP or HTTPS MCP URL without control characters",
        ));
    }
    let has_scheme = ["http://", "https://"].iter().any(|scheme| {
        raw.get(..scheme.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
    });
    if !has_scheme {
        return Err(Error::setup(
            "invalid_url",
            "MCP URL must start with http:// or https://",
        ));
    }
    validate_template_syntax(raw, "URL")?;
    if raw.contains("${") {
        if raw.contains('#') {
            return Err(Error::setup(
                "invalid_url",
                "MCP URL must not include a fragment",
            ));
        }
        if let Some((_, after_scheme)) = raw.split_once("://") {
            let authority_end = after_scheme
                .find(['/', '?', '#'])
                .unwrap_or(after_scheme.len());
            if after_scheme[..authority_end].contains('@') {
                return Err(Error::setup(
                    "invalid_url",
                    "MCP URL must not embed credentials (user:pass@)",
                ));
            }
        }
    } else {
        let _ = parse_mcp_url(raw)?;
    }
    Ok(())
}

pub(crate) fn parse_mcp_url(raw: &str) -> Result<(Url, Vec<String>), Error> {
    let parsed = Url::parse(raw).map_err(|_| {
        Error::setup(
            "invalid_url",
            "enter a valid HTTP or HTTPS MCP URL without credentials or fragments",
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(Error::setup(
            "invalid_url",
            "MCP URL must use the http or https scheme",
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(Error::setup(
            "invalid_url",
            "MCP URL must not embed credentials (user:pass@)",
        ));
    }
    if parsed.fragment().is_some() {
        return Err(Error::setup(
            "invalid_url",
            "MCP URL must not include a fragment",
        ));
    }
    if parsed.host().is_none() || matches!(parsed.host(), Some(Host::Domain(""))) {
        return Err(Error::setup(
            "invalid_url",
            "MCP URL requires a host name or address",
        ));
    }
    let mut warnings = Vec::new();
    if parsed.scheme() == "http" && !is_loopback_host(&parsed) {
        warnings.push("remote URL uses http:// instead of https:// on a non-loopback host".into());
    }
    Ok((parsed, warnings))
}

fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

pub(crate) fn validate_header_rows(
    rows: &[McpKeyValue],
) -> Result<BTreeMap<String, Option<String>>, Error> {
    let mut seen = BTreeSet::new();
    let mut out = BTreeMap::new();
    for row in rows {
        let name = row.key.trim();
        if !is_valid_header_name(name) {
            return Err(Error::setup(
                "invalid_mcp_header",
                "MCP header name contains invalid HTTP token characters",
            ));
        }
        let lower = name.to_ascii_lowercase();
        if RESERVED_HEADERS.contains(&lower.as_str()) {
            return Err(Error::setup(
                "invalid_mcp_header",
                format!("header `{name}` is reserved by the MCP client"),
            ));
        }
        if !seen.insert(lower) {
            return Err(Error::setup(
                "invalid_mcp_header",
                format!("duplicate MCP header `{name}`"),
            ));
        }
        let value = row
            .value
            .as_deref()
            .map(|raw| validate_mcp_value(raw, "header value"))
            .transpose()?;
        out.insert(name.to_owned(), value);
    }
    Ok(out)
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn validate_env_rows(rows: &[McpKeyValue]) -> Result<BTreeMap<String, Option<String>>, Error> {
    let mut seen = BTreeSet::new();
    let mut out = BTreeMap::new();
    for row in rows {
        let name = row.key.trim();
        if !is_valid_env_name(name) {
            return Err(Error::setup(
                "invalid_mcp_env",
                "MCP environment variable name is invalid",
            ));
        }
        let dedup_key = if cfg!(windows) {
            name.to_ascii_uppercase()
        } else {
            name.to_owned()
        };
        if !seen.insert(dedup_key) {
            return Err(Error::setup(
                "invalid_mcp_env",
                format!("duplicate MCP environment variable `{name}`"),
            ));
        }
        let value = row
            .value
            .as_deref()
            .map(|raw| validate_mcp_value(raw, "environment value"))
            .transpose()?;
        out.insert(name.to_owned(), value);
    }
    Ok(out)
}

fn is_valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('=')
        && !name.chars().any(char::is_control)
        && !name.chars().any(char::is_whitespace)
}

pub(crate) fn validate_mcp_value(raw: &str, kind: &str) -> Result<String, Error> {
    let trimmed = raw.trim_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return Err(Error::setup(
            "invalid_secret",
            format!("MCP {kind} must not be empty"),
        ));
    }
    if trimmed.chars().count() > MAX_MCP_VALUE_CHARS {
        return Err(Error::setup(
            "invalid_secret",
            format!("MCP {kind} exceeds {MAX_MCP_VALUE_CHARS} characters"),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(Error::setup(
            "invalid_secret",
            format!("MCP {kind} must not contain control characters"),
        ));
    }
    validate_template_syntax(trimmed, kind)?;
    Ok(trimmed.to_owned())
}

fn validate_expanded_header_value(value: &str) -> Result<SecretString, Error> {
    if value.is_empty() {
        return Err(Error::setup(
            "invalid_mcp_header",
            "expanded MCP header value is empty",
        ));
    }
    if !value
        .bytes()
        .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b) || b >= 0x80)
    {
        return Err(Error::setup(
            "invalid_mcp_header",
            "expanded MCP header value contains invalid HTTP header bytes",
        ));
    }
    SecretString::new(value)
}

fn validate_template_syntax(text: &str, field: &str) -> Result<(), Error> {
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            return Ok(());
        };
        let inner = &after[..end];
        if let Some(name) = inner.strip_prefix("env:") {
            let valid = !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
            if !valid {
                return Err(Error::setup(
                    "invalid_mcp_template",
                    format!("MCP {field} uses a malformed ${{env:...}} variable name"),
                ));
            }
        }
        rest = &after[end + 1..];
    }
    Ok(())
}

/// Expands `${env:NAME}` and `${userHome}` once, leaving other `${...}` forms verbatim.
pub(crate) fn expand_once(text: &str, env: &McpEnv<'_>, field: &str) -> Result<String, Error> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return Ok(out);
        };
        let inner = &after[..end];
        if let Some(name) = inner.strip_prefix("env:") {
            let valid = !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
            if !valid {
                return Err(Error::setup(
                    "invalid_mcp_template",
                    format!("MCP {field} uses a malformed ${{env:...}} variable name"),
                ));
            }
            let value = (env.read_env)(name).ok_or_else(|| {
                Error::setup(
                    "mcp_env_unset",
                    format!("MCP {field} uses ${{env:{name}}}, and {name} is not set"),
                )
            })?;
            out.push_str(&value);
        } else if inner == "userHome" {
            let home = env.home.as_ref().ok_or_else(|| {
                Error::setup(
                    "mcp_home_missing",
                    format!("MCP {field} uses ${{userHome}}, and no home directory is available"),
                )
            })?;
            out.push_str(&home.to_string_lossy());
        } else {
            out.push_str("${");
            out.push_str(inner);
            out.push('}');
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

pub(crate) fn resolve_target(target: &McpTarget, env: &McpEnv<'_>) -> Result<ResolvedDest, Error> {
    match target {
        McpTarget::Remote { url, .. } => {
            let expanded = expand_once(url, env, "URL")?;
            let (parsed, warnings) = parse_mcp_url(&expanded)?;
            let url = parsed.to_string();
            let dest_json = serde_json::to_vec(&json!(["http", &url]))
                .map_err(|_| Error::setup("mcp_target", "could not encode MCP destination"))?;
            Ok(ResolvedDest::Remote {
                url,
                destination: sha256_hex(&dest_json),
                warnings,
            })
        }
        McpTarget::Local {
            command, args, cwd, ..
        } => resolve_local_target(command, args, cwd.as_deref(), env),
    }
}

fn resolve_local_target(
    raw_command: &str,
    raw_args: &[String],
    raw_cwd: Option<&str>,
    env: &McpEnv<'_>,
) -> Result<ResolvedDest, Error> {
    let program = expand_once(raw_command, env, "command")?;
    if program.trim().is_empty() || program.chars().any(char::is_control) {
        return Err(Error::setup(
            "invalid_mcp_command",
            "expanded MCP command is empty or contains control characters",
        ));
    }
    let cwd_raw = match raw_cwd {
        Some(dir) => PathBuf::from(expand_once(dir, env, "working directory")?),
        None => env.current_dir.clone().ok_or_else(|| {
            Error::setup("mcp_cwd_missing", "MCP working directory is unavailable")
        })?,
    };
    let cwd = cwd_raw.canonicalize().map_err(|_| {
        Error::setup(
            "mcp_cwd_missing",
            "MCP working directory does not exist or cannot be accessed",
        )
    })?;
    if !cwd.is_dir() {
        return Err(Error::setup(
            "mcp_cwd_missing",
            "MCP working directory is not a directory",
        ));
    }
    let expanded_args = raw_args
        .iter()
        .map(|arg| expand_once(arg, env, "argument"))
        .collect::<Result<Vec<_>, _>>()?;
    let candidate = find_executable(&program, &cwd, env.path.as_deref())?;
    let command = candidate.canonicalize().map_err(|_| {
        Error::setup(
            "mcp_executable_missing",
            "MCP executable does not exist or cannot be accessed",
        )
    })?;
    check_executable_rules(&command)?;
    let dest_json = serde_json::to_vec(&json!(["stdio", &command, &expanded_args, &cwd]))
        .map_err(|_| Error::setup("mcp_target", "could not encode MCP destination"))?;
    Ok(ResolvedDest::Local {
        command,
        args: expanded_args,
        cwd,
        destination: sha256_hex(&dest_json),
        warnings: Vec::new(),
    })
}

fn find_executable(
    program: &str,
    cwd: &Path,
    path_env: Option<&std::ffi::OsStr>,
) -> Result<PathBuf, Error> {
    let path = Path::new(program);
    if path.components().count() > 1 {
        let joined = cwd.join(path);
        if joined.is_file() {
            return Ok(joined);
        }
        return Err(Error::setup(
            "mcp_executable_missing",
            "MCP executable was not found at the specified path",
        ));
    }
    let Some(path_var) = path_env else {
        return Err(Error::setup(
            "mcp_executable_missing",
            "MCP command was not found on PATH",
        ));
    };
    env::split_paths(path_var)
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| {
            [
                dir.join(program),
                dir.join(format!("{program}{}", env::consts::EXE_SUFFIX)),
            ]
        })
        .find(|file| file.is_file())
        .ok_or_else(|| {
            Error::setup(
                "mcp_executable_missing",
                "MCP command was not found on PATH",
            )
        })
}

fn check_executable_rules(command: &Path) -> Result<(), Error> {
    if !command.is_file() {
        return Err(Error::setup(
            "mcp_executable_missing",
            "MCP executable path is not a regular file",
        ));
    }
    if cfg!(windows)
        && !command
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return Err(Error::setup(
            "mcp_executable_invalid",
            "specify an executable .exe and literal arguments on Windows",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(command)
            .map_err(|_| {
                Error::setup(
                    "mcp_executable_missing",
                    "MCP executable metadata cannot be read",
                )
            })?
            .permissions()
            .mode();
        if mode & 0o111 == 0 {
            return Err(Error::setup(
                "mcp_executable_invalid",
                "MCP executable does not have execute permission",
            ));
        }
    }
    Ok(())
}

pub(crate) fn expand_secret_map(
    raw: &BTreeMap<String, String>,
    env: &McpEnv<'_>,
    is_remote: bool,
) -> Result<BTreeMap<String, SecretString>, Error> {
    let mut out = BTreeMap::new();
    for (key, value) in raw {
        let field = if is_remote {
            format!("header `{key}`")
        } else {
            format!("environment variable `{key}`")
        };
        let expanded = expand_once(value, env, &field)?;
        let secret = if is_remote {
            validate_expanded_header_value(&expanded)?
        } else {
            SecretString::new(expanded).map_err(|_| {
                Error::setup("invalid_secret", format!("expanded MCP {field} is empty"))
            })?
        };
        out.insert(key.clone(), secret);
    }
    Ok(out)
}
