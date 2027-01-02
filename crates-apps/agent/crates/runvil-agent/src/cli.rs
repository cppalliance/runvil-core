//! Command-line flag parsing and boundary conversion into `agent-host` and
//! `inspect` requests.

mod daemon;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::PathBuf;

use agent_host::{
    InputSource, JournalOptions, ModelOptions, PluginOptions, ReplaySpec, RunRequest, TraceTarget,
};
use clap::error::ErrorKind;
use clap::{Args, Command, CommandFactory, FromArgMatches, Parser, Subcommand};
use runvil_harness::harness::RunId;
use runvil_harness_journal::{ForkPoint, StopCondition};
use runvil_host::client::RateLimit;
use runvil_types::{ErrorCode, SecretString};
use serde_json::{Map, Value};

use crate::diagnostics::{Diagnostic, ErrorFormat, ExitKind};

pub(crate) use daemon::DaemonArgs;

#[derive(Debug, PartialEq)]
pub(crate) enum ParseOutcome {
    Onboarding,
    Help(String),
    HelpModel,
    Exec(Vec<OsString>),
    Daemon(Box<DaemonArgs>),
    Doc(Box<DocArgs>),
    Auth(Box<AuthArgs>),
    Models(Box<ModelsArgs>),
    Serve(Box<ServeArgs>),
    Mcp(Box<McpArgs>),
    Service(Box<ServiceArgs>),
    Schema(SchemaArgs),
    Describe(Box<DescribeArgs>),
    Run {
        request: Box<RunRequest>,
        stdin_prompt: bool,
        no_keyring: bool,
        no_daemon: bool,
        error_format: ErrorFormat,
    },
    Runs(RunsArgs),
    Inspect(Box<InspectArgs>),
}

#[derive(Debug, PartialEq, Args)]
pub(crate) struct ServeArgs {
    #[arg(
        long,
        value_name = "PORT",
        help = "Loopback TCP port on 127.0.0.1 (overrides RUNVIL_SERVE_PORT; default 8190; 0 for ephemeral)"
    )]
    pub(crate) port: Option<u16>,
    #[arg(
        long = "idle-timeout",
        value_name = "SECONDS",
        value_parser = parse_positive_u64,
        help = "Exit automatically after SECONDS with zero active jobs (omit to stay running)"
    )]
    pub(crate) idle_timeout: Option<NonZeroU64>,
    #[arg(
        long = "search-rps",
        value_name = "RPS",
        value_parser = parse_search_rps,
        help = "Brave requests per second per key, shared across concurrent runs and retries"
    )]
    pub(crate) search_rps: Option<f64>,
    #[arg(
        long = "max-concurrency",
        value_name = "N",
        value_parser = parse_positive_usize,
        help = "Per-run task concurrency ceiling (default 8)"
    )]
    pub(crate) max_concurrency: Option<NonZeroUsize>,
    #[arg(
        long = "no-keyring",
        help = "Skip OS keyring and encrypted vault credential lookups"
    )]
    pub(crate) no_keyring: bool,
    #[arg(
        long = "no-sheet-refresh",
        help = "Disable background refresh of cloud-provider-models.json.gz (also RUNVIL_NO_SHEET_REFRESH=1)"
    )]
    pub(crate) no_sheet_refresh: bool,
    #[arg(
        long = "catalog",
        value_name = "SLUG=DIR",
        value_parser = parse_catalog_mount_spec,
        help = "Mount prompt directory DIR as a published MCP catalog at /mcp/<SLUG> (repeatable)"
    )]
    pub(crate) catalogs: Vec<(String, PathBuf)>,
    #[arg(
        long = "catalog-token",
        value_name = "SLUG=TOKEN",
        value_parser = parse_catalog_token_spec,
        help = "Require scoped Bearer TOKEN on /mcp/<SLUG> (repeatable; SLUG must match a --catalog)"
    )]
    pub(crate) catalog_tokens: Vec<(String, SecretString)>,
    #[arg(
        long = "error-format",
        value_enum,
        default_value_t = ErrorFormat::Text,
        value_name = "FMT",
        help = "Diagnostic format on stderr: text (default) or json"
    )]
    pub(crate) error_format: ErrorFormat,
}

#[derive(Debug, PartialEq, Args)]
pub(crate) struct McpArgs {
    #[arg(
        long,
        value_name = "URL",
        conflicts_with_all = ["catalog", "workspace", "no_daemon"],
        value_parser = parse_non_empty_string,
        help = "Connect directly to an existing MCP HTTP endpoint instead of daemon discovery"
    )]
    pub(crate) url: Option<String>,
    #[arg(
        long,
        value_name = "SLUG",
        conflicts_with_all = ["url", "workspace", "no_daemon"],
        value_parser = parse_catalog_slug,
        help = "Bridge stdio to the mounted prompt catalog `/mcp/<SLUG>` on `runvil serve`"
    )]
    pub(crate) catalog: Option<String>,
    #[arg(
        long,
        value_name = "DIR",
        conflicts_with_all = ["url", "catalog", "token", "no_autostart"],
        value_parser = parse_non_empty_path,
        help = "Serve prompt directory DIR directly over stdio as a standalone prompt-catalog MCP server"
    )]
    pub(crate) workspace: Option<PathBuf>,
    #[arg(
        long,
        value_name = "TOKEN",
        conflicts_with = "workspace",
        value_parser = parse_secret_token,
        help = "Bearer token sent when bridging (for `--catalog`, also read from RUNVIL_CATALOG_TOKEN)"
    )]
    pub(crate) token: Option<SecretString>,
    #[arg(
        long,
        value_name = "PORT",
        help = "Preferred daemon port if auto-starting `runvil serve` (default 8190)"
    )]
    pub(crate) port: Option<u16>,
    #[arg(
        long = "no-autostart",
        conflicts_with_all = ["workspace", "no_daemon"],
        help = "Fail instead of auto-starting a detached `runvil serve` daemon"
    )]
    pub(crate) no_autostart: bool,
    #[arg(
        long = "no-daemon",
        conflicts_with_all = ["url", "catalog", "no_autostart"],
        help = "Run `--workspace` live inference in-process without contacting `runvil serve` (also RUNVIL_NO_DAEMON=1)"
    )]
    pub(crate) no_daemon: bool,
    #[arg(
        long = "idle-timeout",
        value_name = "SECONDS",
        value_parser = parse_positive_u64,
        help = "Idle shutdown seconds passed when auto-starting `runvil serve` (default 1800)"
    )]
    pub(crate) idle_timeout: Option<NonZeroU64>,
    #[arg(
        long = "search-rps",
        value_name = "RPS",
        value_parser = parse_search_rps,
        help = "Brave requests per second per key when auto-starting `runvil serve`"
    )]
    pub(crate) search_rps: Option<f64>,
    #[arg(
        long = "max-concurrency",
        value_name = "N",
        value_parser = parse_positive_usize,
        help = "Per-run task concurrency ceiling when auto-starting `runvil serve` (default 8)"
    )]
    pub(crate) max_concurrency: Option<NonZeroUsize>,
    #[arg(
        long = "no-keyring",
        help = "Skip OS keyring lookups when auto-starting `runvil serve` or serving `--workspace`"
    )]
    pub(crate) no_keyring: bool,
    #[arg(
        long = "error-format",
        value_enum,
        default_value_t = ErrorFormat::Text,
        value_name = "FMT",
        help = "Diagnostic format on stderr: text (default) or json"
    )]
    pub(crate) error_format: ErrorFormat,
}

#[derive(Debug, PartialEq, Args)]
pub(crate) struct ServiceArgs {
    #[command(subcommand)]
    pub(crate) action: ServiceAction,
    #[arg(
        long,
        global = true,
        value_name = "PORT",
        help = "Loopback TCP port for `runvil serve` (default 8190)"
    )]
    pub(crate) port: Option<u16>,
    #[arg(
        long = "search-rps",
        global = true,
        value_name = "RPS",
        value_parser = parse_search_rps,
        help = "Brave requests per second per key for the installed background service"
    )]
    pub(crate) search_rps: Option<f64>,
    #[arg(
        long = "max-concurrency",
        global = true,
        value_name = "N",
        value_parser = parse_positive_usize,
        help = "Per-run task concurrency ceiling for the installed background service (default 8)"
    )]
    pub(crate) max_concurrency: Option<NonZeroUsize>,
    #[arg(
        long = "no-keyring",
        global = true,
        help = "Configure the service with `--no-keyring`"
    )]
    pub(crate) no_keyring: bool,
    #[arg(long, global = true, help = "Emit JSON status output")]
    pub(crate) json: bool,
    #[arg(
        long = "error-format",
        global = true,
        value_enum,
        default_value_t = ErrorFormat::Text,
        value_name = "FMT",
        help = "Diagnostic format on stderr: text (default) or json"
    )]
    pub(crate) error_format: ErrorFormat,
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub(crate) enum ServiceAction {
    #[command(about = "Register and start `runvil serve` as an OS user logon service")]
    Install,
    #[command(about = "Stop the running daemon and remove the OS user logon service")]
    Uninstall,
    #[command(about = "Show OS service registration and live daemon health")]
    Status,
    #[command(about = "Start `runvil serve` in the background if not already running")]
    Start,
    #[command(about = "Gracefully stop the running `runvil serve` daemon")]
    Stop,
    #[command(
        about = "Force-stop all local servers and discovered bridges using this executable, interrupting jobs"
    )]
    Kill,
    #[command(
        name = "prepare-upgrade",
        about = "Record service state, stop the daemon and helpers, and verify the install directory is ready to upgrade"
    )]
    PrepareUpgrade(PrepareUpgradeArgs),
    #[command(
        name = "finish-upgrade",
        about = "Restore the OS background service from saved upgrade state"
    )]
    FinishUpgrade(FinishUpgradeArgs),
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct PrepareUpgradeArgs {
    #[arg(
        long = "install-dir",
        value_name = "DIR",
        value_parser = parse_non_empty_path,
        help = "Installation root directory whose binaries are being upgraded"
    )]
    pub(crate) install_dir: PathBuf,
    #[arg(
        long = "state-file",
        value_name = "PATH",
        value_parser = parse_non_empty_path,
        help = "Path to write pre-upgrade service state JSON atomically"
    )]
    pub(crate) state_file: PathBuf,
    #[arg(
        long,
        help = "Proceed even when daemon jobs or GUI applications are running"
    )]
    pub(crate) force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub(crate) struct FinishUpgradeArgs {
    #[arg(
        long = "state-file",
        value_name = "PATH",
        value_parser = parse_non_empty_path,
        help = "Path to the pre-upgrade service state JSON written by `prepare-upgrade`"
    )]
    pub(crate) state_file: PathBuf,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct SchemaArgs {
    #[arg(
        short = 'o',
        long = "output",
        visible_alias = "out",
        value_name = "PATH",
        value_parser = parse_non_empty_path,
        help = "Write the OpenAPI 3.1 JSON document atomically to PATH (default: stdout)"
    )]
    pub(crate) output: Option<PathBuf>,
    #[arg(
        long = "catalog",
        value_name = "SLUG=DIR",
        value_parser = parse_catalog_mount_spec,
        help = "Include offline prompt-catalog `/mcp/<SLUG>` routes and tool schemas from DIR (repeatable)"
    )]
    pub(crate) catalogs: Vec<(String, PathBuf)>,
    #[arg(
        long = "error-format",
        value_enum,
        default_value_t = ErrorFormat::Text,
        value_name = "FMT",
        help = "Diagnostic format on stderr: text (default) or json"
    )]
    pub(crate) error_format: ErrorFormat,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct ModelsArgs {
    #[command(subcommand)]
    pub(crate) action: Option<ModelsSubcommand>,
    #[arg(
        long,
        value_name = "ID",
        value_parser = parse_non_empty_string,
        help = "Filter model discovery to a single configured provider (`anthropic`, `unsloth`, etc.)"
    )]
    pub(crate) provider: Option<String>,
    #[arg(
        long = "no-daemon",
        help = "List models or check tool calling in this process instead of using `runvil serve` (also RUNVIL_NO_DAEMON=1)"
    )]
    pub(crate) no_daemon: bool,
    #[arg(long, global = true, help = "Emit JSON output")]
    pub(crate) json: bool,
    #[arg(
        long = "error-format",
        global = true,
        value_enum,
        default_value_t = ErrorFormat::Text,
        value_name = "FMT",
        help = "Diagnostic format on stderr: text (default) or json"
    )]
    pub(crate) error_format: ErrorFormat,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum ModelsSubcommand {
    #[command(about = "Inspect, set, or clear the persistent default model")]
    Default(ModelsDefaultArgs),
    #[command(
        about = "Check basic tool calling. The provider may charge for one request, even on timeout",
        after_help = "The daemon shares ongoing checks and saves confirmed results until reload or exit. A lost reply can still cost money. Obtain fresh consent before retrying."
    )]
    ProbeTools {
        #[arg(
            value_name = "MODEL",
            help = r#"A full slug from `runvil models --json` or a JSON object such as '{"model":"local/reviewer","thinking":false}'"#
        )]
        model: String,
        #[arg(
            long,
            required = true,
            help = "Accept a possible charge for this invocation"
        )]
        allow_charge: bool,
    },
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct ModelsDefaultArgs {
    #[arg(
        value_name = "MODEL",
        conflicts_with = "clear",
        value_parser = parse_non_empty_string,
        help = "Model slug (`<provider>/<model>`) to save as the default model; omit to inspect"
    )]
    pub(crate) model: Option<String>,
    #[arg(long, help = "Clear the saved default model")]
    pub(crate) clear: bool,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct AuthArgs {
    #[command(subcommand)]
    pub(crate) action: Option<AuthSubcommand>,
    #[arg(
        long,
        value_name = "PROVIDER",
        value_parser = parse_non_empty_string,
        help = "Scroll and focus a specific provider card when opening the console"
    )]
    pub(crate) focus: Option<String>,
    #[arg(
        long = "no-open",
        help = "Start the console without launching a browser window"
    )]
    pub(crate) no_open: bool,
    #[arg(
        long = "error-format",
        global = true,
        value_enum,
        default_value_t = ErrorFormat::Text,
        value_name = "FMT",
        help = "Diagnostic format on stderr: text (default) or json"
    )]
    pub(crate) error_format: ErrorFormat,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum AuthSubcommand {
    #[command(about = "Launch the local Runvil Credentials browser console (default)")]
    Ui(AuthUiArgs),
    #[command(about = "List configured status and masked hints for all providers")]
    Status(AuthStatusArgs),
    #[command(about = "Store or replace an API key in the OS keyring / encrypted vault")]
    Set(AuthSetArgs),
    #[command(about = "Delete a stored API key from the OS keyring / encrypted vault")]
    Remove(AuthRemoveArgs),
    #[command(about = "Run a live HTTP verification probe for one or all configured keys")]
    Test(AuthTestArgs),
    #[command(about = "Mint and store an API key via 1-click browser OAuth PKCE (`openrouter`)")]
    Login(AuthLoginArgs),
    #[command(
        about = "Register or update a custom inference endpoint (RunPod, Unsloth, vLLM, etc.)"
    )]
    AddEndpoint(AuthAddEndpointArgs),
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct TopLoginArgs {
    #[arg(
        value_name = "PROVIDER",
        value_parser = parse_non_empty_string,
        help = "Optional provider to focus (`gemini`, `unsloth`, `runpod`) or mint via PKCE (`openrouter`)"
    )]
    pub(crate) provider: Option<String>,
    #[arg(
        long = "no-open",
        help = "Start console or PKCE flow without launching a browser window"
    )]
    pub(crate) no_open: bool,
    #[arg(
        long = "error-format",
        value_enum,
        default_value_t = ErrorFormat::Text,
        value_name = "FMT",
        help = "Diagnostic format on stderr: text (default) or json"
    )]
    pub(crate) error_format: ErrorFormat,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct AuthAddEndpointArgs {
    #[arg(
        value_name = "ID",
        value_parser = parse_non_empty_string,
        help = "Endpoint prefix used in `--model <ID>/<MODEL>` (for example `runpod-qwen`)"
    )]
    pub(crate) id: String,
    #[arg(
        long = "url",
        value_name = "URL",
        value_parser = parse_non_empty_string,
        help = "HTTP(S) API root URL (for example `https://api.runpod.ai/v2/abc123/openai/v1`)"
    )]
    pub(crate) url: String,
    #[arg(
        long = "name",
        value_name = "TITLE",
        value_parser = parse_non_empty_string,
        help = "Optional display title in `runvil login` / `runvil auth status`"
    )]
    pub(crate) name: Option<String>,
    #[arg(
        long,
        default_value = "openai",
        value_parser = parse_non_empty_string,
        help = "Wire dialect: `openai` (default), `openai-responses`, `anthropic`, or `gemini`"
    )]
    pub(crate) dialect: String,
    #[arg(long, help = "Read optional API key from stdin and store in keyring")]
    pub(crate) stdin: bool,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct AuthUiArgs {
    #[arg(
        long,
        value_name = "PROVIDER",
        value_parser = parse_non_empty_string,
        help = "Scroll and focus a specific provider card when opening the console"
    )]
    pub(crate) focus: Option<String>,
    #[arg(
        long = "no-open",
        help = "Start the console without launching a browser window"
    )]
    pub(crate) no_open: bool,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct AuthStatusArgs {
    #[arg(long, help = "Emit JSON status array")]
    pub(crate) json: bool,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct AuthSetArgs {
    #[arg(
        value_name = "PROVIDER",
        value_parser = parse_non_empty_string,
        help = "Provider ID or environment variable name (for example `gemini`, `brave`, `hf`, or `HF_TOKEN`)"
    )]
    pub(crate) provider: String,
    #[arg(
        long = "url",
        value_name = "URL",
        value_parser = parse_non_empty_string,
        help = "Optional custom Base URL to save alongside the key"
    )]
    pub(crate) url: Option<String>,
    #[arg(long, help = "Read the API key from stdin instead of masked TTY input")]
    pub(crate) stdin: bool,
    #[arg(
        long,
        help = "Probe the upstream API endpoint to verify the key before saving"
    )]
    pub(crate) verify: bool,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct AuthRemoveArgs {
    #[arg(
        value_name = "PROVIDER",
        value_parser = parse_non_empty_string,
        help = "Provider id or env var name to delete from stored credentials"
    )]
    pub(crate) provider: String,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct AuthTestArgs {
    #[arg(
        value_name = "PROVIDER",
        value_parser = parse_non_empty_string,
        help = "Optional provider id to verify; omit to verify all configured credentials"
    )]
    pub(crate) provider: Option<String>,
    #[arg(long, help = "Emit JSON verification report")]
    pub(crate) json: bool,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct AuthLoginArgs {
    #[arg(
        value_name = "PROVIDER",
        default_value = "openrouter",
        value_parser = parse_non_empty_string,
        help = "OAuth PKCE provider (`openrouter`)"
    )]
    pub(crate) provider: String,
    #[arg(
        long = "no-open",
        help = "Print the authorization URL without opening a browser"
    )]
    pub(crate) no_open: bool,
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct DocArgs {
    #[arg(
        value_name = "TOPIC",
        help = "Request one or more scopes together. Use `manual` for syntax, `reference/<global>` for Lua APIs, and `<pack>/<tool>` for tools. Omit topics for the index."
    )]
    pub(crate) topics: Vec<String>,
    #[arg(
        long = "plugins-dir",
        value_name = "DIR",
        value_parser = parse_non_empty_path,
        help = "Additional directory to search for shared-library plugins"
    )]
    pub(crate) plugin_dirs: Vec<PathBuf>,
    #[arg(
        long = "plugin",
        value_name = "PATH",
        value_parser = parse_non_empty_path,
        help = "Explicit plugin library path (disables implicit discovery)"
    )]
    pub(crate) plugin_files: Vec<PathBuf>,
    #[arg(long = "no-user-plugins", help = "Skip ~/.runvil/plugins")]
    pub(crate) no_user_plugins: bool,
    #[arg(
        long = "no-system-plugins",
        help = "Skip the platform system plugins directory"
    )]
    pub(crate) no_system_plugins: bool,
    #[arg(
        long = "no-default-plugins",
        help = "Skip user, system, and built-in linked plugins"
    )]
    pub(crate) no_default_plugins: bool,
    #[arg(
        long = "error-format",
        value_enum,
        default_value_t = ErrorFormat::Text,
        value_name = "FMT",
        help = "Diagnostic format on stderr: text (default) or json"
    )]
    pub(crate) error_format: ErrorFormat,
}

impl DocArgs {
    pub(crate) fn plugin_options(&self) -> PluginOptions {
        PluginOptions {
            dirs: self.plugin_dirs.clone(),
            files: self.plugin_files.clone(),
            no_user: self.no_user_plugins,
            no_system: self.no_system_plugins,
            no_default: self.no_default_plugins,
        }
    }
}

#[derive(Debug, Default, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI flag table mirrors documented boolean switches"
)]
pub(crate) struct CommonRunArgs {
    pub(crate) input: Option<InputSource>,
    pub(crate) output: Option<PathBuf>,
    pub(crate) include_dirs: Vec<PathBuf>,
    pub(crate) plugin_dirs: Vec<PathBuf>,
    pub(crate) plugin_files: Vec<PathBuf>,
    pub(crate) no_user_plugins: bool,
    pub(crate) no_system_plugins: bool,
    pub(crate) no_default_plugins: bool,
    pub(crate) offline: bool,
    pub(crate) no_keyring: bool,
    pub(crate) no_daemon: bool,
    pub(crate) trace: Option<TraceTarget>,
    pub(crate) workdir: Option<PathBuf>,
    pub(crate) workspace: Option<PathBuf>,
    pub(crate) max_concurrency: Option<NonZeroUsize>,
    pub(crate) brave_key: Option<String>,
    pub(crate) search_rps: Option<f64>,
    pub(crate) model: Option<String>,
    pub(crate) roles: BTreeMap<String, agent_host::RoleAssignment>,
    pub(crate) timeout: Option<NonZeroU64>,
    pub(crate) journal: Option<PathBuf>,
    pub(crate) stop: Option<StopCondition>,
    pub(crate) dump_store: Option<PathBuf>,
    pub(crate) error_format: ErrorFormat,
}

impl CommonRunArgs {
    fn into_request(
        self,
        origin: agent_host::Origin,
        prompt: Option<PathBuf>,
        check: bool,
        replay: Option<ReplaySpec>,
    ) -> (RunRequest, bool, bool, ErrorFormat) {
        let error_format = self.error_format;
        let no_keyring = self.no_keyring;
        let no_daemon = self.no_daemon;
        let req = RunRequest {
            origin,
            prompt,
            check,
            input: self.input,
            output: self.output,
            include_dirs: self.include_dirs,
            workdir: self.workdir,
            timeout: self.timeout,
            max_concurrency: self.max_concurrency,
            trace: self.trace,
            plugins: PluginOptions {
                dirs: self.plugin_dirs,
                files: self.plugin_files,
                no_user: self.no_user_plugins,
                no_system: self.no_system_plugins,
                no_default: self.no_default_plugins,
            },
            model: ModelOptions {
                offline: self.offline,
                model: self.model,
                role_models: self.roles,
                workspace_roles: std::collections::BTreeMap::new(),
                stored_default_model: None,
                catalog_models: Vec::new(),
                brave_key: self.brave_key,
                stored_brave_url: None,
                search_rps: self.search_rps,
                endpoints: Vec::new(),
                invalid_endpoint_urls: Vec::new(),
                hub: None,
            },
            journal: JournalOptions {
                journal: self.journal,
                stop: self.stop,
                dump_store: self.dump_store,
                replay,
            },
        };
        (req, no_keyring, no_daemon, error_format)
    }
}

#[derive(Debug)]
pub(crate) struct DescribeArgs {
    pub(crate) request: agent_host::DescribeRequest,
    pub(crate) stdin_prompt: bool,
    pub(crate) error_format: ErrorFormat,
}

impl PartialEq for DescribeArgs {
    fn eq(&self, other: &Self) -> bool {
        self.request.prompt == other.request.prompt
            && self.request.include_dirs == other.request.include_dirs
            && self.stdin_prompt == other.stdin_prompt
            && self.error_format == other.error_format
            && match (&self.request.origin, &other.request.origin) {
                (agent_host::Origin::File, agent_host::Origin::File) => true,
                (agent_host::Origin::Source(a), agent_host::Origin::Source(b)) => a == b,
                (agent_host::Origin::Directory(a), agent_host::Origin::Directory(b)) => a == b,
                (agent_host::Origin::Workspace(a), agent_host::Origin::Workspace(b)) => a == b,
                _ => false,
            }
    }
}

#[derive(Debug, PartialEq, Eq, Args)]
pub(crate) struct RunsArgs {
    #[arg(
        long,
        value_name = "PATH",
        value_parser = parse_non_empty_path,
        help = "SQLite journal path (overrides RUNVIL_JOURNAL; default `.runvil/journal.db`)"
    )]
    pub(crate) journal: Option<PathBuf>,
    #[arg(long, help = "Emit redacted JSON output")]
    pub(crate) json: bool,
    #[arg(
        long = "error-format",
        value_enum,
        default_value_t = ErrorFormat::Text,
        value_name = "FMT",
        help = "Diagnostic format on stderr: text (default) or json"
    )]
    pub(crate) error_format: ErrorFormat,
}

#[derive(Debug, PartialEq, Eq, Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI flag table mirrors documented inspect switches"
)]
pub(crate) struct InspectArgs {
    #[arg(
        value_name = "RUN_ID",
        allow_negative_numbers = true,
        value_parser = parse_run_id,
        help = "Run ID from the recording message or `runvil runs`"
    )]
    pub(crate) run_id: RunId,
    #[arg(
        long,
        value_name = "PATH",
        value_parser = parse_non_empty_path,
        help = "SQLite journal path (overrides RUNVIL_JOURNAL; default `.runvil/journal.db`)"
    )]
    pub(crate) journal: Option<PathBuf>,
    #[arg(
        long,
        help = "Show per-section token, cache hit, reasoning, tool, and latency table"
    )]
    pub(crate) usage: bool,
    #[arg(
        long,
        value_name = "N",
        value_parser = parse_positive_usize,
        help = "Rank top N individual model calls by uncached input + output tokens"
    )]
    pub(crate) top: Option<NonZeroUsize>,
    #[arg(
        long,
        value_name = "BASE_RUN_ID",
        allow_negative_numbers = true,
        value_parser = parse_run_id,
        help = "Compare token and latency deltas against BASE_RUN_ID in the same journal"
    )]
    pub(crate) diff: Option<RunId>,
    #[arg(long, help = "Include all recorded Event entries")]
    pub(crate) events: bool,
    #[arg(long, help = "Include all recorded Effect and Answer entries")]
    pub(crate) effects: bool,
    #[arg(long, help = "Include full UTF-8 contents of prompt store files")]
    pub(crate) store: bool,
    #[arg(long, help = "Include full UTF-8 contents of tool VFS files")]
    pub(crate) vfs: bool,
    #[command(flatten)]
    pub(crate) archive: InspectArchiveArgs,
    #[arg(
        long,
        value_name = "SEQ",
        help = "Show events and files before SEQ. For a pause, use run.paused_at_seq from inspect --json. Omit --at for the final state"
    )]
    pub(crate) at: Option<usize>,
    #[arg(
        long = "task",
        value_name = "TASK_ID",
        value_parser = parse_non_empty_string,
        help = "Filter timeline, events, effects, rounds and details to one task id (for example `0.1`)"
    )]
    pub(crate) task_id: Option<String>,
    #[arg(long, help = "Emit redacted JSON output")]
    pub(crate) json: bool,
    #[arg(
        long = "error-format",
        value_enum,
        default_value_t = ErrorFormat::Text,
        value_name = "FMT",
        help = "Diagnostic format on stderr: text (default) or json"
    )]
    pub(crate) error_format: ErrorFormat,
}

#[derive(Debug, Default, PartialEq, Eq, Args)]
#[command(
    group(clap::ArgGroup::new("window").args(["events", "effects", "rounds", "details"]).multiple(true)),
    group(clap::ArgGroup::new("payload").args([
        "manifest", "sources", "source", "events", "effects", "rounds", "details",
        "store", "vfs", "read_store", "read_vfs"
    ]).multiple(true))
)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI flag table mirrors documented archive views"
)]
pub(crate) struct InspectArchiveArgs {
    #[arg(
        long,
        help = "Show archived configuration, models, Packs, startup state and source sizes"
    )]
    pub(crate) manifest: bool,
    #[arg(long, help = "Show all archived prompt sources (sensitive)")]
    pub(crate) sources: bool,
    #[arg(
        long,
        value_name = "NAME",
        value_parser = parse_non_empty_string,
        conflicts_with = "sources",
        help = "Show one archived prompt by exact finder name (sensitive)"
    )]
    pub(crate) source: Option<String>,
    #[arg(
        long,
        help = "Show Chat bindings and tools; use JSON for dispatch labels, role members and effective settings"
    )]
    pub(crate) rounds: bool,
    #[arg(
        long,
        help = "Show records with full saved request, answer and event details (sensitive)"
    )]
    pub(crate) details: bool,
    #[arg(
        long,
        value_name = "PATH",
        value_parser = parse_non_empty_string,
        conflicts_with = "store",
        help = "Read one store file by path or chain:path"
    )]
    pub(crate) read_store: Option<String>,
    #[arg(
        long,
        value_name = "PATH",
        value_parser = parse_non_empty_string,
        conflicts_with = "vfs",
        help = "Read one VFS file by path"
    )]
    pub(crate) read_vfs: Option<String>,
    #[arg(
        long,
        value_name = "SEQ",
        requires = "window",
        help = "Start events, effects, rounds or details at this record (inclusive)"
    )]
    pub(crate) from_seq: Option<usize>,
    #[arg(
        long,
        value_name = "N",
        requires = "window",
        help = "Maximum matching records per view (default 50, max 200)"
    )]
    pub(crate) limit: Option<NonZeroUsize>,
    #[arg(
        long,
        value_name = "N",
        requires = "window",
        conflicts_with_all = ["from_seq", "limit"],
        help = "Show the last N matching records per view (max 200)"
    )]
    pub(crate) tail: Option<NonZeroUsize>,
    #[arg(
        long,
        value_name = "N",
        requires = "payload",
        help = "Preview bytes per file, source, manifest or round field, or record payload (default 32768)"
    )]
    pub(crate) max_bytes: Option<NonZeroUsize>,
    #[arg(
        long = "dump-store",
        value_name = "DIR",
        value_parser = parse_non_empty_path,
        help = "Export exact store and VFS bytes to a trusted directory (unredacted)"
    )]
    pub(crate) dump_store: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CliError {
    message: String,
    fix: String,
    pub(crate) error_format: ErrorFormat,
}

impl CliError {
    pub(crate) fn into_diagnostic(self) -> Diagnostic {
        Diagnostic::new(
            ExitKind::UsageOrCheck,
            "cli.usage",
            self.message,
            ErrorCode::InvalidValue.prose(),
            self.fix,
        )
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
enum CliValueError {
    #[error("value must not be empty")]
    EmptyValue,
    #[error("path must not be empty")]
    EmptyPath,
    #[error("--trace= value must not be empty")]
    EmptyTrace,
    #[error("invalid --search-rps value: {0:?}")]
    InvalidSearchRps(String),
    #[error("--search-rps must be greater than 0, got {0:?}")]
    NonPositiveSearchRps(String),
    #[error("--search-rps value out of range: {0:?}")]
    OutOfRangeSearchRps(String),
    #[error("must be a positive integer, got {0:?}")]
    InvalidPositiveInt(String),
    #[error("must be at least 1")]
    ZeroInt,
    #[error("invalid run id: {0:?}")]
    InvalidRunId(String),
    #[error("run id must be a positive integer, got {0}")]
    NonPositiveRunId(i64),
    #[error(
        "expected ROLE=MODEL, ROLE={{...}} or ROLE=[...] (for example writer=local/model or clerks=[\"local/model\"]), got {0:?}"
    )]
    InvalidRoleSpec(String),
    #[error("invalid inline JSON for `--role {role}=...`: {detail}")]
    InvalidRoleJson { role: String, detail: String },
    #[error("expected `SLUG=DIR` (for example `wg21=./wg21-prompts`), got {0:?}")]
    InvalidCatalogSpec(String),
    #[error("expected `SLUG=TOKEN` with a non-empty token")]
    InvalidCatalogTokenSpec,
    #[error("{0}")]
    InvalidCatalogSlug(String),
}

pub(crate) const NO_DAEMON_ENV: &str = "RUNVIL_NO_DAEMON";
pub(crate) const NO_SHEET_REFRESH_ENV: &str = "RUNVIL_NO_SHEET_REFRESH";

/// Returns `true` when `RUNVIL_NO_DAEMON` requests in-process direct execution.
#[must_use]
pub(crate) fn no_daemon_from_env() -> bool {
    parse_bool_env(std::env::var(NO_DAEMON_ENV).ok().as_deref())
}

/// Returns `true` when `RUNVIL_NO_SHEET_REFRESH` disables background model sheet updates.
#[must_use]
pub(crate) fn no_sheet_refresh_from_env() -> bool {
    parse_bool_env(std::env::var(NO_SHEET_REFRESH_ENV).ok().as_deref())
}

fn parse_bool_env(raw: Option<&str>) -> bool {
    let Some(val) = raw else {
        return false;
    };
    let trimmed = val.trim();
    trimmed == "1" || trimmed.eq_ignore_ascii_case("true") || trimmed.eq_ignore_ascii_case("yes")
}

#[must_use]
pub(crate) fn usage() -> String {
    command().render_help().to_string()
}

fn command() -> Command {
    RawCli::command().subcommand(daemon::command())
}

pub(crate) fn parse<I, S>(arguments: I) -> Result<ParseOutcome, CliError>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut raw_os: Vec<OsString> = arguments.into_iter().map(Into::into).collect();
    if raw_os.is_empty() {
        return Ok(ParseOutcome::Onboarding);
    }
    if raw_os[0] == "exec" {
        return Ok(ParseOutcome::Exec(raw_os.split_off(1)));
    }
    let raw_args: Vec<String> = raw_os
        .into_iter()
        .map(|arg| {
            arg.into_string().map_err(|bad| CliError {
                message: format!("argument is not valid UTF-8: {}", bad.display()),
                fix: String::from("Pass valid UTF-8 arguments to `runvil`."),
                error_format: ErrorFormat::Text,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if raw_args.len() == 1 && raw_args[0] == "--help-model" {
        return Ok(ParseOutcome::HelpModel);
    }
    let mut cmd = command();
    // The format hint also applies when parsing fails. Build first so nested
    // commands expose inherited options to the argument scanner.
    cmd.build();
    let (argv, hint_format) = prepare_argv(&cmd, raw_args);
    let mut matches = match cmd.try_get_matches_from(argv) {
        Ok(matches) => matches,
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) =>
        {
            return Ok(ParseOutcome::Help(error.render().to_string()));
        }
        Err(error) => return Err(map_clap_error(&error, hint_format)),
    };

    if let Some(daemon) = matches.subcommand_matches("daemon") {
        return daemon::parse(daemon).map(|args| ParseOutcome::Daemon(Box::new(args)));
    }
    let parsed = RawCli::from_arg_matches_mut(&mut matches)
        .map_err(|error| map_clap_error(&error, hint_format))?;
    finish_parse(parsed.command)
}

fn prepare_argv(cmd: &Command, raw_args: Vec<String>) -> (Vec<String>, ErrorFormat) {
    let mut argv = Vec::with_capacity(raw_args.len() + 2);
    argv.push(String::from("runvil"));
    let first = raw_args.first().map(String::as_str);
    // Retain Clap's help for real command paths, including nested commands.
    // A reader who guessed a workflow instead gets the shared topic lookup.
    if let [help, topic, ..] = raw_args.as_slice()
        && help == "help"
        && !topic.starts_with('-')
        && cmd.find_subcommand(topic).is_none()
    {
        argv.extend(["doc".into(), "--".into(), raw_args[1..].join(" ")]);
        return (argv, ErrorFormat::Text);
    }
    if matches!(first, Some("-h" | "--help" | "help" | "-V" | "--version")) {
        argv.extend(raw_args);
        return (argv, ErrorFormat::Text);
    }
    let explicit = first.and_then(|name| cmd.find_subcommand(name));
    let offset = usize::from(explicit.is_some());
    let Some(sub_cmd) = explicit.or_else(|| cmd.find_subcommand("run")) else {
        unreachable!("the default run command is always registered");
    };
    let sub_slice = &raw_args[offset..];
    let hint_format = if let Some((verb, args)) = sub_slice.split_first()
        && let Some(leaf) = sub_cmd.find_subcommand(verb)
    {
        detect_error_format(leaf, args)
    } else {
        detect_error_format(sub_cmd, sub_slice)
    };
    argv.push(sub_cmd.get_name().to_owned());
    if sub_cmd
        .get_arguments()
        .any(|arg| arg.get_long() == Some("trace"))
    {
        argv.extend(normalize_trace_args(sub_cmd, sub_slice));
    } else {
        argv.extend(raw_args.into_iter().skip(offset));
    }
    (argv, hint_format)
}

fn finish_parse(command: RawCommand) -> Result<ParseOutcome, CliError> {
    match command {
        RawCommand::Run(raw) => finish_run(*raw),
        RawCommand::Replay(raw) | RawCommand::Continue(raw) => finish_replay(raw.replay, raw.stop),
        RawCommand::Step(raw) => finish_replay(
            raw.replay,
            RawStopArgs {
                step_effect: raw.effect,
                step_section: !raw.effect,
                ..RawStopArgs::default()
            },
        ),
        RawCommand::Runs(runs) => Ok(ParseOutcome::Runs(runs)),
        RawCommand::Inspect(inspect) => Ok(ParseOutcome::Inspect(inspect)),
        RawCommand::Doc(doc) => Ok(ParseOutcome::Doc(doc)),
        RawCommand::Auth(auth)
            if auth.action.is_some() && (auth.focus.is_some() || auth.no_open) =>
        {
            Err(CliError {
                message: "cannot use --focus or --no-open before an auth subcommand".into(),
                fix:
                    "Put console options after `auth ui`, or use `auth login --no-open` for OAuth."
                        .into(),
                error_format: auth.error_format,
            })
        }
        RawCommand::Auth(auth) => Ok(ParseOutcome::Auth(auth)),
        RawCommand::Models(models) if models.action.is_some() && models.provider.is_some() => {
            Err(CliError {
                message: "--provider applies only to model discovery".into(),
                fix: "Use `runvil models --provider ID` or omit --provider for a subcommand."
                    .into(),
                error_format: models.error_format,
            })
        }
        RawCommand::Models(models)
            if matches!(models.action, Some(ModelsSubcommand::Default(_))) && models.no_daemon =>
        {
            Err(CliError {
                message: "--no-daemon applies only to model discovery or tool checks".into(),
                fix: "Use `runvil models --no-daemon` or omit --no-daemon for `models default`."
                    .into(),
                error_format: models.error_format,
            })
        }
        RawCommand::Models(models) => Ok(ParseOutcome::Models(models)),
        RawCommand::Serve(serve) => finish_serve(*serve),
        RawCommand::Mcp(mcp) => Ok(ParseOutcome::Mcp(mcp)),
        RawCommand::Service(service) => Ok(ParseOutcome::Service(service)),
        RawCommand::Schema(schema) => finish_schema(schema),
        RawCommand::Describe(raw) => finish_describe(*raw),
        RawCommand::Exec(raw) => Ok(ParseOutcome::Exec(raw.args)),
        RawCommand::Login(login) => {
            let action = match login.provider.as_deref() {
                Some(p) if p.eq_ignore_ascii_case("openrouter") => {
                    Some(AuthSubcommand::Login(AuthLoginArgs {
                        provider: String::from("openrouter"),
                        no_open: login.no_open,
                    }))
                }
                _ => Some(AuthSubcommand::Ui(AuthUiArgs {
                    focus: login.provider,
                    no_open: login.no_open,
                })),
            };
            Ok(ParseOutcome::Auth(Box::new(AuthArgs {
                action,
                focus: None,
                no_open: login.no_open,
                error_format: login.error_format,
            })))
        }
    }
}

fn finish_serve(serve: ServeArgs) -> Result<ParseOutcome, CliError> {
    let mut slugs = std::collections::BTreeSet::new();
    for (slug, _) in &serve.catalogs {
        if !slugs.insert(slug.as_str()) {
            return Err(CliError {
                message: format!("duplicate `--catalog` slug `{slug}`"),
                fix: String::from("Specify each catalog slug at most once."),
                error_format: serve.error_format,
            });
        }
    }
    let mut token_slugs = std::collections::BTreeSet::new();
    for (slug, _) in &serve.catalog_tokens {
        if !token_slugs.insert(slug.as_str()) {
            return Err(CliError {
                message: format!("duplicate `--catalog-token` slug `{slug}`"),
                fix: String::from("Specify at most one `--catalog-token` per catalog slug."),
                error_format: serve.error_format,
            });
        }
        if !slugs.contains(slug.as_str()) {
            return Err(CliError {
                message: format!("`--catalog-token` slug `{slug}` has no matching `--catalog`"),
                fix: format!("Pass `--catalog {slug}=<DIR>` alongside `--catalog-token`."),
                error_format: serve.error_format,
            });
        }
    }
    Ok(ParseOutcome::Serve(Box::new(serve)))
}

fn finish_schema(schema: SchemaArgs) -> Result<ParseOutcome, CliError> {
    let mut slugs = std::collections::BTreeSet::new();
    for (slug, _) in &schema.catalogs {
        if !slugs.insert(slug.as_str()) {
            return Err(CliError {
                message: format!("duplicate `--catalog` slug `{slug}`"),
                fix: String::from("Specify each catalog slug at most once."),
                error_format: schema.error_format,
            });
        }
    }
    Ok(ParseOutcome::Schema(schema))
}

fn finish_describe(raw: RawDescribeArgs) -> Result<ParseOutcome, CliError> {
    let error_format = raw.error_format;
    let _ = raw.json;
    let Some(prompt_input) = raw.prompt.into_input() else {
        return Err(CliError {
            message: String::from("missing required prompt file"),
            fix: String::from(
                "Pass a Runvil prompt path (`runvil describe <PROMPT_FILE>`), `-` for stdin, or `--source <MARKDOWN>`.",
            ),
            error_format,
        });
    };
    if matches!(
        prompt_input,
        RunPromptInput::Source(_) | RunPromptInput::Stdin
    ) {
        if raw.workspace.is_some() {
            return Err(CliError {
                message: String::from(
                    "--source and stdin `-` prompts cannot be used with --workspace",
                ),
                fix: String::from(
                    "Use `--source` or `-` alone, or pass a workspace .md filename with `runvil describe --workspace DIR <FILE.md>`.",
                ),
                error_format,
            });
        }
        if !raw.include_dirs.is_empty() {
            return Err(CliError {
                message: String::from(
                    "--source and stdin `-` prompts cannot be used with --include-dir",
                ),
                fix: String::from(
                    "Use `--source` or `-` for standalone prompts, or pass a prompt file path to use `--include-dir`.",
                ),
                error_format,
            });
        }
    }
    if raw.workspace.is_some() && !raw.include_dirs.is_empty() {
        return Err(CliError {
            message: String::from("--include-dir requires a standalone prompt file"),
            fix: String::from(
                "Omit `--include-dir` when using `--workspace`, or inspect a standalone prompt file.",
            ),
            error_format,
        });
    }
    let resolve_rel = |path: PathBuf| match &raw.workdir {
        Some(base) if path.is_relative() => base.join(path),
        _ => path,
    };
    let (request, stdin_prompt) = match prompt_input {
        RunPromptInput::File(path) => {
            if let Some(ws_dir) = raw.workspace {
                (
                    agent_host::DescribeRequest::workspace_dir(ws_dir, path),
                    false,
                )
            } else {
                let resolved_includes = raw.include_dirs.into_iter().map(&resolve_rel).collect();
                (
                    agent_host::DescribeRequest::file(resolve_rel(path))
                        .with_include_dirs(resolved_includes),
                    false,
                )
            }
        }
        RunPromptInput::Source(markdown) => (agent_host::DescribeRequest::source(markdown), false),
        RunPromptInput::Stdin => (agent_host::DescribeRequest::source(String::new()), true),
    };
    Ok(ParseOutcome::Describe(Box::new(DescribeArgs {
        request,
        stdin_prompt,
        error_format,
    })))
}

fn finish_run(raw: RawRunArgs) -> Result<ParseOutcome, CliError> {
    let mut common = raw.common.into_common(raw.stop)?;
    let Some(prompt_input) = raw.prompt.into_input() else {
        return Err(CliError {
            message: String::from("missing required prompt file"),
            fix: String::from(
                "Pass a Runvil prompt path (`runvil <PROMPT_FILE>`), `-` for stdin, or `--source <MARKDOWN>`.",
            ),
            error_format: common.error_format,
        });
    };
    if matches!(
        prompt_input,
        RunPromptInput::Source(_) | RunPromptInput::Stdin
    ) {
        if common.workspace.is_some() {
            return Err(CliError {
                message: String::from(
                    "--source and stdin `-` prompts cannot be used with --workspace",
                ),
                fix: String::from(
                    "Use `--source` or `-` alone, or pass a workspace prompt name with `--workspace DIR <NAME>`.",
                ),
                error_format: common.error_format,
            });
        }
        if !common.include_dirs.is_empty() {
            return Err(CliError {
                message: String::from(
                    "--source and stdin `-` prompts cannot be used with --include-dir",
                ),
                fix: String::from(
                    "Use `--source` or `-` for standalone prompts, or pass a prompt file path to use `--include-dir`.",
                ),
                error_format: common.error_format,
            });
        }
    }
    if matches!(prompt_input, RunPromptInput::Stdin) && common.input == Some(InputSource::Stdin) {
        return Err(CliError {
            message: String::from(
                "stdin prompt (`-` or `--source -`) cannot be used with `--input-file -`",
            ),
            fix: String::from(
                "Pass input with `--input` or `--input-file <PATH>`, or pass the prompt as a file or inline `--source`.",
            ),
            error_format: common.error_format,
        });
    }
    let (origin, prompt, stdin_prompt) = match prompt_input {
        RunPromptInput::File(path) => (
            common
                .workspace
                .take()
                .map_or(agent_host::Origin::File, agent_host::Origin::Directory),
            Some(path),
            false,
        ),
        RunPromptInput::Source(markdown) => (
            agent_host::Origin::Source(markdown),
            Some(PathBuf::from("inline.md")),
            false,
        ),
        RunPromptInput::Stdin => (
            agent_host::Origin::File,
            Some(PathBuf::from("inline.md")),
            true,
        ),
    };
    let (req, no_keyring, no_daemon, error_format) =
        common.into_request(origin, prompt, raw.check, None);
    Ok(ParseOutcome::Run {
        request: Box::new(req),
        stdin_prompt,
        no_keyring,
        no_daemon,
        error_format,
    })
}

fn finish_replay(raw: RawReplayBaseArgs, stop: RawStopArgs) -> Result<ParseOutcome, CliError> {
    let mut common = raw.common.into_common(stop)?;
    let prompt = raw.prompt.into_path();
    if prompt.as_deref() == Some(std::path::Path::new("-")) {
        return Err(CliError {
            message: String::from(
                "stdin prompt `-` is not supported for replay, continue, or step",
            ),
            fix: String::from(
                "Pass a prompt file path with `--prompt <PATH>`, or omit it to replay archived sources.",
            ),
            error_format: common.error_format,
        });
    }
    let spec = ReplaySpec {
        parent_run_id: raw.run_id,
        fork_point: raw.cutoff.into_fork_point(),
    };
    let origin = common
        .workspace
        .take()
        .map_or(agent_host::Origin::File, agent_host::Origin::Directory);
    let (request, no_keyring, no_daemon, error_format) =
        common.into_request(origin, prompt, false, Some(spec));
    Ok(ParseOutcome::Run {
        request: Box::new(request),
        stdin_prompt: false,
        no_keyring,
        no_daemon,
        error_format,
    })
}

#[derive(Parser)]
#[command(
    name = "runvil",
    about = "Run and debug Runvil .md prompts from the CLI or MCP. Use `--help-model` for a working example and topic index.",
    override_usage = "runvil <PROMPT_FILE | -> [OPTIONS]\n       runvil --source <MARKDOWN | -> [OPTIONS]\n       runvil <COMMAND>",
    version = agent_host::DISPLAY_VERSION
)]
struct RawCli {
    #[command(subcommand)]
    command: RawCommand,
}

#[derive(Subcommand)]
enum RawCommand {
    #[command(about = "Run or statically check a Runvil prompt (default subcommand)")]
    Run(Box<RawRunArgs>),
    #[command(
        about = "Inspect a prompt graph's static JSON signature without credentials, Plugins, or execution"
    )]
    Describe(Box<RawDescribeArgs>),
    #[command(about = "Replay a recorded run prefix from the journal and continue live")]
    Replay(Box<RawReplayArgs>),
    #[command(about = "Step one live section (or effect with --effect) from a recorded run")]
    Step(Box<RawStepArgs>),
    #[command(about = "Continue a paused run live to completion or the next breakpoint")]
    Continue(Box<RawReplayArgs>),
    #[command(about = "List runs recorded in the SQLite journal")]
    Runs(RunsArgs),
    #[command(
        about = "Inspect a journal read-only: manifest, sources, timeline, usage, rounds, details and outputs"
    )]
    Inspect(Box<InspectArgs>),
    #[command(
        about = "Print the index or a topic such as `agent/cli`, `manual`, `reference/models`, `urls`, or `std/read`"
    )]
    Doc(Box<DocArgs>),
    #[command(
        about = "Manage API keys in the OS keyring / encrypted vault or launch the local browser console"
    )]
    Auth(Box<AuthArgs>),
    #[command(
        about = "Open the Runvil Credentials browser console (or mint an OpenRouter key via PKCE)"
    )]
    Login(Box<TopLoginArgs>),
    #[command(about = "List models, manage the default or authorize a billable tool check")]
    Models(Box<ModelsArgs>),
    #[command(
        about = "Run the localhost Streamable HTTP MCP daemon with shared model and Web Plugin clients"
    )]
    Serve(Box<ServeArgs>),
    #[command(
        about = "Lightweight stdio MCP bridge that auto-starts and multiplexes onto `runvil serve`"
    )]
    Mcp(Box<McpArgs>),
    #[command(
        about = "Install, inspect, start, stop, or remove `runvil serve` as an OS user background service"
    )]
    Service(Box<ServiceArgs>),
    #[command(about = "Export the OpenAPI 3.1 and MCP tool schema document offline as JSON")]
    Schema(SchemaArgs),
    #[command(
        about = "Run a headless coding agent turn via `rv-assistant exec`",
        disable_help_flag = true,
        disable_version_flag = true
    )]
    Exec(RawExecArgs),
}

#[derive(Args)]
struct RawExecArgs {
    #[arg(
        value_name = "ARGS",
        trailing_var_arg = true,
        allow_hyphen_values = true,
        help = "Arguments forwarded verbatim to `rv-assistant exec` (including `-h`, `--help`, `-C`, `-m`, `--json`, `-o`, `-`, and `resume`)"
    )]
    args: Vec<OsString>,
}

enum RunPromptInput {
    File(PathBuf),
    Source(String),
    Stdin,
}

#[derive(Args)]
#[group(id = "prompt_input", multiple = false)]
struct RawRunPromptArg {
    #[arg(
        value_name = "PROMPT_FILE",
        value_parser = parse_non_empty_path,
        help = "Runvil .md prompt file, or - to read Runvil Markdown from stdin"
    )]
    prompt_pos: Option<PathBuf>,
    #[arg(
        long = "prompt",
        value_name = "PATH",
        value_parser = parse_non_empty_path,
        help = "Runvil .md prompt file, or - to read from stdin (alias for <PROMPT_FILE>)"
    )]
    prompt_flag: Option<PathBuf>,
    #[arg(
        long = "source",
        value_name = "MARKDOWN",
        allow_hyphen_values = true,
        value_parser = parse_non_empty_string,
        help = "Standalone Runvil Markdown inline, or - to read from stdin"
    )]
    source: Option<String>,
}

impl RawRunPromptArg {
    fn into_input(self) -> Option<RunPromptInput> {
        if let Some(source) = self.source {
            return if source == "-" {
                Some(RunPromptInput::Stdin)
            } else {
                Some(RunPromptInput::Source(source))
            };
        }
        self.prompt_pos.or(self.prompt_flag).map(|path| {
            if path.as_os_str() == "-" {
                RunPromptInput::Stdin
            } else {
                RunPromptInput::File(path)
            }
        })
    }
}

#[derive(Args)]
struct RawPromptArg {
    #[arg(
        value_name = "PROMPT_FILE",
        conflicts_with = "prompt_flag",
        value_parser = parse_non_empty_path,
        help = "Runvil .md prompt file"
    )]
    prompt_pos: Option<PathBuf>,
    #[arg(
        long = "prompt",
        value_name = "PATH",
        value_parser = parse_non_empty_path,
        help = "Runvil .md prompt file (alias for <PROMPT_FILE>)"
    )]
    prompt_flag: Option<PathBuf>,
}

impl RawPromptArg {
    fn into_path(self) -> Option<PathBuf> {
        self.prompt_pos.or(self.prompt_flag)
    }
}

#[derive(Args)]
struct RawRunArgs {
    #[command(flatten)]
    prompt: RawRunPromptArg,
    #[arg(
        long,
        help = "Validate prompt, includes, plugins, and input offline. Every prompt must declare `runvil: 0`"
    )]
    check: bool,
    #[command(flatten)]
    common: RawCommonRunArgs,
    #[command(flatten)]
    stop: RawStopArgs,
}

#[derive(Args)]
struct RawDescribeArgs {
    #[command(flatten)]
    prompt: RawRunPromptArg,
    #[arg(
        long,
        value_name = "DIR",
        value_parser = parse_non_empty_path,
        help = "Workspace directory to inspect by exact relative .md filename"
    )]
    workspace: Option<PathBuf>,
    #[arg(
        long,
        value_name = "DIR",
        value_parser = parse_non_empty_path,
        help = "Base directory for relative standalone prompt and include paths"
    )]
    workdir: Option<PathBuf>,
    #[arg(
        long = "include-dir",
        visible_aliases = ["include-dirs", "prompts-dir"],
        value_name = "DIR",
        value_parser = parse_non_empty_path,
        help = "Additional standalone .md search directory (repeatable)"
    )]
    include_dirs: Vec<PathBuf>,
    #[arg(
        long,
        help = "Print JSON signature to stdout (default for describe; accepted for CLI parity)"
    )]
    json: bool,
    #[arg(
        long = "error-format",
        value_enum,
        default_value_t = ErrorFormat::Text,
        value_name = "FMT",
        help = "Diagnostic format on stderr: text (default) or json"
    )]
    error_format: ErrorFormat,
}

#[derive(Args)]
struct RawReplayArgs {
    #[command(flatten)]
    replay: RawReplayBaseArgs,
    #[command(flatten)]
    stop: RawStopArgs,
}

#[derive(Args)]
struct RawReplayBaseArgs {
    #[arg(
        value_name = "RUN_ID",
        allow_negative_numbers = true,
        value_parser = parse_run_id,
        help = "Fork the saved prompt graph and input at the parent's pause or end. Pass --prompt to use edited sources"
    )]
    run_id: RunId,
    #[command(flatten)]
    prompt: RawPromptArg,
    #[command(flatten)]
    cutoff: RawReplayCutoffArgs,
    #[command(flatten)]
    common: RawCommonRunArgs,
}

#[derive(Args)]
struct RawStepArgs {
    #[command(flatten)]
    replay: RawReplayBaseArgs,
    #[arg(long, help = "Step one live effect answer instead of one section")]
    effect: bool,
}

#[derive(Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI flag table mirrors documented boolean switches"
)]
struct RawCommonRunArgs {
    #[arg(
        long,
        value_name = "TEXT",
        conflicts_with = "input_file",
        allow_hyphen_values = true,
        help = "Short inline text or JSON object input (conflicts with --input-file)"
    )]
    input: Option<String>,
    #[arg(
        long = "input-file",
        value_name = "PATH",
        allow_hyphen_values = true,
        value_parser = parse_input_file,
        help = "UTF-8 JSON input file, or - to read JSON from stdin"
    )]
    input_file: Option<InputSource>,
    #[arg(
        short = 'o',
        long = "output",
        value_name = "PATH",
        value_parser = parse_non_empty_path,
        help = "Write final markdown output atomically to PATH (default: stdout)"
    )]
    output: Option<PathBuf>,
    #[arg(
        long = "include-dir",
        visible_alias = "prompts-dir",
        value_name = "DIR",
        value_parser = parse_non_empty_path,
        help = "Add prompt search directory for prompts: includes (repeatable)"
    )]
    include_dirs: Vec<PathBuf>,
    #[arg(
        long = "plugins-dir",
        value_name = "DIR",
        value_parser = parse_non_empty_path,
        help = "Trust DIR for native Plugins at startup (repeatable)"
    )]
    plugin_dirs: Vec<PathBuf>,
    #[arg(
        long = "plugin",
        value_name = "PATH",
        value_parser = parse_non_empty_path,
        help = "Explicit C-ABI library plugin allowlist file (repeatable)"
    )]
    plugin_files: Vec<PathBuf>,
    #[arg(
        long = "no-user-plugins",
        help = "Disable plugin discovery in ~/.runvil/plugins"
    )]
    no_user_plugins: bool,
    #[arg(
        long = "no-system-plugins",
        help = "Disable plugin discovery in the system Runvil plugins directory"
    )]
    no_system_plugins: bool,
    #[arg(
        long = "no-default-plugins",
        help = "Disable ~/.runvil/plugins, system plugins dir, and built-in plugins"
    )]
    no_default_plugins: bool,
    #[arg(
        long,
        help = "Block live inference, Brave search and outbound MCP calls. File writes can still occur."
    )]
    offline: bool,
    #[arg(
        long = "no-keyring",
        help = "Skip OS keyring and encrypted vault credential lookups for this run (runs in-process without contacting `runvil serve`)"
    )]
    no_keyring: bool,
    #[arg(
        long = "no-daemon",
        help = "Run live inference in-process without starting or contacting `runvil serve` (also RUNVIL_NO_DAEMON=1)"
    )]
    no_daemon: bool,
    #[arg(
        long,
        value_name = "PATH",
        num_args = 0..=1,
        default_missing_value = "-",
        allow_hyphen_values = true,
        value_parser = parse_trace_value,
        help = "Stream redacted JSONL trace to PATH, or stderr if omitted or -"
    )]
    trace: Option<TraceTarget>,
    #[arg(
        long,
        value_name = "DIR",
        value_parser = parse_non_empty_path,
        help = "Mount DIR at / for tool calls. Repeat on each run, including replay, step and continue (default: memory VFS)"
    )]
    workdir: Option<PathBuf>,
    #[arg(long, value_name="DIR", value_parser=parse_non_empty_path, help="Run an indexed prompt by filename in DIR (optional runvil.toml)")]
    workspace: Option<PathBuf>,
    #[arg(
        long = "max-concurrency",
        value_name = "N",
        value_parser = parse_positive_usize,
        help = "Limit concurrent tasks per run (the lower of this and the workspace limit wins)"
    )]
    max_concurrency: Option<NonZeroUsize>,
    #[arg(
        long = "brave-key",
        value_name = "KEY",
        value_parser = parse_non_empty_string,
        help = "Brave key for direct web/search (overrides BRAVE_API_KEY). Trusted Plugins receiving the run's resources can read it"
    )]
    brave_key: Option<String>,
    #[arg(
        long = "search-rps",
        value_name = "RPS",
        allow_hyphen_values = true,
        value_parser = parse_search_rps,
        help = "Positive web/search requests per second (per Brave key, overrides RUNVIL_SEARCH_RPS)"
    )]
    search_rps: Option<f64>,
    #[arg(
        long,
        value_name = "NAME",
        value_parser = parse_non_empty_string,
        help = "Select <endpoint>/<model> for live inference (overrides RUNVIL_MODEL and the saved default)"
    )]
    model: Option<String>,
    #[arg(
        long = "role",
        value_name = "ROLE=SPEC",
        value_parser = parse_role_spec,
        help = "Bind a role to endpoint/model or a JSON settings object. For lists repeat the role in order or pass a JSON array (including [] or a singleton). default takes one binding."
    )]
    roles: Vec<(String, Value)>,
    #[arg(
        long = "timeout",
        visible_alias = "timeout-seconds",
        value_name = "SECONDS",
        value_parser = parse_positive_u64,
        help = "Request cancellation after this many execution seconds. Cleanup can take longer."
    )]
    timeout: Option<NonZeroU64>,
    #[arg(
        long,
        value_name = "PATH",
        value_parser = parse_non_empty_path,
        help = "Record or read the SQLite journal at PATH. Ordinary runs need this flag or RUNVIL_JOURNAL to record. Breakpoints and store dumps enable recording automatically"
    )]
    journal: Option<PathBuf>,
    #[arg(
        long = "task",
        value_name = "TASK_ID",
        value_parser = parse_non_empty_string,
        help = "Restrict breakpoint or step to one task/fanout arm (for example `0.1`)"
    )]
    task_id: Option<String>,
    #[arg(
        long = "dump-store",
        value_name = "DIR",
        value_parser = parse_non_empty_path,
        help = "Materialize prompt stores and tool VFS files into DIR after the run"
    )]
    dump_store: Option<PathBuf>,
    #[arg(
        long = "error-format",
        value_enum,
        default_value_t = ErrorFormat::Text,
        value_name = "FMT",
        help = "Diagnostic format on stderr: text (default) or json"
    )]
    error_format: ErrorFormat,
}

impl RawCommonRunArgs {
    fn into_common(self, stop: RawStopArgs) -> Result<CommonRunArgs, CliError> {
        let invalid = |message| CliError {
            message,
            fix: String::from("See `runvil doc cli` for run and replay options."),
            error_format: self.error_format,
        };
        let has_task = self.task_id.is_some();
        let breakpoint = stop.into_condition(self.task_id);
        if has_task && breakpoint.is_none() {
            return Err(invalid("--task requires a breakpoint or step".into()));
        }
        Ok(CommonRunArgs {
            input: self.input.map(InputSource::Inline).or(self.input_file),
            output: self.output,
            include_dirs: self.include_dirs,
            plugin_dirs: self.plugin_dirs,
            plugin_files: self.plugin_files,
            no_user_plugins: self.no_user_plugins,
            no_system_plugins: self.no_system_plugins,
            no_default_plugins: self.no_default_plugins,
            offline: self.offline,
            no_keyring: self.no_keyring,
            no_daemon: self.no_daemon,
            trace: self.trace,
            workdir: self.workdir,
            workspace: self.workspace,
            max_concurrency: self.max_concurrency,
            brave_key: self.brave_key,
            search_rps: self.search_rps,
            model: self.model,
            roles: role_bindings(self.roles).map_err(invalid)?,
            timeout: self.timeout,
            journal: self.journal,
            stop: breakpoint,
            dump_store: self.dump_store,
            error_format: self.error_format,
        })
    }
}

#[derive(Args, Default)]
#[group(id = "breakpoint", multiple = false)]
struct RawStopArgs {
    #[arg(
        long = "stop-before",
        value_name = "SECTION",
        value_parser = parse_non_empty_string,
        help = "Pause before entering SECTION (zero effects in SECTION execute)"
    )]
    stop_before: Option<String>,
    #[arg(
        long = "stop-after",
        value_name = "SECTION",
        value_parser = parse_non_empty_string,
        help = "Pause right after SECTION finishes"
    )]
    stop_after: Option<String>,
    #[arg(
        long,
        value_parser = step_choices(),
        help = "Pause after one live section or effect answer"
    )]
    step: Option<String>,
    #[arg(
        long = "step-section",
        help = "Pause after the first live section finishes"
    )]
    step_section: bool,
    #[arg(
        long = "step-effect",
        help = "Pause after the first live effect answer completes"
    )]
    step_effect: bool,
}

impl RawStopArgs {
    fn into_condition(self, task_id: Option<String>) -> Option<StopCondition> {
        if let Some(section) = self.stop_before {
            Some(StopCondition::BeforeSection { section, task_id })
        } else if let Some(section) = self.stop_after {
            Some(StopCondition::AfterSection { section, task_id })
        } else if self.step_effect || self.step.as_deref() == Some("effect") {
            Some(StopCondition::NextEffect { task_id })
        } else if self.step_section || self.step.is_some() {
            Some(StopCondition::NextSection { task_id })
        } else {
            None
        }
    }
}

fn step_choices() -> clap::builder::PossibleValuesParser {
    let Some(agent_host::OptionKind::Choice(choices)) = agent_host::operation("run")
        .and_then(|op| op.option("step"))
        .map(|option| option.kind)
    else {
        unreachable!("run declares the step choices");
    };
    clap::builder::PossibleValuesParser::new(choices.iter().copied())
}

#[derive(Args)]
#[command(group(clap::ArgGroup::new("section_cutoff").args(["before", "after"])))]
struct RawReplayCutoffArgs {
    #[command(flatten)]
    kind: RawCutoffKindArgs,
    #[arg(
        long = "until-task",
        requires = "section_cutoff",
        value_name = "TASK_ID",
        value_parser = parse_non_empty_string,
        help = "Restrict --until-before / --until-after to one task id"
    )]
    until_task: Option<String>,
    #[arg(
        long,
        value_name = "N",
        requires = "section_cutoff",
        default_value_t = NonZeroUsize::MIN,
        value_parser = parse_positive_usize,
        help = "1-based occurrence index for --until-before / --until-after (default: 1)"
    )]
    occurrence: NonZeroUsize,
}

impl RawReplayCutoffArgs {
    fn into_fork_point(self) -> ForkPoint {
        let occurrence = self.occurrence.get();
        if let Some(seq) = self.kind.record {
            ForkPoint::Record(seq)
        } else if let Some(section) = self.kind.before {
            ForkPoint::BeforeSection {
                section,
                task_id: self.until_task,
                occurrence,
            }
        } else if let Some(section) = self.kind.after {
            ForkPoint::AfterSection {
                section,
                task_id: self.until_task,
                occurrence,
            }
        } else {
            ForkPoint::PauseOrEnd
        }
    }
}

#[derive(Args)]
#[group(id = "cutoff", multiple = false)]
struct RawCutoffKindArgs {
    #[arg(
        long = "until-before",
        value_name = "SECTION",
        value_parser = parse_non_empty_string,
        help = "Replay up to right before SECTION starts, then run live"
    )]
    before: Option<String>,
    #[arg(
        long = "until-after",
        value_name = "SECTION",
        value_parser = parse_non_empty_string,
        help = "Replay through SECTION finishing, then run live"
    )]
    after: Option<String>,
    #[arg(
        long = "until-record",
        value_name = "SEQ",
        help = "Replay the first SEQ records (0..SEQ), then run live"
    )]
    record: Option<usize>,
}

fn parse_non_empty_string(raw: &str) -> Result<String, CliValueError> {
    if raw.is_empty() {
        return Err(CliValueError::EmptyValue);
    }
    Ok(raw.to_owned())
}

fn parse_non_empty_path(raw: &str) -> Result<PathBuf, CliValueError> {
    if raw.is_empty() {
        return Err(CliValueError::EmptyPath);
    }
    Ok(PathBuf::from(raw))
}

fn parse_input_file(raw: &str) -> Result<InputSource, CliValueError> {
    if raw.is_empty() {
        return Err(CliValueError::EmptyPath);
    }
    if raw == "-" {
        Ok(InputSource::Stdin)
    } else {
        Ok(InputSource::File(PathBuf::from(raw)))
    }
}

fn parse_trace_value(raw: &str) -> Result<TraceTarget, CliValueError> {
    if raw.is_empty() {
        return Err(CliValueError::EmptyTrace);
    }
    if raw == "-" {
        Ok(TraceTarget::Stderr)
    } else {
        Ok(TraceTarget::File(PathBuf::from(raw)))
    }
}

fn parse_search_rps(raw: &str) -> Result<f64, CliValueError> {
    let Ok(rps) = raw.parse::<f64>() else {
        return Err(CliValueError::InvalidSearchRps(raw.to_owned()));
    };
    if !rps.is_finite() {
        return Err(CliValueError::InvalidSearchRps(raw.to_owned()));
    }
    if rps <= 0.0 {
        return Err(CliValueError::NonPositiveSearchRps(raw.to_owned()));
    }
    RateLimit::per_second(rps).map_err(|_| CliValueError::OutOfRangeSearchRps(raw.to_owned()))?;
    Ok(rps)
}

fn parse_positive_u64(raw: &str) -> Result<NonZeroU64, CliValueError> {
    let parsed = raw
        .parse::<u64>()
        .map_err(|_| CliValueError::InvalidPositiveInt(raw.to_owned()))?;
    NonZeroU64::new(parsed).ok_or(CliValueError::ZeroInt)
}

fn parse_positive_usize(raw: &str) -> Result<NonZeroUsize, CliValueError> {
    let parsed = raw
        .parse::<usize>()
        .map_err(|_| CliValueError::InvalidPositiveInt(raw.to_owned()))?;
    NonZeroUsize::new(parsed).ok_or(CliValueError::ZeroInt)
}

fn parse_run_id(raw: &str) -> Result<RunId, CliValueError> {
    let parsed = raw
        .parse::<i64>()
        .map_err(|_| CliValueError::InvalidRunId(raw.to_owned()))?;
    if parsed <= 0 {
        return Err(CliValueError::NonPositiveRunId(parsed));
    }
    Ok(RunId::from_raw(parsed))
}

fn parse_role_spec(raw: &str) -> Result<(String, Value), CliValueError> {
    let Some((role, spec)) = raw.split_once('=') else {
        return Err(CliValueError::InvalidRoleSpec(raw.to_owned()));
    };
    let role = role.trim().to_ascii_lowercase();
    let spec = spec.trim();
    if role.is_empty() || spec.is_empty() {
        return Err(CliValueError::InvalidRoleSpec(raw.to_owned()));
    }
    if spec.starts_with(['{', '[']) {
        let parsed: Value =
            serde_json::from_str(spec).map_err(|err| CliValueError::InvalidRoleJson {
                role: role.clone(),
                detail: err.to_string(),
            })?;
        return Ok((role, parsed));
    }
    if spec.starts_with('"') {
        return Err(CliValueError::InvalidRoleJson {
            role,
            detail: "expected endpoint/model, a JSON settings object or an array".into(),
        });
    }
    Ok((role, Value::String(spec.to_owned())))
}

fn parse_catalog_slug(raw: &str) -> Result<String, CliValueError> {
    agent_mcp::validate_catalog_slug(raw)
        .map_err(|err| CliValueError::InvalidCatalogSlug(err.to_string()))?;
    Ok(raw.to_owned())
}

fn parse_catalog_mount_spec(raw: &str) -> Result<(String, PathBuf), CliValueError> {
    let Some((slug, dir)) = raw.split_once('=') else {
        return Err(CliValueError::InvalidCatalogSpec(raw.to_owned()));
    };
    if dir.is_empty() {
        return Err(CliValueError::InvalidCatalogSpec(raw.to_owned()));
    }
    let slug = parse_catalog_slug(slug)?;
    Ok((slug, PathBuf::from(dir)))
}

fn parse_catalog_token_spec(raw: &str) -> Result<(String, SecretString), CliValueError> {
    let Some((slug, token)) = raw.split_once('=') else {
        return Err(CliValueError::InvalidCatalogTokenSpec);
    };
    let slug = parse_catalog_slug(slug)?;
    if token.trim().is_empty() || token.chars().any(char::is_control) {
        return Err(CliValueError::InvalidCatalogTokenSpec);
    }
    let secret = SecretString::new(token).map_err(|_| CliValueError::InvalidCatalogTokenSpec)?;
    Ok((slug, secret))
}

fn parse_secret_token(raw: &str) -> Result<SecretString, CliValueError> {
    if raw.trim().is_empty() || raw.chars().any(char::is_control) {
        return Err(CliValueError::EmptyValue);
    }
    SecretString::new(raw).map_err(|_| CliValueError::EmptyValue)
}

fn role_bindings(
    roles: Vec<(String, Value)>,
) -> Result<BTreeMap<String, agent_host::RoleAssignment>, String> {
    let mut grouped = BTreeMap::<String, Vec<Value>>::new();
    for (role, target) in roles {
        grouped.entry(role).or_default().push(target);
    }
    let mut values = Map::new();
    for (role, mut entries) in grouped {
        let value = if entries.len() == 1 {
            entries.remove(0)
        } else if role == "default" {
            return Err("Specify the default role only once.".into());
        } else if entries.iter().any(Value::is_array) {
            return Err(format!(
                "Use one JSON array or repeat --role {role}=..., not both."
            ));
        } else {
            Value::Array(entries)
        };
        values.insert(role, value);
    }
    agent_host::normalize_roles(&values)
}

fn map_clap_error(error: &clap::Error, error_format: ErrorFormat) -> CliError {
    let rendered = error.render().to_string();
    let without_usage = rendered.split("\n\nUsage:").next().unwrap_or(&rendered);
    let trimmed = without_usage
        .split("\n\nFor more information")
        .next()
        .unwrap_or(without_usage)
        .trim();
    let message = trimmed
        .strip_prefix("error: ")
        .unwrap_or(trimmed)
        .to_owned();
    CliError {
        message,
        fix: String::from("Run `runvil --help` to see valid options."),
        error_format,
    }
}

#[derive(Clone, Copy)]
enum ArgStep<'a> {
    DoubleDash,
    Positional(&'a str),
    FlagWithInline(&'a str),
    FlagWithNext(&'a str, &'a str),
    BareFlag(&'a str),
}

struct ArgCursor<'a> {
    cmd: &'a Command,
    args: &'a [String],
    idx: usize,
    positional_only: bool,
}

impl<'a> ArgCursor<'a> {
    fn new(cmd: &'a Command, args: &'a [String]) -> Self {
        Self {
            cmd,
            args,
            idx: 0,
            positional_only: false,
        }
    }

    fn peek_remaining(&self) -> &'a [String] {
        &self.args[self.idx..]
    }

    fn next_step(&mut self) -> Option<ArgStep<'a>> {
        let arg = self.args.get(self.idx)?.as_str();
        self.idx += 1;
        if self.positional_only {
            return Some(ArgStep::Positional(arg));
        }
        if arg == "--" {
            self.positional_only = true;
            return Some(ArgStep::DoubleDash);
        }
        if !arg.starts_with('-') || arg == "-" {
            return Some(ArgStep::Positional(arg));
        }
        if let Some(stripped) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) {
            if stripped.contains('=') {
                return Some(ArgStep::FlagWithInline(arg));
            }
            if flag_takes_required_value(self.cmd, stripped)
                && let Some(val) = self.args.get(self.idx)
            {
                self.idx += 1;
                return Some(ArgStep::FlagWithNext(arg, val.as_str()));
            }
        }
        Some(ArgStep::BareFlag(arg))
    }
}

fn flag_takes_required_value(cmd: &Command, flag_name: &str) -> bool {
    cmd.get_arguments().any(|arg| {
        let matches_name = arg.get_long() == Some(flag_name)
            || arg
                .get_all_aliases()
                .is_some_and(|aliases| aliases.contains(&flag_name))
            || (flag_name.len() == 1 && arg.get_short() == flag_name.chars().next());
        matches_name
            && arg.get_action().takes_values()
            && arg
                .get_num_args()
                .is_none_or(|range| range.min_values() > 0)
    })
}

fn detect_error_format(cmd: &Command, raw_args: &[String]) -> ErrorFormat {
    let mut format = ErrorFormat::Text;
    let mut cursor = ArgCursor::new(cmd, raw_args);
    while let Some(step) = cursor.next_step() {
        match step {
            ArgStep::DoubleDash => break,
            ArgStep::FlagWithInline(arg) => {
                if let Some(val) = arg.strip_prefix("--error-format=") {
                    apply_format_str(val, &mut format);
                }
            }
            ArgStep::FlagWithNext("--error-format", val) => apply_format_str(val, &mut format),
            _ => {}
        }
    }
    format
}

fn apply_format_str(val: &str, format: &mut ErrorFormat) {
    if val == "json" {
        *format = ErrorFormat::Json;
    } else if val == "text" {
        *format = ErrorFormat::Text;
    }
}

fn normalize_trace_args(cmd: &Command, raw_args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(raw_args.len());
    let mut seen_positional = false;
    let mut cursor = ArgCursor::new(cmd, raw_args);

    while let Some(step) = cursor.next_step() {
        match step {
            ArgStep::DoubleDash => out.push(String::from("--")),
            ArgStep::Positional(pos) => {
                seen_positional = true;
                out.push(pos.to_owned());
            }
            ArgStep::FlagWithInline(arg) => {
                if arg.starts_with("--prompt=") || arg.starts_with("--source=") {
                    seen_positional = true;
                }
                out.push(arg.to_owned());
            }
            ArgStep::FlagWithNext(flag, val) => {
                if matches!(flag, "--prompt" | "--source") {
                    seen_positional = true;
                }
                out.push(flag.to_owned());
                out.push(val.to_owned());
            }
            ArgStep::BareFlag("--trace") => {
                let rem = cursor.peek_remaining();
                match rem.first().map(String::as_str) {
                    Some("-") => {
                        let _ = cursor.next_step();
                        out.push(String::from("--trace=-"));
                    }
                    Some(next)
                        if !next.starts_with('-')
                            && (seen_positional || has_positional_after(cmd, &rem[1..])) =>
                    {
                        let _ = cursor.next_step();
                        out.push(String::from("--trace"));
                        out.push(next.to_owned());
                    }
                    _ => out.push(String::from("--trace=-")),
                }
            }
            ArgStep::BareFlag(flag) => out.push(flag.to_owned()),
        }
    }
    out
}

fn has_positional_after(cmd: &Command, remaining: &[String]) -> bool {
    let mut cursor = ArgCursor::new(cmd, remaining);
    while let Some(step) = cursor.next_step() {
        match step {
            ArgStep::Positional(_)
            | ArgStep::FlagWithNext("--prompt" | "--source", _)
            | ArgStep::BareFlag("--prompt" | "--source") => return true,
            ArgStep::FlagWithInline(arg)
                if arg.starts_with("--prompt=") || arg.starts_with("--source=") =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_rejects_breakpoints_available_to_other_commands() {
        for selector in [
            &["--stop-before", "A"][..],
            &["--stop-after", "A"],
            &["--step", "effect"],
            &["--step-section"],
            &["--step-effect"],
        ] {
            assert!(parse(["step", "7"].into_iter().chain(selector.iter().copied())).is_err());
            for prefix in [["run", "p.md"], ["replay", "7"], ["continue", "7"]] {
                assert!(parse(prefix.into_iter().chain(selector.iter().copied())).is_ok());
            }
        }
    }

    #[test]
    fn shared_flags_work_on_either_side_of_subcommands() {
        let before = parse(["auth", "--error-format", "json", "remove", "x"]).unwrap();
        assert_eq!(
            before,
            parse(["auth", "remove", "x", "--error-format", "json"]).unwrap()
        );
        assert!(
            matches!(before, ParseOutcome::Auth(args) if args.error_format == ErrorFormat::Json)
        );
        let default_cmd = parse(["models", "--json", "default"]).unwrap();
        assert_eq!(default_cmd, parse(["models", "default", "--json"]).unwrap());
        assert!(matches!(default_cmd, ParseOutcome::Models(args) if args.json));

        for (parent, action) in [
            ("auth", "status"),
            ("models", "default"),
            ("service", "status"),
        ] {
            for args in [
                [parent, "--error-format", "json", action, "--bad-flag"],
                [parent, action, "--error-format", "json", "--bad-flag"],
            ] {
                assert_eq!(parse(args).unwrap_err().error_format, ErrorFormat::Json);
            }
        }
    }

    #[test]
    fn reject_misplaced_options_and_conflicting_default_clear() {
        assert!(parse(["auth", "--no-open", "ui"]).is_err());
        assert!(parse(["auth", "--focus", "gemini", "status"]).is_err());
        assert!(parse(["models", "--provider", "gemini", "default"]).is_err());
        assert!(parse(["models", "default", "openai/gpt-5", "--clear"]).is_err());
        assert!(parse(["auth", "ui", "--no-open", "--focus", "gemini"]).is_ok());
        assert!(parse(["models", "default", "--clear"]).is_ok());
    }

    #[test]
    fn parses_positional_prompt_and_all_flags() {
        let outcome = parse([
            "prompts/diligence.md",
            "--input",
            "Alphabet Inc.",
            "-o",
            "report.md",
            "--include-dir",
            "./prompts",
            "--prompts-dir=./shared",
            "--plugins-dir",
            "./plugins",
            "--plugin",
            "/srv/plugins/std.so",
            "--no-user-plugins",
            "--no-system-plugins",
            "--no-default-plugins",
            "--check",
            "--offline",
            "--trace",
            "trace.jsonl",
            "--workdir",
            "/tmp/work",
            "--brave-key",
            "brave-secret",
            "--search-rps",
            "2.5",
            "--model",
            "openai/gpt-5",
            "--timeout",
            "180",
            "--error-format",
            "json",
        ])
        .unwrap();

        assert_eq!(
            outcome,
            ParseOutcome::Run {
                request: Box::new(RunRequest {
                    origin: agent_host::Origin::File,
                    prompt: Some(PathBuf::from("prompts/diligence.md")),
                    check: true,
                    input: Some(InputSource::Inline(String::from("Alphabet Inc."))),
                    output: Some(PathBuf::from("report.md")),
                    include_dirs: vec![PathBuf::from("./prompts"), PathBuf::from("./shared")],
                    workdir: Some(PathBuf::from("/tmp/work")),
                    timeout: NonZeroU64::new(180),
                    max_concurrency: None,
                    trace: Some(TraceTarget::File(PathBuf::from("trace.jsonl"))),
                    plugins: PluginOptions {
                        dirs: vec![PathBuf::from("./plugins")],
                        files: vec![PathBuf::from("/srv/plugins/std.so")],
                        no_user: true,
                        no_system: true,
                        no_default: true,
                    },
                    model: ModelOptions {
                        offline: true,
                        model: Some(String::from("openai/gpt-5")),
                        role_models: std::collections::BTreeMap::new(),
                        workspace_roles: std::collections::BTreeMap::new(),
                        stored_default_model: None,
                        catalog_models: Vec::new(),
                        brave_key: Some(String::from("brave-secret")),
                        stored_brave_url: None,
                        search_rps: Some(2.5),
                        endpoints: Vec::new(),
                        invalid_endpoint_urls: Vec::new(),
                        hub: None,
                    },
                    journal: JournalOptions::default(),
                }),
                stdin_prompt: false,
                no_keyring: false,
                no_daemon: false,
                error_format: ErrorFormat::Json,
            }
        );
    }

    #[test]
    fn parses_trace_variants_and_stdin_input_file() {
        let ParseOutcome::Run { request, .. } = parse(["p.md", "--trace"]).unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(request.trace, Some(TraceTarget::Stderr));

        let ParseOutcome::Run { request, .. } =
            parse(["p.md", "--trace", "-", "--input-file", "-"]).unwrap()
        else {
            panic!("expected Run");
        };
        assert_eq!(request.trace, Some(TraceTarget::Stderr));
        assert_eq!(request.input, Some(InputSource::Stdin));

        let ParseOutcome::Run { request, .. } = parse(["--trace", "p.md"]).unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(request.prompt, Some(PathBuf::from("p.md")));
        assert_eq!(request.trace, Some(TraceTarget::Stderr));

        let ParseOutcome::Run { request, .. } = parse(["--trace", "out.jsonl", "p.md"]).unwrap()
        else {
            panic!("expected Run");
        };
        assert_eq!(request.prompt, Some(PathBuf::from("p.md")));
        assert_eq!(
            request.trace,
            Some(TraceTarget::File(PathBuf::from("out.jsonl")))
        );
    }

    #[test]
    fn supports_prompt_alias_and_double_dash_separator() {
        let ParseOutcome::Run { request, .. } =
            parse(["--prompt", "a.md", "--input", "-dash-value"]).unwrap()
        else {
            panic!("expected Run");
        };
        assert_eq!(request.prompt, Some(PathBuf::from("a.md")));
        assert_eq!(
            request.input,
            Some(InputSource::Inline(String::from("-dash-value")))
        );

        let ParseOutcome::Run { request, .. } = parse(["--offline", "--", "-prompt.md"]).unwrap()
        else {
            panic!("expected Run");
        };
        assert_eq!(request.prompt, Some(PathBuf::from("-prompt.md")));
        assert!(request.model.offline);
    }

    #[test]
    fn rejects_invalid_flags_and_preserves_json_error_format() {
        let missing_prompt = parse(["--error-format", "json"]).unwrap_err();
        assert_eq!(missing_prompt.message, "missing required prompt file");
        assert_eq!(missing_prompt.error_format, ErrorFormat::Json);
        let diag = missing_prompt.into_diagnostic();
        assert_eq!(diag.code(), "cli.usage");
        assert_eq!(diag.exit_kind(), ExitKind::UsageOrCheck);
        assert_eq!(diag.message(), "missing required prompt file");

        let conflict = parse(["a.md", "--input", "x", "--input-file", "in.json"]).unwrap_err();
        assert_eq!(
            conflict.message,
            "the argument '--input <TEXT>' cannot be used with '--input-file <PATH>'"
        );

        let zero_timeout = parse(["a.md", "--timeout", "0"]).unwrap_err();
        assert_eq!(
            zero_timeout.message,
            "invalid value '0' for '--timeout <SECONDS>': must be at least 1"
        );

        for zero_or_neg in ["0", "0.0", "-1", "-0.5"] {
            let err = parse(["a.md", "--search-rps", zero_or_neg]).unwrap_err();
            assert_eq!(
                err.message,
                format!(
                    "invalid value '{zero_or_neg}' for '--search-rps <RPS>': --search-rps must be greater than 0, got {zero_or_neg:?}"
                )
            );
        }
        for bad_rps in ["abc", "NaN", "inf", "-inf", ""] {
            let err = parse(["a.md", "--search-rps", bad_rps]).unwrap_err();
            assert_eq!(
                err.message,
                format!(
                    "invalid value '{bad_rps}' for '--search-rps <RPS>': invalid --search-rps value: {bad_rps:?}"
                )
            );
        }
        for out_of_range in ["1e300", "1e-300"] {
            let err = parse(["a.md", "--search-rps", out_of_range]).unwrap_err();
            assert_eq!(
                err.message,
                format!(
                    "invalid value '{out_of_range}' for '--search-rps <RPS>': --search-rps value out of range: {out_of_range:?}"
                )
            );
        }

        let value_not_format = parse(["--input", "--error-format=json"]).unwrap_err();
        assert_eq!(value_not_format.message, "missing required prompt file");
        assert_eq!(value_not_format.error_format, ErrorFormat::Text);
    }

    #[test]
    fn parses_replay_and_step_subcommands() {
        let ParseOutcome::Run { request, .. } = parse([
            "replay",
            "3",
            "pipe.md",
            "--journal",
            "j.db",
            "--until-after",
            "Step2",
            "--until-task",
            "0",
            "--occurrence",
            "2",
            "--stop-before",
            "Step4",
            "--task",
            "0.1",
            "--dump-store",
            "snap",
        ])
        .unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(request.prompt, Some(PathBuf::from("pipe.md")));
        assert_eq!(
            request.journal.replay,
            Some(ReplaySpec {
                parent_run_id: RunId::from_raw(3),
                fork_point: ForkPoint::AfterSection {
                    section: String::from("Step2"),
                    task_id: Some(String::from("0")),
                    occurrence: 2,
                },
            })
        );
        assert_eq!(
            request.journal.stop,
            Some(StopCondition::BeforeSection {
                section: String::from("Step4"),
                task_id: Some(String::from("0.1")),
            })
        );

        let ParseOutcome::Run {
            request: step_req, ..
        } = parse([
            "step",
            "2",
            "--effect",
            "--journal",
            "j.db",
            "--brave-key=BSA-step-key",
            "--search-rps=0.5",
        ])
        .unwrap()
        else {
            panic!("expected Run for step");
        };
        assert_eq!(
            step_req.journal.stop,
            Some(StopCondition::NextEffect { task_id: None })
        );
        assert_eq!(step_req.model.brave_key.as_deref(), Some("BSA-step-key"));
        assert_eq!(step_req.model.search_rps, Some(0.5));
    }

    #[test]
    fn step_and_continue_are_replay_shortcuts() {
        assert_eq!(parse(["continue", "7"]), parse(["replay", "7"]));
        assert_eq!(
            parse(["step", "7", "--task", "0.1"]).unwrap(),
            parse(["replay", "7", "--step", "section", "--task", "0.1"]).unwrap()
        );
        assert_eq!(
            parse(["step", "7", "--effect", "--until-record", "0"]).unwrap(),
            parse(["replay", "7", "--step", "effect", "--until-record", "0"]).unwrap()
        );
        assert_eq!(
            parse(["p.md", "--step-effect", "--timeout", "3"]).unwrap(),
            parse(["run", "p.md", "--step", "effect", "--timeout-seconds", "3"]).unwrap()
        );
        assert!(parse(["p.md", "--step", "unknown"]).is_err());
        assert!(parse(["p.md", "--step", "effect", "--stop-after", "A"]).is_err());
        assert!(parse(["step", "7", "--effect", "--step", "section"]).is_err());
        assert!(parse(["replay", "7", "--task", "0"]).is_err());
        assert!(parse(["replay", "7", "--occurrence", "2"]).is_err());
        assert!(parse(["replay", "7", "--until-task", "0", "--until-record", "0"]).is_err());
    }

    #[test]
    fn inspect_reads_and_windows_compose_with_existing_views() {
        for flag in ["--events", "--effects"] {
            let ParseOutcome::Inspect(args) = parse([
                "inspect",
                "1",
                flag,
                "--tail",
                "3",
                "--read-store",
                "0:note.md",
                "--read-vfs",
                "/raw",
                "--max-bytes",
                "128",
            ])
            .unwrap() else {
                panic!("expected Inspect");
            };
            assert_eq!(args.archive.tail, NonZeroUsize::new(3));
            assert_eq!(args.archive.read_store.as_deref(), Some("0:note.md"));
            assert_eq!(args.archive.read_vfs.as_deref(), Some("/raw"));
            assert!(parse(["inspect", "1", flag, "--from-seq", "0", "--limit", "2"]).is_ok());
        }
        assert!(parse(["inspect", "1", "--read-store", "x", "--max-bytes", "32"]).is_ok());
        assert!(parse(["inspect", "1", "--read-store", "x", "--store"]).is_err());
        assert!(parse(["inspect", "1", "--vfs", "--read-vfs", "x"]).is_err());
        assert!(parse(["inspect", "1", "--manifest", "--tail", "2"]).is_err());
    }

    #[test]
    fn parses_runs_and_inspect_subcommands() {
        let runs = parse(["runs", "--journal", "j.db", "--json"]).unwrap();
        assert_eq!(
            runs,
            ParseOutcome::Runs(RunsArgs {
                journal: Some(PathBuf::from("j.db")),
                json: true,
                error_format: ErrorFormat::Text,
            })
        );

        let inspect = parse([
            "inspect",
            "2",
            "--journal",
            "j.db",
            "--usage",
            "--top",
            "5",
            "--diff=1",
            "--events",
            "--effects",
            "--store",
            "--at",
            "12",
            "--task",
            "0.1",
            "--json",
        ])
        .unwrap();
        assert_eq!(
            inspect,
            ParseOutcome::Inspect(Box::new(InspectArgs {
                run_id: RunId::from_raw(2),
                journal: Some(PathBuf::from("j.db")),
                usage: true,
                top: NonZeroUsize::new(5),
                diff: Some(RunId::from_raw(1)),
                events: true,
                effects: true,
                store: true,
                vfs: false,
                archive: InspectArchiveArgs::default(),
                at: Some(12),
                task_id: Some(String::from("0.1")),
                json: true,
                error_format: ErrorFormat::Text,
            }))
        );
    }

    #[test]
    fn parses_serve_mcp_and_service_subcommands() {
        let serve = parse([
            "serve",
            "--port",
            "8199",
            "--idle-timeout",
            "600",
            "--search-rps",
            "2.5",
            "--max-concurrency",
            "20",
            "--no-keyring",
        ])
        .unwrap();
        assert_eq!(
            serve,
            ParseOutcome::Serve(Box::new(ServeArgs {
                port: Some(8199),
                idle_timeout: NonZeroU64::new(600),
                search_rps: Some(2.5),
                max_concurrency: NonZeroUsize::new(20),
                no_keyring: true,
                no_sheet_refresh: false,
                catalogs: Vec::new(),
                catalog_tokens: Vec::new(),
                error_format: ErrorFormat::Text,
            }))
        );

        let serve_offline = parse(["serve", "--no-sheet-refresh"]).unwrap();
        assert!(matches!(
            serve_offline,
            ParseOutcome::Serve(args) if args.no_sheet_refresh
        ));
        assert!(parse_bool_env(Some("1")));
        assert!(parse_bool_env(Some("true")));
        assert!(parse_bool_env(Some("YES")));
        assert!(!parse_bool_env(Some("0")));
        assert!(!parse_bool_env(None));

        let mcp = parse([
            "mcp",
            "--url",
            "http://127.0.0.1:8190/mcp",
            "--no-autostart",
        ])
        .unwrap();
        assert_eq!(
            mcp,
            ParseOutcome::Mcp(Box::new(McpArgs {
                url: Some(String::from("http://127.0.0.1:8190/mcp")),
                catalog: None,
                workspace: None,
                token: None,
                port: None,
                no_autostart: true,
                no_daemon: false,
                idle_timeout: None,
                search_rps: None,
                max_concurrency: None,
                no_keyring: false,
                error_format: ErrorFormat::Text,
            }))
        );

        let svc = parse(["service", "status", "--port", "8195", "--json"]).unwrap();
        assert_eq!(
            svc,
            ParseOutcome::Service(Box::new(ServiceArgs {
                action: ServiceAction::Status,
                port: Some(8195),
                search_rps: None,
                max_concurrency: None,
                no_keyring: false,
                json: true,
                error_format: ErrorFormat::Text,
            }))
        );

        let mcp_conc = parse(["mcp", "--max-concurrency", "12"]).unwrap();
        assert!(matches!(
            mcp_conc,
            ParseOutcome::Mcp(args) if args.max_concurrency == NonZeroUsize::new(12)
        ));
        let svc_conc = parse(["service", "install", "--max-concurrency", "16"]).unwrap();
        assert!(matches!(
            svc_conc,
            ParseOutcome::Service(args)
                if args.action == ServiceAction::Install
                    && args.max_concurrency == NonZeroUsize::new(16)
        ));
        for prefix in [&["serve"][..], &["mcp"][..], &["service", "install"][..]] {
            for bad in ["0", "abc"] {
                let err =
                    parse(prefix.iter().copied().chain(["--max-concurrency", bad])).unwrap_err();
                assert!(
                    err.message.contains("--max-concurrency"),
                    "unexpected error for {prefix:?} {bad:?}: {}",
                    err.message
                );
            }
        }
    }

    #[test]
    fn parses_service_upgrade_subcommands() {
        let prep = parse([
            "service",
            "prepare-upgrade",
            "--install-dir",
            "/opt/runvil",
            "--state-file",
            "/tmp/state.json",
            "--force",
            "--json",
        ])
        .unwrap();
        assert_eq!(
            prep,
            ParseOutcome::Service(Box::new(ServiceArgs {
                action: ServiceAction::PrepareUpgrade(PrepareUpgradeArgs {
                    install_dir: PathBuf::from("/opt/runvil"),
                    state_file: PathBuf::from("/tmp/state.json"),
                    force: true,
                }),
                port: None,
                search_rps: None,
                max_concurrency: None,
                no_keyring: false,
                json: true,
                error_format: ErrorFormat::Text,
            }))
        );

        let finish = parse([
            "service",
            "finish-upgrade",
            "--state-file",
            "/tmp/state.json",
            "--json",
        ])
        .unwrap();
        assert_eq!(
            finish,
            ParseOutcome::Service(Box::new(ServiceArgs {
                action: ServiceAction::FinishUpgrade(FinishUpgradeArgs {
                    state_file: PathBuf::from("/tmp/state.json"),
                }),
                port: None,
                search_rps: None,
                max_concurrency: None,
                no_keyring: false,
                json: true,
                error_format: ErrorFormat::Text,
            }))
        );

        assert!(parse(["service", "prepare-upgrade"]).is_err());
        assert!(parse(["service", "finish-upgrade"]).is_err());
    }

    #[test]
    fn parses_inline_source_and_stdin_prompts() {
        let markdown = "---\nname: smoke\ndescription: Inline\nrunvil: 0\n---\n\nHello\n";

        let ParseOutcome::Run {
            request,
            stdin_prompt,
            ..
        } = parse(["--source", markdown, "--offline"]).unwrap()
        else {
            panic!("expected Run");
        };
        assert!(!stdin_prompt);
        assert_eq!(request.origin, agent_host::Origin::Source(markdown.into()));
        assert_eq!(request.prompt, Some(PathBuf::from("inline.md")));
        assert!(!request.check);
        assert!(request.model.offline);

        let ParseOutcome::Run {
            request,
            stdin_prompt,
            ..
        } = parse(["--check", "--source", markdown, "--input-file", "-"]).unwrap()
        else {
            panic!("expected Run");
        };
        assert!(!stdin_prompt);
        assert!(request.check);
        assert_eq!(request.origin, agent_host::Origin::Source(markdown.into()));
        assert_eq!(request.input, Some(InputSource::Stdin));

        let inline_eq = format!("--source={markdown}");
        let ParseOutcome::Run {
            request,
            stdin_prompt,
            ..
        } = parse(["run", &inline_eq, "--check"]).unwrap()
        else {
            panic!("expected Run");
        };
        assert!(!stdin_prompt);
        assert!(request.check);
        assert_eq!(request.origin, agent_host::Origin::Source(markdown.into()));

        for args in [
            &["-"][..],
            &["run", "-"],
            &["--source", "-"],
            &["--source=-"],
            &["--prompt", "-"],
        ] {
            let ParseOutcome::Run {
                request,
                stdin_prompt,
                ..
            } = parse(args.iter().copied()).unwrap()
            else {
                panic!("expected Run for {args:?}");
            };
            assert!(stdin_prompt, "expected stdin_prompt for {args:?}");
            assert_eq!(request.prompt, Some(PathBuf::from("inline.md")));
        }
    }

    #[test]
    fn normalizes_trace_args_with_source_and_stdin() {
        let markdown = "---\nname: smoke\nrunvil: 0\n---\n";
        let source_eq = format!("--source={markdown}");

        for (args, expected_trace, expected_stdin) in [
            (
                vec!["--trace", "--source", markdown],
                TraceTarget::Stderr,
                false,
            ),
            (
                vec!["--trace", "out.jsonl", "--source", markdown],
                TraceTarget::File(PathBuf::from("out.jsonl")),
                false,
            ),
            (
                vec!["--trace", "out.jsonl", &source_eq],
                TraceTarget::File(PathBuf::from("out.jsonl")),
                false,
            ),
            (
                vec!["--source", markdown, "--trace"],
                TraceTarget::Stderr,
                false,
            ),
            (
                vec!["--source", markdown, "--trace", "out.jsonl"],
                TraceTarget::File(PathBuf::from("out.jsonl")),
                false,
            ),
            (vec!["--source", "-", "--trace"], TraceTarget::Stderr, true),
            (
                vec!["--source", "-", "--trace", "out.jsonl"],
                TraceTarget::File(PathBuf::from("out.jsonl")),
                true,
            ),
            (vec!["--trace", "--source", "-"], TraceTarget::Stderr, true),
            (
                vec!["--trace", "out.jsonl", "--source", "-"],
                TraceTarget::File(PathBuf::from("out.jsonl")),
                true,
            ),
            (vec!["-", "--trace"], TraceTarget::Stderr, true),
            (
                vec!["--trace", "out.jsonl", "-"],
                TraceTarget::File(PathBuf::from("out.jsonl")),
                true,
            ),
        ] {
            let ParseOutcome::Run {
                request,
                stdin_prompt,
                ..
            } = parse(args.iter().copied()).unwrap()
            else {
                panic!("expected Run for {args:?}");
            };
            assert_eq!(request.trace, Some(expected_trace), "for {args:?}");
            assert_eq!(stdin_prompt, expected_stdin, "for {args:?}");
        }
    }

    #[test]
    fn rejects_source_and_stdin_conflicts_and_preserves_json_format() {
        let markdown = "---\nname: smoke\nrunvil: 0\n---\n";
        let cases: &[&[&str]] = &[
            &["a.md", "--prompt", "b.md"],
            &["a.md", "--source", markdown],
            &["--prompt", "a.md", "--source", markdown],
            &["-", "--source", markdown],
            &["a.md", "--source", "-"],
            &["--source", ""],
            &["--source", markdown, "--workspace", "."],
            &["--source", "-", "--workspace", "."],
            &["-", "--workspace", "."],
            &["--prompt", "-", "--workspace", "."],
            &["--source", markdown, "--include-dir", "./prompts"],
            &["--source", "-", "--include-dir", "./prompts"],
            &["-", "--include-dir", "./prompts"],
            &["-", "--prompts-dir", "./prompts"],
            &["--prompt", "-", "--include-dir", "./prompts"],
            &["-", "--input-file", "-"],
            &["--source", "-", "--input-file", "-"],
            &["--prompt", "-", "--input-file", "-"],
        ];

        for args in cases {
            let text_err = parse(args.iter().copied()).unwrap_err();
            assert_eq!(text_err.error_format, ErrorFormat::Text, "for {args:?}");
            let diag = text_err.into_diagnostic();
            assert_eq!(diag.code(), "cli.usage", "for {args:?}");
            assert_eq!(diag.exit_kind(), ExitKind::UsageOrCheck, "for {args:?}");

            let json_err =
                parse(args.iter().copied().chain(["--error-format", "json"])).unwrap_err();
            assert_eq!(json_err.error_format, ErrorFormat::Json, "for {args:?}");
        }
    }

    #[test]
    fn replay_continue_and_step_reject_source_and_stdin_prompt() {
        let markdown = "---\nname: smoke\nrunvil: 0\n---\n";
        for verb in ["replay", "continue", "step"] {
            for extra in [
                &["--source", markdown][..],
                &["--source", "-"],
                &["-"],
                &["--prompt", "-"],
            ] {
                let err = parse(
                    [verb, "1"]
                        .into_iter()
                        .chain(extra.iter().copied())
                        .chain(["--error-format", "json"]),
                )
                .unwrap_err();
                assert_eq!(err.error_format, ErrorFormat::Json, "{verb} {extra:?}");
                assert_eq!(
                    err.into_diagnostic().exit_kind(),
                    ExitKind::UsageOrCheck,
                    "{verb} {extra:?}"
                );
            }
        }
    }

    #[test]
    fn parses_schema_subcommand_and_rejects_empty_output_path() {
        assert_eq!(
            parse(["schema"]).unwrap(),
            ParseOutcome::Schema(SchemaArgs {
                output: None,
                catalogs: Vec::new(),
                error_format: ErrorFormat::Text,
            })
        );

        for args in [
            &["schema", "--out", "path.json"][..],
            &["schema", "-o", "path.json"],
            &["schema", "--output", "path.json"],
            &["schema", "--out=path.json"],
            &["schema", "--output=path.json"],
        ] {
            assert_eq!(
                parse(args.iter().copied()).unwrap(),
                ParseOutcome::Schema(SchemaArgs {
                    output: Some(PathBuf::from("path.json")),
                    catalogs: Vec::new(),
                    error_format: ErrorFormat::Text,
                }),
                "{args:?}"
            );
        }

        assert_eq!(
            parse(["schema", "--out", "api.json", "--error-format", "json"]).unwrap(),
            ParseOutcome::Schema(SchemaArgs {
                output: Some(PathBuf::from("api.json")),
                catalogs: Vec::new(),
                error_format: ErrorFormat::Json,
            })
        );

        for bad in [
            &["schema", "--out", ""][..],
            &["schema", "--output", ""],
            &["schema", "-o", ""],
        ] {
            let err = parse(bad.iter().copied().chain(["--error-format", "json"])).unwrap_err();
            assert_eq!(err.error_format, ErrorFormat::Json, "{bad:?}");
            assert_eq!(
                err.into_diagnostic().exit_kind(),
                ExitKind::UsageOrCheck,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn probe_tools_requires_explicit_charge_flag_for_one_model() {
        for args in [
            &["models", "probe-tools", "local/reviewer"][..],
            &["models", "probe-tools", "--allow-charge"],
            &[
                "models",
                "probe-tools",
                "local/reviewer",
                "--allow-charge=false",
            ],
            &[
                "models",
                "probe-tools",
                "local/reviewer",
                "--allow-charge",
                "--allow-charge",
            ],
            &["models", "probe-tools", "a/b", "a/c", "--allow-charge"],
            &[
                "models",
                "probe-tools",
                "a/b",
                "--offline",
                "--allow-charge",
            ],
            &[
                "models",
                "--provider",
                "a",
                "probe-tools",
                "a/b",
                "--allow-charge",
            ],
        ] {
            assert!(parse(args.iter().copied()).is_err(), "{args:?}");
        }
        let ParseOutcome::Models(args) = parse([
            "models",
            "--no-daemon",
            "probe-tools",
            "runpod/deploy/team/model",
            "--allow-charge",
            "--json",
        ])
        .unwrap() else {
            panic!("expected a models command");
        };
        assert!(args.json && args.no_daemon);
        assert!(
            matches!(args.action, Some(ModelsSubcommand::ProbeTools { allow_charge: true, model }) if model == "runpod/deploy/team/model")
        );
    }

    #[test]
    fn parses_no_daemon_flag_across_run_replay_and_models_and_env_values() {
        for args in [
            &["p.md", "--no-daemon"][..],
            &["run", "p.md", "--no-daemon"],
            &["replay", "1", "--no-daemon"],
            &["continue", "1", "--no-daemon"],
            &["step", "1", "--no-daemon"],
        ] {
            let ParseOutcome::Run { no_daemon, .. } = parse(args.iter().copied()).unwrap() else {
                panic!("expected Run for {args:?}");
            };
            assert!(no_daemon, "expected no_daemon=true for {args:?}");
        }

        let ParseOutcome::Run { no_daemon, .. } = parse(["p.md"]).unwrap() else {
            panic!("expected Run");
        };
        assert!(!no_daemon);

        let ParseOutcome::Models(models) =
            parse(["models", "--provider", "openai", "--no-daemon", "--json"]).unwrap()
        else {
            panic!("expected Models");
        };
        assert!(models.no_daemon);
        assert_eq!(models.provider.as_deref(), Some("openai"));
        assert!(models.json);

        let err = parse(["models", "--no-daemon", "default"]).unwrap_err();
        assert!(err.message.contains("--no-daemon"), "{}", err.message);

        for enabled in ["1", " 1 ", "true", "TRUE", "True", "yes", "YES", "Yes"] {
            assert!(
                parse_bool_env(Some(enabled)),
                "expected enabled for {enabled:?}"
            );
        }
        for disabled in [
            None,
            Some(""),
            Some("   "),
            Some("0"),
            Some("false"),
            Some("no"),
        ] {
            assert!(
                !parse_bool_env(disabled),
                "expected disabled for {disabled:?}"
            );
        }
    }

    #[test]
    fn parses_and_validates_serve_and_schema_catalog_flags() {
        let ParseOutcome::Serve(serve) = parse([
            "serve",
            "--catalog",
            "wg21=./wg21-prompts",
            "--catalog",
            "mrdocs=./mrdocs-checks",
            "--catalog-token",
            "wg21=secret-tok",
        ])
        .unwrap() else {
            panic!("expected Serve");
        };
        assert_eq!(
            serve.catalogs,
            vec![
                (String::from("wg21"), PathBuf::from("./wg21-prompts")),
                (String::from("mrdocs"), PathBuf::from("./mrdocs-checks")),
            ]
        );
        assert_eq!(serve.catalog_tokens.len(), 1);
        assert_eq!(serve.catalog_tokens[0].0, "wg21");
        assert_eq!(serve.catalog_tokens[0].1.expose_secret(), "secret-tok");

        for bad in [
            &["serve", "--catalog", "missing_equals"][..],
            &["serve", "--catalog", "wg21="],
            &["serve", "--catalog", "BadSlug=./dir"],
            &["serve", "--catalog", "mcp=./dir"],
            &["serve", "--catalog", "wg21=./a", "--catalog", "wg21=./b"],
            &["serve", "--catalog-token", "wg21=orphan-secret"],
            &["serve", "--catalog", "wg21=./a", "--catalog-token", "wg21="],
            &[
                "serve",
                "--catalog",
                "wg21=./a",
                "--catalog-token",
                "wg21=t1",
                "--catalog-token",
                "wg21=t2",
            ],
        ] {
            let err = parse(bad.iter().copied()).unwrap_err();
            assert!(!err.message.contains("orphan-secret"), "{}", err.message);
            assert_eq!(err.into_diagnostic().exit_kind(), ExitKind::UsageOrCheck);
        }

        let ParseOutcome::Schema(schema) = parse([
            "schema",
            "--catalog",
            "wg21=./wg21-prompts",
            "--catalog",
            "mrdocs=./mrdocs",
            "--out",
            "api.json",
        ])
        .unwrap() else {
            panic!("expected Schema");
        };
        assert_eq!(schema.output, Some(PathBuf::from("api.json")));
        assert_eq!(
            schema.catalogs,
            vec![
                (String::from("wg21"), PathBuf::from("./wg21-prompts")),
                (String::from("mrdocs"), PathBuf::from("./mrdocs")),
            ]
        );
        for bad_schema in [
            &["schema", "--catalog", "wg21=./a", "--catalog", "wg21=./b"][..],
            &["schema", "--catalog", "BadSlug=./a"],
            &["schema", "--catalog", "wg21="],
        ] {
            assert!(parse(bad_schema.iter().copied()).is_err(), "{bad_schema:?}");
        }
    }

    #[test]
    fn parses_and_validates_mcp_catalog_and_workspace_flags() {
        let ParseOutcome::Mcp(mcp_cat) =
            parse(["mcp", "--catalog", "wg21", "--token", "cat-secret"]).unwrap()
        else {
            panic!("expected Mcp");
        };
        assert_eq!(mcp_cat.catalog.as_deref(), Some("wg21"));
        assert_eq!(
            mcp_cat.token.as_ref().map(SecretString::expose_secret),
            Some("cat-secret")
        );

        let ParseOutcome::Mcp(mcp_ws) =
            parse(["mcp", "--workspace", "./prompts", "--no-daemon"]).unwrap()
        else {
            panic!("expected Mcp");
        };
        assert_eq!(mcp_ws.workspace, Some(PathBuf::from("./prompts")));
        assert!(mcp_ws.no_daemon);

        for bad_mcp in [
            &[
                "mcp",
                "--catalog",
                "wg21",
                "--url",
                "http://127.0.0.1:8190/mcp",
            ][..],
            &["mcp", "--catalog", "wg21", "--workspace", "./prompts"],
            &[
                "mcp",
                "--url",
                "http://127.0.0.1:8190/mcp",
                "--workspace",
                "./prompts",
            ],
            &["mcp", "--workspace", "./prompts", "--token", "abc"],
            &["mcp", "--workspace", "./prompts", "--no-autostart"],
            &["mcp", "--catalog", "wg21", "--no-daemon"],
            &["mcp", "--catalog", "BadSlug"],
            &["mcp", "--token", ""],
            &["mcp", "--workspace", ""],
        ] {
            let err = parse(bad_mcp.iter().copied()).unwrap_err();
            assert_eq!(
                err.into_diagnostic().exit_kind(),
                ExitKind::UsageOrCheck,
                "{bad_mcp:?}"
            );
        }
    }

    #[test]
    fn parses_zero_arguments_as_onboarding_and_preserves_missing_prompt_errors() {
        assert_eq!(parse([] as [&str; 0]).unwrap(), ParseOutcome::Onboarding);

        for args in [
            &["run"][..],
            &["--offline"][..],
            &["--error-format", "json"][..],
        ] {
            let err = parse(args.iter().copied()).unwrap_err();
            assert_eq!(err.message, "missing required prompt file", "{args:?}");
            let diag = err.into_diagnostic();
            assert_eq!(diag.exit_kind(), ExitKind::UsageOrCheck, "{args:?}");
            assert_eq!(diag.message(), "missing required prompt file", "{args:?}");
        }
    }

    #[test]
    fn parses_exec_subcommand_and_forwards_all_trailing_arguments_verbatim() {
        let cases: &[(&[&str], &[&str])] = &[
            (&["exec"], &[]),
            (&["exec", "Fix clippy"], &["Fix clippy"]),
            (&["exec", "-h"], &["-h"]),
            (&["exec", "--help"], &["--help"]),
            (&["exec", "-V"], &["-V"]),
            (&["exec", "--version"], &["--version"]),
            (
                &["exec", "-C", "repo", "--json", "-"],
                &["-C", "repo", "--json", "-"],
            ),
            (
                &["exec", "resume", "--last", "Follow up"],
                &["resume", "--last", "Follow up"],
            ),
            (&["exec", "--trace", "x"], &["--trace", "x"]),
            (
                &["exec", "--error-format", "json"],
                &["--error-format", "json"],
            ),
        ];

        for (input, expected) in cases {
            let expected_os: Vec<OsString> = expected.iter().map(OsString::from).collect();
            assert_eq!(
                parse(input.iter().copied()).unwrap(),
                ParseOutcome::Exec(expected_os),
                "for {input:?}"
            );
        }

        let ParseOutcome::Help(top_help) = parse(["--help"]).unwrap() else {
            panic!("expected top-level help");
        };
        assert!(top_help.contains("exec"), "{top_help}");
        assert!(top_help.contains("rv-assistant exec"), "{top_help}");

        let ParseOutcome::Help(exec_help) = parse(["help", "exec"]).unwrap() else {
            panic!("expected `runvil help exec` subcommand help");
        };
        assert!(exec_help.contains("rv-assistant exec"), "{exec_help}");
    }
}
