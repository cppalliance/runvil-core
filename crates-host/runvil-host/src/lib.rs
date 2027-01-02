//! Building blocks for a Runvil Host application: Plugin installation,
//! attachments and per-execution scopes, virtual filesystems, direct model
//! clients and multi-model brokers, credential and MCP server storage,
//! loopback daemon discovery and auto-start, and official MCP Registry search.
//!
//! Import shared vocabulary such as [`runvil_types::Error`],
//! [`runvil_context::SharedItem`], and [`runvil_types::ToolDescriptor`] directly
//! from `runvil_types`.

pub use host_client::provide_web_search;
pub use host_plugins::AttachedPlugins;
pub use host_plugins::HostResources;
pub use host_plugins::PackCatalog;
pub use host_plugins::Plugin;
pub use host_plugins::PluginInfo;
pub use host_plugins::PluginReport;
pub use host_plugins::PluginRun;
pub use host_plugins::PluginSet;
pub use host_plugins::PluginSetBuilder;
pub use host_plugins::PluginSource;

pub mod plugins {
    //! Low-level Plugin handles and standalone loaders.

    pub use host_plugins::Attachment;
    pub use host_plugins::RunHandle;
    pub use host_plugins::await_ready;
    pub use host_plugins::load_plugin;
    pub use host_plugins::load_plugin_dir;
    pub use host_plugins::load_plugin_dir_with;
    pub use host_plugins::load_plugin_file;
    pub use host_plugins::load_plugin_file_with;
    pub use host_plugins::load_plugin_with;
}

pub mod plugin {
    //! Runtime Pack instances, descriptors and per-call contexts.

    pub use runvil_plugin::Approval;
    pub use runvil_plugin::NativePrelude;
    pub use runvil_plugin::Pack;
    pub use runvil_plugin::PackDescriptor;
    pub use runvil_plugin::PermissionRequest;
    pub use runvil_plugin::RenderContext;
    pub use runvil_plugin::ReplayCall;
    pub use runvil_plugin::ToolContext;
    pub use runvil_plugin::ToolFiles;
}

pub mod vfs {
    //! Sandboxed virtual filesystems, real and memory backends, and access policies.

    pub use runvil_vfs::Access;
    pub use runvil_vfs::AcquireContext;
    pub use runvil_vfs::AllowAll;
    pub use runvil_vfs::Entry;
    pub use runvil_vfs::ExecId;
    pub use runvil_vfs::FileType;
    pub use runvil_vfs::MemoryBackend;
    pub use runvil_vfs::Mode;
    pub use runvil_vfs::ModeHandle;
    pub use runvil_vfs::ModePolicy;
    pub use runvil_vfs::Op;
    pub use runvil_vfs::OpEvent;
    pub use runvil_vfs::Origin;
    pub use runvil_vfs::PathReason;
    pub use runvil_vfs::Policy;
    pub use runvil_vfs::RealBackend;
    pub use runvil_vfs::Stat;
    pub use runvil_vfs::Verdict;
    pub use runvil_vfs::Vfs;
    pub use runvil_vfs::VfsAccess;
    pub use runvil_vfs::VfsError;
    pub use runvil_vfs::VfsOp;
    pub use runvil_vfs::VfsOutcome;
    pub use runvil_vfs::VfsPath;
    pub use runvil_vfs::VfsPathBuf;
    pub use runvil_vfs::VfsRef;
    pub use runvil_vfs::VfsRefBuilder;
    pub use runvil_vfs::Writability;
    pub use runvil_vfs::validate_store_path;
}

pub mod client {
    //! Provider endpoints, direct model handles, multi-model brokers, gateway inference clients, and Brave web search.

    pub use host_client::Broker;
    pub use host_client::BrokerConfig;
    pub use host_client::BrokerPool;
    pub use host_client::Client;
    pub use host_client::DEFAULT_BRAVE_BASE_URL;
    pub use host_client::DEFAULT_MODEL_SHEET_URL;
    pub use host_client::GatewayBroker;
    pub use host_client::GatewayConfig;
    pub use host_client::GatewayErrorResponse;
    pub use host_client::InferCall;
    pub use host_client::InferInput;
    pub use host_client::InferWireEvent;
    pub use host_client::InferWireRequest;
    pub use host_client::Model;
    pub use host_client::ModelChoice;
    pub use host_client::ModelSheetFetch;
    pub use host_client::ModelsListEntry;
    pub use host_client::ModelsListResponse;
    pub use host_client::ProbeConsent;
    pub use host_client::ROUTE_INFER;
    pub use host_client::ROUTE_MODELS;
    pub use host_client::ROUTE_SEARCH;
    pub use host_client::RateLimit;
    pub use host_client::SafeSearch;
    pub use host_client::SearchFailure;
    pub use host_client::SearchFreshness;
    pub use host_client::SearchRequest;
    pub use host_client::SearchResult;
    pub use host_client::SearchResults;
    pub use host_client::ToolProbeOutcome;
    pub use host_client::WEB_SEARCH_RESOURCE;
    pub use host_client::WebSearchClient;
    pub use host_client::WebSearchResource;
    pub use host_client::canonicalize_web_url;
    pub use host_client::clean_web_url;
    pub use host_client::decode_sse_event;
    pub use host_client::encode_sse_event;
    pub use host_client::fetch_model_sheet;
    pub use host_providers::ALL_PROVIDERS;
    pub use host_providers::BaseUrl;
    pub use host_providers::Dialect;
    pub use host_providers::Endpoint;
    pub use host_providers::ProviderSpec;
    pub use host_providers::provider_by_name;
    pub use host_providers::resolve_model_slug;
}

pub mod providers {
    //! Wire-level request encoders, reply decoders, and Server-Sent Event framing.

    pub use host_providers::ModelSheet;
    pub use host_providers::NativeStream;
    pub use host_providers::SseSplitter;
    pub use host_providers::apply_profile;
    pub use host_providers::decode_reply;
    pub use host_providers::encode_for_provider;
    pub use host_providers::encode_request;
    pub use host_providers::ends_sse_event;
    pub use host_providers::format_base_name;
    pub use host_providers::format_model_label;
    pub use host_providers::gemini_address;
    pub use host_providers::install_model_sheet;
    pub use host_providers::sse_data;
    pub use host_providers::sse_lines;
    pub use host_providers::sse_lines_inclusive;
}

pub mod keys {
    //! Keyring and encrypted-vault storage for provider keys, default model, and MCP servers.

    pub use host_keys::AssetEndpoint;
    pub use host_keys::CREDENTIALS_DIR_ENV;
    pub use host_keys::ConfigUsage;
    pub use host_keys::CredentialSource;
    pub use host_keys::CredentialStatus;
    pub use host_keys::KeyBackend;
    pub use host_keys::KeyStore;
    pub use host_keys::McpEnv;
    pub use host_keys::McpKeyValue;
    pub use host_keys::McpServer;
    pub use host_keys::McpServerInput;
    pub use host_keys::McpServerLimits;
    pub use host_keys::McpServerSpec;
    pub use host_keys::McpServerStatus;
    pub use host_keys::McpTarget;
    pub use host_keys::McpTargetCheck;
    pub use host_keys::McpTargetInput;
    pub use host_keys::ModelSource;
    pub use host_keys::ModelSourceState;
    pub use host_keys::OAuthPkceSpec;
    pub use host_keys::ProbeKind;
    pub use host_keys::Provider;
    pub use host_keys::ProviderEntry;
    pub use host_keys::ProviderKind;
    pub use host_keys::ResolvedMcpHttp;
    pub use host_keys::ResolvedMcpServer;
    pub use host_keys::ResolvedMcpTarget;
    pub use host_keys::ResolvedSecrets;
    pub use host_keys::Resolver;
    pub use host_keys::SavedEndpoint;
    pub use host_keys::SavedMcpServer;
    pub use host_keys::ServiceEndpoint;
    pub use host_keys::StorageKind;
    pub use host_keys::catalog;
    pub use host_keys::check_mcp_target;
    pub use host_keys::find_provider;
    pub use host_keys::secret_hint;
    pub use host_keys::validate_http_base;
    pub use host_keys::validate_secret;
}

pub mod mcp_registry {
    //! Read-only client for searching the official MCP Registry.

    pub use host_mcp_registry::InputField;
    pub use host_mcp_registry::RegistryClient;
    pub use host_mcp_registry::RegistryEntry;
    pub use host_mcp_registry::RegistryError;
    pub use host_mcp_registry::SearchPage;
    pub use host_mcp_registry::TransportChoice;
}

pub mod daemon {
    //! Loopback daemon discovery, lockfile coordination, health probing, and detached auto-start.

    pub use host_daemon::DEFAULT_IDLE_TIMEOUT_SECS;
    pub use host_daemon::DEFAULT_PORT;
    pub use host_daemon::DaemonConfig;
    pub use host_daemon::DaemonError;
    pub use host_daemon::DaemonInfo;
    pub use host_daemon::DaemonLock;
    pub use host_daemon::HealthSnapshot;
    pub use host_daemon::ROUTE_RELOAD;
    pub use host_daemon::ROUTE_SHUTDOWN;
    pub use host_daemon::current_build_id;
    pub use host_daemon::default_port;
    pub use host_daemon::ensure_running;
    pub use host_daemon::probe_health;
    pub use host_daemon::read_daemon_file;
    pub use host_daemon::read_live_daemon;
    pub use host_daemon::reload_daemon;
    pub use host_daemon::remove_daemon_file;
    pub use host_daemon::request_reload;
    pub use host_daemon::request_shutdown;
    pub use host_daemon::resolve_runvil_binary;
    pub use host_daemon::run_dir;
    pub use host_daemon::stop_daemon;
    pub use host_daemon::wait_for_daemon_ready;
    pub use host_daemon::write_daemon_file;
}
