//! OpenAPI 3.1.0 and MCP tool schema generator for the loopback daemon.

use std::sync::LazyLock;

use agent_host::{PublishedPrompt, operations};
use agent_service::DEFAULT_PORT;
use bytes::Bytes;
use rmcp::model::{ProtocolVersion, Tool};
use runvil_context::InferenceResponse;
use runvil_host::client::{
    GatewayErrorResponse, InferWireEvent, InferWireRequest, ModelsListResponse, SearchRequest,
    SearchResults,
};
use schemars::generate::SchemaSettings;
use serde_json::{Map, Value, json};

pub(crate) const ROUTE_HEALTH: &str = "/health";
pub(crate) const ROUTE_OPENAPI: &str = "/openapi.json";
pub(crate) const ROUTE_MCP: &str = "/mcp";
pub(crate) const ROUTE_MCP_SLASH: &str = "/mcp/";
pub(crate) const ROUTE_MODELS: &str = runvil_host::client::ROUTE_MODELS;
pub(crate) const ROUTE_INFER: &str = runvil_host::client::ROUTE_INFER;
pub(crate) const ROUTE_PROBE_TOOLS: &str = "/runvil/v1/probe-tools";
pub(crate) const ROUTE_SEARCH: &str = runvil_host::client::ROUTE_SEARCH;
pub(crate) const ROUTE_RELOAD: &str = agent_service::ROUTE_RELOAD;
pub(crate) const ROUTE_SHUTDOWN: &str = agent_service::ROUTE_SHUTDOWN;

const HEALTH_STATUS_OK: &str = "ok";
const RELOAD_STATUS: &str = "reloaded";
const SHUTDOWN_STATUS: &str = "shutting_down";

/// Every HTTP route dispatched by `server::handle_http`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HttpRoute {
    Health,
    OpenApi,
    Mcp,
    Models,
    Infer,
    ProbeTools,
    Search,
    Reload,
    Shutdown,
}

/// One canonical HTTP route and its supported lowercase OpenAPI method keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HttpRouteSpec {
    pub(crate) route: HttpRoute,
    pub(crate) path: &'static str,
    pub(crate) methods: &'static [&'static str],
}

/// Complete loopback HTTP route table handled by `server::handle_http`.
pub(crate) const HTTP_ROUTES: &[HttpRouteSpec] = &[
    HttpRouteSpec {
        route: HttpRoute::Health,
        path: ROUTE_HEALTH,
        methods: &["get"],
    },
    HttpRouteSpec {
        route: HttpRoute::OpenApi,
        path: ROUTE_OPENAPI,
        methods: &["get"],
    },
    HttpRouteSpec {
        route: HttpRoute::Mcp,
        path: ROUTE_MCP,
        methods: &["post", "get", "delete"],
    },
    HttpRouteSpec {
        route: HttpRoute::Models,
        path: ROUTE_MODELS,
        methods: &["get"],
    },
    HttpRouteSpec {
        route: HttpRoute::Infer,
        path: ROUTE_INFER,
        methods: &["post"],
    },
    HttpRouteSpec {
        route: HttpRoute::ProbeTools,
        path: ROUTE_PROBE_TOOLS,
        methods: &["post"],
    },
    HttpRouteSpec {
        route: HttpRoute::Search,
        path: ROUTE_SEARCH,
        methods: &["post"],
    },
    HttpRouteSpec {
        route: HttpRoute::Reload,
        path: ROUTE_RELOAD,
        methods: &["post"],
    },
    HttpRouteSpec {
        route: HttpRoute::Shutdown,
        path: ROUTE_SHUTDOWN,
        methods: &["post"],
    },
];

static OPENAPI_BYTES: LazyLock<Bytes> =
    LazyLock::new(|| Bytes::from(openapi_document().to_string()));

/// Schema descriptor for one mounted prompt-catalog MCP endpoint (`/mcp/<slug>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogSchema {
    /// Validated URL-safe catalog slug mounted at `/mcp/<slug>`.
    pub slug: String,
    /// Published MCP tool definitions serialized from `rmcp::model::Tool`.
    pub tools: Vec<Value>,
    /// Whether `/mcp/<slug>` requires a scoped bearer token.
    pub requires_auth: bool,
}

impl CatalogSchema {
    /// Builds a [`CatalogSchema`] directly from compiled [`PublishedPrompt`] entries.
    #[must_use]
    pub fn from_published(
        slug: impl Into<String>,
        published: &[PublishedPrompt],
        requires_auth: bool,
    ) -> Self {
        let tools: Vec<Tool> = published
            .iter()
            .map(crate::catalog::tool_from_published)
            .collect();
        Self::from_tools(slug, &tools, requires_auth)
    }

    pub(crate) fn from_tools(slug: impl Into<String>, tools: &[Tool], requires_auth: bool) -> Self {
        let tools = tools
            .iter()
            .map(|tool| serde_json::to_value(tool).unwrap_or_else(|_| json!({})))
            .collect();
        Self {
            slug: slug.into(),
            tools,
            requires_auth,
        }
    }
}

/// Builds the OpenAPI 3.1.0 schema document for `runvil serve` with zero
/// mounted prompt catalogs.
///
/// The document covers every loopback HTTP route handled by the daemon and
/// embeds the ordered MCP tool catalog from [`agent_host::operations`] under
/// `x-runvil-mcp-tools`.
///
/// # Examples
///
/// ```
/// let doc = agent_mcp::openapi_document();
/// assert_eq!(doc["openapi"], "3.1.0");
/// assert!(doc["paths"]["/openapi.json"]["get"].is_object());
/// assert!(doc["paths"]["/runvil/v1/infer"]["post"].is_object());
/// ```
#[must_use]
pub fn openapi_document() -> Value {
    openapi_document_with_catalogs(&[])
}

/// Builds the OpenAPI 3.1.0 schema document for `runvil serve`, including each
/// visible mounted prompt catalog's `/mcp/<slug>` routes and published prompt
/// tool schemas under `x-runvil-mcp-catalogs`.
#[must_use]
pub fn openapi_document_with_catalogs(catalogs: &[CatalogSchema]) -> Value {
    json!({
        "openapi": "3.1.0",
        "jsonSchemaDialect": "https://spec.openapis.org/oas/3.1/dialect/base",
        "info": {
            "title": "Runvil Agent API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Loopback HTTP gateway and Streamable HTTP MCP API served by `runvil serve`."
        },
        "servers": [
            {
                "url": format!("http://127.0.0.1:{DEFAULT_PORT}"),
                "description": "Default local Runvil daemon"
            }
        ],
        "paths": paths_object(catalogs),
        "components": components_object(),
        "x-runvil-mcp-tools": mcp_tools_array(),
        "x-runvil-mcp-catalogs": mcp_catalogs_object(catalogs),
    })
}

pub(crate) fn openapi_bytes() -> Bytes {
    Bytes::clone(&OPENAPI_BYTES)
}

pub(crate) fn health_payload(
    build_id: &str,
    pid: u32,
    active_jobs: u64,
    completed_jobs: u64,
    uptime_secs: u64,
    protocol_version: &ProtocolVersion,
) -> Value {
    json!({
        "status": HEALTH_STATUS_OK,
        "version": env!("CARGO_PKG_VERSION"),
        "built_at": agent_host::BUILT_AT,
        "build_id": build_id,
        "pid": pid,
        "active_jobs": active_jobs,
        "completed_jobs": completed_jobs,
        "uptime_secs": uptime_secs,
        "protocol_version": protocol_version,
    })
}

pub(crate) fn reload_payload() -> Value {
    json!({
        "status": RELOAD_STATUS,
    })
}

pub(crate) fn shutdown_payload() -> Value {
    json!({
        "status": SHUTDOWN_STATUS,
    })
}

fn paths_object(catalogs: &[CatalogSchema]) -> Value {
    let mut paths = Map::new();
    for spec in HTTP_ROUTES {
        paths.insert(spec.path.into(), path_item(spec.route));
    }
    for catalog in catalogs {
        paths.insert(
            format!("/mcp/{}", catalog.slug),
            catalog_mcp_path_item(&catalog.slug, catalog.requires_auth),
        );
    }
    Value::Object(paths)
}

fn mcp_catalogs_object(catalogs: &[CatalogSchema]) -> Value {
    let mut map = Map::new();
    for catalog in catalogs {
        map.insert(
            catalog.slug.clone(),
            json!({
                "path": format!("/mcp/{}", catalog.slug),
                "authenticated": catalog.requires_auth,
                "tools": catalog.tools,
            }),
        );
    }
    Value::Object(map)
}

fn catalog_mcp_path_item(slug: &str, requires_auth: bool) -> Value {
    let mut item = mcp_path_item();
    if let Some(obj) = item.as_object_mut() {
        for (method, suffix) in [("post", "Post"), ("get", "Get"), ("delete", "Delete")] {
            if let Some(op) = obj.get_mut(method).and_then(Value::as_object_mut) {
                op.insert(
                    "operationId".into(),
                    Value::String(format!("mcpCatalog{suffix}_{slug}")),
                );
                if requires_auth {
                    op.insert("security".into(), json!([{"bearerAuth": []}]));
                    if let Some(responses) = op.get_mut("responses").and_then(Value::as_object_mut)
                    {
                        responses.insert(
                            "401".into(),
                            json!({"description": "Missing or invalid catalog bearer token."}),
                        );
                    }
                }
            }
        }
    }
    item
}

fn path_item(route: HttpRoute) -> Value {
    match route {
        HttpRoute::Health => health_path_item(),
        HttpRoute::OpenApi => openapi_path_item(),
        HttpRoute::Mcp => mcp_path_item(),
        HttpRoute::Models => models_path_item(),
        HttpRoute::Infer => infer_path_item(),
        HttpRoute::ProbeTools => probe_tools_path_item(),
        HttpRoute::Search => search_path_item(),
        HttpRoute::Reload => reload_path_item(),
        HttpRoute::Shutdown => shutdown_path_item(),
    }
}

const LOOPBACK_FORBIDDEN_REF: &str = "#/components/responses/LoopbackForbidden";
const GATEWAY_ERROR_REF: &str = "#/components/schemas/GatewayErrorResponse";

fn gateway_error_content(description: &str) -> Value {
    json!({
        "description": description,
        "content": {
            "application/json": {
                "schema": {
                    "$ref": GATEWAY_ERROR_REF
                }
            }
        }
    })
}

fn health_path_item() -> Value {
    json!({
        "get": {
            "operationId": "getHealth",
            "summary": "Check daemon liveness and job readiness",
            "responses": {
                "200": {
                    "description": "Daemon health and readiness snapshot.",
                    "content": {
                        "application/json": {
                            "schema": {
                                "$ref": "#/components/schemas/HealthResponse"
                            }
                        }
                    }
                },
                "403": {
                    "$ref": LOOPBACK_FORBIDDEN_REF
                }
            }
        }
    })
}

fn openapi_path_item() -> Value {
    json!({
        "get": {
            "operationId": "getOpenApiDocument",
            "summary": "Fetch the OpenAPI 3.1 and MCP tool schema document",
            "responses": {
                "200": {
                    "description": "OpenAPI 3.1.0 document covering all HTTP routes and embedded MCP tools.",
                    "content": {
                        "application/json": {
                            "schema": {
                                "type": "object"
                            }
                        }
                    }
                },
                "403": {
                    "$ref": LOOPBACK_FORBIDDEN_REF
                }
            }
        }
    })
}

fn mcp_path_item() -> Value {
    json!({
        "post": {
            "operationId": "mcpPost",
            "summary": "Send an MCP Streamable HTTP JSON-RPC request or notification",
            "parameters": mcp_header_parameters(),
            "requestBody": {
                "required": true,
                "content": {
                    "application/json": {
                        "schema": {
                            "type": "object"
                        }
                    }
                }
            },
            "responses": {
                "200": {
                    "description": "JSON-RPC response payload or Server-Sent Events stream.",
                    "content": {
                        "application/json": {
                            "schema": {
                                "type": "object"
                            }
                        },
                        "text/event-stream": {
                            "schema": {
                                "type": "string"
                            }
                        }
                    }
                },
                "202": {
                    "description": "Notification accepted with no response body."
                },
                "400": {
                    "description": "Malformed request, unsupported protocol version, or missing session header."
                },
                "403": {
                    "$ref": LOOPBACK_FORBIDDEN_REF
                },
                "413": {
                    "description": "Request body exceeded the 4 MiB limit."
                }
            }
        },
        "get": {
            "operationId": "mcpGet",
            "summary": "Open a standalone MCP Server-Sent Events stream for a legacy session",
            "parameters": mcp_header_parameters(),
            "responses": {
                "200": {
                    "description": "Server-Sent Events notification stream.",
                    "content": {
                        "text/event-stream": {
                            "schema": {
                                "type": "string"
                            }
                        }
                    }
                },
                "400": {
                    "description": "Missing or invalid session or Accept header."
                },
                "403": {
                    "$ref": LOOPBACK_FORBIDDEN_REF
                },
                "405": {
                    "description": "Standalone GET streams are not used on stateless protocol revisions."
                }
            }
        },
        "delete": {
            "operationId": "mcpDelete",
            "summary": "Close an existing legacy MCP HTTP session",
            "parameters": mcp_header_parameters(),
            "responses": {
                "202": {
                    "description": "Session terminated."
                },
                "400": {
                    "description": "Missing or invalid session header."
                },
                "403": {
                    "$ref": LOOPBACK_FORBIDDEN_REF
                },
                "404": {
                    "description": "Unknown or already closed session."
                }
            }
        }
    })
}

fn mcp_header_parameters() -> Value {
    json!([
        {
            "name": "Mcp-Session-Id",
            "in": "header",
            "required": false,
            "description": "Legacy MCP session identifier returned by initialize.",
            "schema": {
                "type": "string"
            }
        },
        {
            "name": "MCP-Protocol-Version",
            "in": "header",
            "required": false,
            "description": "Negotiated MCP protocol revision (for example 2026-07-28 or 2025-11-25).",
            "schema": {
                "type": "string"
            }
        },
        {
            "name": "Mcp-Method",
            "in": "header",
            "required": false,
            "description": "JSON-RPC method name required on stateless 2026-07-28 raw HTTP calls.",
            "schema": {
                "type": "string"
            }
        },
        {
            "name": "Mcp-Name",
            "in": "header",
            "required": false,
            "description": "Tool name, resource URI, or private task ID on stateless 2026-07-28 raw HTTP calls.",
            "schema": {
                "type": "string"
            }
        }
    ])
}

fn models_path_item() -> Value {
    json!({
        "get": {
            "operationId": "getModels",
            "summary": "List configured and discovered models with Runvil capability metadata",
            "security": [
                {
                    "bearerAuth": []
                }
            ],
            "parameters": [
                {
                    "name": "provider",
                    "in": "query",
                    "required": false,
                    "description": "Optional canonical provider or custom endpoint identifier filter.",
                    "schema": {
                        "type": "string"
                    }
                },
                {
                    "name": "discover",
                    "in": "query",
                    "required": false,
                    "description": "When true (default), query configured providers over HTTP; when false, return local selection descriptors without network calls.",
                    "schema": {
                        "type": "boolean",
                        "default": true
                    }
                }
            ],
            "responses": {
                "200": {
                    "description": "Standard model listing carrying Runvil descriptors and role selection.",
                    "headers": {
                        "Runvil-Model-Identity": {
                            "description": "Model IDs preserve the complete deployment selector.",
                            "schema": { "type": "string", "const": "selector-v1" }
                        }
                    },
                    "content": {
                        "application/json": {
                            "schema": {
                                "$ref": "#/components/schemas/ModelsListResponse"
                            }
                        }
                    }
                },
                "400": gateway_error_content("Invalid query parameter or unknown provider identifier."),
                "401": gateway_error_content("Missing or invalid bearer token, or upstream credential rejected."),
                "403": {
                    "$ref": LOOPBACK_FORBIDDEN_REF
                },
                "429": gateway_error_content("Upstream provider rate limit or quota exhausted."),
                "502": gateway_error_content("Upstream provider transport or protocol error."),
                "503": gateway_error_content("Provider or credential store unavailable."),
                "504": gateway_error_content("Upstream model discovery timed out.")
            }
        }
    })
}

fn infer_path_item() -> Value {
    json!({
        "post": {
            "operationId": "postInfer",
            "summary": "Execute one lossless Runvil inference turn as JSON or Server-Sent Events",
            "security": [
                {
                    "bearerAuth": []
                }
            ],
            "requestBody": {
                "required": true,
                "content": {
                    "application/json": {
                        "schema": {
                            "$ref": "#/components/schemas/InferWireRequest"
                        }
                    }
                }
            },
            "responses": {
                "200": {
                    "description": "Non-streaming InferenceResponse JSON or SSE stream of InferWireEvent frames.",
                    "content": {
                        "application/json": {
                            "schema": {
                                "$ref": "#/components/schemas/InferenceResponse"
                            }
                        },
                        "text/event-stream": {
                            "schema": {
                                "type": "string",
                                "description": "Server-Sent Events stream where each data frame encodes an InferWireEvent JSON object."
                            },
                            "x-runvil-event-schema": {
                                "$ref": "#/components/schemas/InferWireEvent"
                            }
                        }
                    }
                },
                "400": gateway_error_content("Malformed JSON payload, invalid request, or unknown endpoint."),
                "401": gateway_error_content("Missing or invalid bearer token, or upstream credential rejected."),
                "403": {
                    "$ref": LOOPBACK_FORBIDDEN_REF
                },
                "413": gateway_error_content("Request body exceeded the 16 MiB limit."),
                "429": gateway_error_content("Upstream provider rate limit or quota exhausted."),
                "502": gateway_error_content("Upstream provider transport or protocol error."),
                "503": gateway_error_content("Model route or credentials are not configured, or upstream is overloaded."),
                "504": gateway_error_content("Upstream model inference timed out.")
            }
        }
    })
}

fn probe_tools_path_item() -> Value {
    json!({
        "post": {
            "operationId": "postProbeTools",
            "summary": "Check basic tool calling with up to one billable provider request",
            "description": "The provider may charge even on timeout. Obtain fresh consent before every submission. Identical checks share an ongoing request or reuse a confirmed result until daemon reload or exit. Disconnecting stops only your wait. A retry may incur another charge. Never retry automatically.",
            "security": [{"bearerAuth": []}],
            "requestBody": {
                "required": true,
                "content": {"application/json": {
                    "schema": {"$ref": "#/components/schemas/ToolProbeRequest"},
                    "example": {"model": "local/reviewer", "thinking": false, "allow_charge": true}
                }}
            },
            "responses": {
                "200": {
                    "description": "Basic tool calling for the effective settings. A timeout is inconclusive unless the provider has already rejected the request. Only supported and unsupported results are cached.",
                    "content": {"application/json": {
                        "schema": {"$ref": "#/components/schemas/ToolProbeReport"}
                    }}
                },
                "400": gateway_error_content("Invalid selector, unknown endpoint, incompatible settings, missing consent or a provider rejection such as an unknown model."),
                "401": gateway_error_content("Missing or invalid bearer token, or upstream credential rejected."),
                "403": gateway_error_content("An empty response means the Host or Origin failed the loopback check. A JSON error with reason provider_rejected_key means the provider rejected its credential."),
                "413": gateway_error_content("Request body exceeded 64 KiB."),
                "429": gateway_error_content("Provider rate limit or quota exhausted."),
                "502": gateway_error_content("Provider transport or protocol error."),
                "503": gateway_error_content("Provider, credentials or daemon unavailable."),
                "default": gateway_error_content("The check could not finish.")
            }
        }
    })
}

fn search_path_item() -> Value {
    json!({
        "post": {
            "operationId": "postSearch",
            "summary": "Execute a rate-limited web search through the daemon's shared Brave pacer",
            "security": [
                {
                    "bearerAuth": []
                }
            ],
            "requestBody": {
                "required": true,
                "content": {
                    "application/json": {
                        "schema": {
                            "$ref": "#/components/schemas/SearchRequest"
                        }
                    }
                }
            },
            "responses": {
                "200": {
                    "description": "Cleaned web search results.",
                    "content": {
                        "application/json": {
                            "schema": {
                                "$ref": "#/components/schemas/SearchResults"
                            }
                        }
                    }
                },
                "400": gateway_error_content("Malformed JSON payload or invalid search parameters."),
                "401": gateway_error_content("Missing or invalid bearer token."),
                "403": {
                    "$ref": LOOPBACK_FORBIDDEN_REF
                },
                "413": gateway_error_content("Request body exceeded the 1 MiB limit."),
                "429": gateway_error_content("Search backend rate limit exceeded."),
                "502": gateway_error_content("Search backend transport or protocol error."),
                "503": gateway_error_content("Web search credentials are not configured."),
                "504": gateway_error_content("Search request timed out.")
            }
        }
    })
}

fn reload_path_item() -> Value {
    json!({
        "post": {
            "operationId": "postReload",
            "summary": "Reload credentials and clear cached catalogs",
            "description": "Atomically reloads stored credentials, custom endpoints, role defaults, and Host resources into the running daemon, discarding cached model catalogs and tool-calling probes.",
            "security": [
                {
                    "bearerAuth": []
                }
            ],
            "responses": {
                "200": {
                    "description": "Credentials and configuration reloaded.",
                    "content": {
                        "application/json": {
                            "schema": {
                                "$ref": "#/components/schemas/ReloadResponse"
                            }
                        }
                    }
                },
                "401": {
                    "description": "Missing or invalid bearer token."
                },
                "403": {
                    "$ref": LOOPBACK_FORBIDDEN_REF
                },
                "500": gateway_error_content("Reload failed; previous configuration remains active.")
            }
        }
    })
}

fn shutdown_path_item() -> Value {
    json!({
        "post": {
            "operationId": "postShutdown",
            "summary": "Request graceful daemon shutdown",
            "security": [
                {
                    "bearerAuth": []
                }
            ],
            "parameters": [
                {
                    "name": "X-Runvil-If-Idle",
                    "in": "header",
                    "required": false,
                    "description": "When present, reject shutdown with 409 Conflict if any jobs or gateway calls are active.",
                    "schema": {
                        "type": "string"
                    }
                }
            ],
            "responses": {
                "200": {
                    "description": "Graceful shutdown initiated.",
                    "content": {
                        "application/json": {
                            "schema": {
                                "$ref": "#/components/schemas/ShutdownResponse"
                            }
                        }
                    }
                },
                "401": {
                    "description": "Missing or invalid bearer token."
                },
                "403": {
                    "$ref": LOOPBACK_FORBIDDEN_REF
                },
                "409": {
                    "description": "Daemon has active jobs or gateway calls and X-Runvil-If-Idle was set."
                }
            }
        }
    })
}

fn components_object() -> Value {
    json!({
        "schemas": build_component_schemas(),
        "responses": {
            "LoopbackForbidden": {
                "description": "Non-loopback Host or Origin header rejected by DNS-rebinding protection."
            }
        },
        "securitySchemes": {
            "bearerAuth": {
                "type": "http",
                "scheme": "bearer"
            }
        }
    })
}

fn build_component_schemas() -> Value {
    let mut schemas = Map::new();
    schemas.insert("HealthResponse".into(), health_response_schema());
    schemas.insert("ReloadResponse".into(), reload_response_schema());
    schemas.insert("ShutdownResponse".into(), shutdown_response_schema());

    register_schema::<InferWireRequest>(&mut schemas, "InferWireRequest");
    register_schema::<InferenceResponse>(&mut schemas, "InferenceResponse");
    register_schema::<InferWireEvent>(&mut schemas, "InferWireEvent");
    register_schema::<ModelsListResponse>(&mut schemas, "ModelsListResponse");
    register_schema::<GatewayErrorResponse>(&mut schemas, "GatewayErrorResponse");
    register_schema::<SearchRequest>(&mut schemas, "SearchRequest");
    register_schema::<SearchResults>(&mut schemas, "SearchResults");
    register_schema::<runvil_types::InferenceOptions>(&mut schemas, "InferenceOptions");
    register_schema::<runvil_types::SamplingTemperature>(&mut schemas, "SamplingTemperature");
    register_schema::<runvil_types::ThinkingEffort>(&mut schemas, "ThinkingEffort");
    schemas.insert("ToolProbeRequest".into(), json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["model", "allow_charge"],
        "properties": {
            "model": {"type": "string", "description": "Full endpoint/model selector, including the deployment when required.", "pattern": "^[^/]+/.+"},
            "allow_charge": {"type": "boolean", "const": true},
            "temperature": {"$ref": "#/components/schemas/SamplingTemperature"},
            "max_tokens": {"type": "integer", "minimum": 1, "maximum": u32::MAX},
            "thinking": {"type": "boolean"},
            "thinking_budget": {"type": "integer", "minimum": 1, "maximum": u32::MAX},
            "effort": {"$ref": "#/components/schemas/ThinkingEffort"}
        }
    }));
    schemas.insert("ToolProbeReport".into(), json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["model", "effective_settings", "outcome", "cached"],
        "properties": {
            "model": {"type": "string"},
            "effective_settings": {"$ref": "#/components/schemas/InferenceOptions"},
            "outcome": {"type": "string", "enum": ["supported", "unsupported", "inconclusive"]},
            "cached": {"type": "boolean", "description": "True only when the daemon reused a saved result. Callers sharing a live request all receive false."}
        }
    }));

    Value::Object(schemas)
}

fn register_schema<T: schemars::JsonSchema>(schemas: &mut Map<String, Value>, name: &str) {
    let mut settings = SchemaSettings::draft2020_12();
    settings.meta_schema = None;
    let generator = settings.into_generator();
    let root = generator.into_root_schema_for::<T>();
    let mut value = serde_json::to_value(root).unwrap_or_else(|_| json!({}));
    if let Some(obj) = value.as_object_mut() {
        obj.remove("$schema");
        if let Some(Value::Object(defs)) = obj.remove("$defs") {
            for (def_name, mut def_val) in defs {
                rewrite_defs_refs(&mut def_val);
                schemas.entry(def_name).or_insert(def_val);
            }
        }
    }
    rewrite_defs_refs(&mut value);
    schemas.insert(name.into(), value);
}

fn rewrite_defs_refs(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(ref_str)) = map.get_mut("$ref")
                && let Some(rest) = ref_str.strip_prefix("#/$defs/")
            {
                *ref_str = format!("#/components/schemas/{rest}");
            }
            for child in map.values_mut() {
                rewrite_defs_refs(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                rewrite_defs_refs(item);
            }
        }
        _ => {}
    }
}

fn health_response_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "status",
            "version",
            "built_at",
            "build_id",
            "pid",
            "active_jobs",
            "completed_jobs",
            "uptime_secs",
            "protocol_version"
        ],
        "properties": {
            "status": {
                "type": "string",
                "const": HEALTH_STATUS_OK
            },
            "version": {
                "type": "string"
            },
            "built_at": {
                "type": "string"
            },
            "build_id": {
                "type": "string"
            },
            "pid": {
                "type": "integer",
                "minimum": 0
            },
            "active_jobs": {
                "type": "integer",
                "minimum": 0
            },
            "completed_jobs": {
                "type": "integer",
                "minimum": 0
            },
            "uptime_secs": {
                "type": "integer",
                "minimum": 0
            },
            "protocol_version": {
                "type": "string"
            }
        }
    })
}

fn reload_response_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["status"],
        "properties": {
            "status": {
                "type": "string",
                "const": RELOAD_STATUS
            }
        }
    })
}

fn shutdown_response_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["status"],
        "properties": {
            "status": {
                "type": "string",
                "const": SHUTDOWN_STATUS
            }
        }
    })
}

fn mcp_tools_array() -> Value {
    let tools = crate::protocol::tool_definitions()
        .iter()
        .zip(operations())
        .map(|(tool, op)| {
            let mut entry = serde_json::to_value(tool).unwrap_or_else(|_| json!({}));
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("verb".into(), Value::from(op.name));
            }
            entry
        })
        .collect();
    Value::Array(tools)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;

    fn assert_matches_object_schema(value: &Value, schema: &Value) {
        let obj = value.as_object().expect("JSON object payload");
        let props = schema["properties"].as_object().expect("schema properties");
        let required: BTreeSet<&str> = schema["required"]
            .as_array()
            .expect("schema required array")
            .iter()
            .map(|entry| entry.as_str().expect("required key string"))
            .collect();
        let actual_keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
        let prop_keys: BTreeSet<&str> = props.keys().map(String::as_str).collect();

        assert_eq!(actual_keys, required, "payload keys must match required");
        assert_eq!(actual_keys, prop_keys, "payload keys must match properties");

        for (key, prop_schema) in props {
            let field = &obj[key];
            match prop_schema["type"].as_str().expect("property type") {
                "string" => {
                    let s = field.as_str().expect("expected string field");
                    if let Some(expected) = prop_schema.get("const").and_then(Value::as_str) {
                        assert_eq!(s, expected, "field `{key}` const mismatch");
                    }
                }
                "integer" => {
                    let n = field.as_u64().expect("expected non-negative integer field");
                    if let Some(min) = prop_schema.get("minimum").and_then(Value::as_u64) {
                        assert!(n >= min, "field `{key}` below minimum {min}");
                    }
                }
                other => panic!("unexpected schema property type `{other}` for `{key}`"),
            }
        }
    }

    fn collect_refs<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
        match value {
            Value::Object(map) => {
                if let Some(Value::String(ref_str)) = map.get("$ref") {
                    out.push(ref_str.as_str());
                }
                for child in map.values() {
                    collect_refs(child, out);
                }
            }
            Value::Array(items) => {
                for item in items {
                    collect_refs(item, out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn openapi_paths_match_server_route_table_exactly() {
        let doc = openapi_document();
        assert_eq!(doc["openapi"], "3.1.0");
        assert_eq!(
            doc["jsonSchemaDialect"],
            "https://spec.openapis.org/oas/3.1/dialect/base"
        );
        assert_eq!(doc["info"]["title"], "Runvil Agent API");
        assert_eq!(doc["info"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            doc["servers"][0]["url"],
            format!("http://127.0.0.1:{DEFAULT_PORT}")
        );

        let expected: BTreeMap<&str, BTreeSet<&str>> = HTTP_ROUTES
            .iter()
            .map(|route| (route.path, route.methods.iter().copied().collect()))
            .collect();
        let actual: BTreeMap<&str, BTreeSet<&str>> = doc["paths"]
            .as_object()
            .expect("paths object")
            .iter()
            .map(|(path, item)| {
                let methods = item
                    .as_object()
                    .expect("path item object")
                    .keys()
                    .map(String::as_str)
                    .collect();
                (path.as_str(), methods)
            })
            .collect();

        assert_eq!(actual, expected);

        for spec in HTTP_ROUTES {
            for method_name in spec.methods {
                let method = http::Method::from_bytes(method_name.to_ascii_uppercase().as_bytes())
                    .expect("valid HTTP method");
                assert_eq!(
                    crate::server::match_route(&method, spec.path),
                    Some(spec.route),
                    "server::match_route must match {method} {}",
                    spec.path
                );
            }
        }
        for method in [http::Method::POST, http::Method::GET, http::Method::DELETE] {
            assert_eq!(
                crate::server::match_route(&method, ROUTE_MCP_SLASH),
                Some(HttpRoute::Mcp)
            );
        }
        assert_eq!(
            crate::server::match_route(&http::Method::POST, ROUTE_HEALTH),
            None
        );
        assert_eq!(
            crate::server::match_route(&http::Method::POST, ROUTE_OPENAPI),
            None
        );
        assert_eq!(
            crate::server::match_route(&http::Method::POST, ROUTE_MODELS),
            None
        );
        assert_eq!(
            crate::server::match_route(&http::Method::GET, ROUTE_INFER),
            None
        );
        assert_eq!(
            crate::server::match_route(&http::Method::GET, ROUTE_SEARCH),
            None
        );
        assert_eq!(
            crate::server::match_route(&http::Method::GET, ROUTE_RELOAD),
            None
        );
        assert_eq!(
            crate::server::match_route(&http::Method::GET, ROUTE_SHUTDOWN),
            None
        );
        assert_eq!(
            crate::server::match_route(&http::Method::POST, "/internal/shutdown"),
            None
        );
    }

    #[test]
    fn probe_tools_requires_consent_and_is_not_an_mcp_tool() {
        let doc = openapi_document();
        assert_eq!(
            crate::server::match_route(&http::Method::GET, ROUTE_PROBE_TOOLS),
            None
        );
        let request = &doc["components"]["schemas"]["ToolProbeRequest"];
        assert_eq!(request["required"], json!(["model", "allow_charge"]));
        assert_eq!(request["properties"]["allow_charge"]["const"], true);
        assert_eq!(request["additionalProperties"], false);
        assert_eq!(
            doc["components"]["schemas"]["ToolProbeReport"]["properties"]["outcome"]["enum"],
            json!(["supported", "unsupported", "inconclusive"])
        );
        for tool in crate::protocol::tool_definitions() {
            assert_ne!(tool.name, "runvil_probe_tools");
            assert!(
                tool.input_schema
                    .get("properties")
                    .and_then(|fields| fields.get("allow_charge"))
                    .is_none()
            );
        }
        assert!(agent_host::operation("probe-tools").is_none());
    }

    #[test]
    fn mcp_tools_extension_matches_host_operations_catalog() {
        let doc = openapi_document();
        let tools = doc["x-runvil-mcp-tools"]
            .as_array()
            .expect("x-runvil-mcp-tools array");
        let definitions = crate::protocol::tool_definitions();
        let catalog = operations();
        assert_eq!(tools.len(), catalog.len());
        assert_eq!(tools.len(), definitions.len());

        for ((tool, def), op) in tools.iter().zip(definitions).zip(catalog) {
            let def_json = serde_json::to_value(def).expect("canonical tool JSON");
            assert_eq!(tool["name"], op.tool_name());
            assert_eq!(tool["verb"], op.name);
            assert_eq!(tool["title"], op.title);
            assert_eq!(tool["description"], op.description);
            assert_eq!(tool["inputSchema"], op.input_schema(), "{}", op.name);
            assert_eq!(
                tool["outputSchema"], def_json["outputSchema"],
                "{}",
                op.name
            );
            assert_eq!(tool["outputSchema"]["type"], "object", "{}", op.name);
            assert_eq!(tool["annotations"], def_json["annotations"], "{}", op.name);
            assert_eq!(tool["annotations"]["readOnlyHint"], op.read_only);
            assert_eq!(tool["annotations"]["destructiveHint"], op.destructive);
            assert_eq!(tool["annotations"]["idempotentHint"], op.idempotent);
            assert_eq!(tool["annotations"]["openWorldHint"], op.open_world);
        }
    }

    #[test]
    fn health_and_shutdown_payloads_conform_to_component_schemas() {
        let doc = openapi_document();
        let schemas = &doc["components"]["schemas"];

        let health = health_payload("build-123", 42, 1, 7, 120, &ProtocolVersion::LATEST);
        assert_matches_object_schema(&health, &schemas["HealthResponse"]);

        let shutdown = shutdown_payload();
        assert_matches_object_schema(&shutdown, &schemas["ShutdownResponse"]);
    }

    #[test]
    fn component_refs_and_cached_bytes_are_consistent() {
        let doc = openapi_document();
        assert_eq!(
            doc["paths"]["/health"]["get"]["responses"]["200"]["content"]["application/json"]["schema"]
                ["$ref"],
            "#/components/schemas/HealthResponse"
        );
        assert_eq!(
            doc["paths"]["/runvil/v1/shutdown"]["post"]["responses"]["200"]["content"]["application/json"]
                ["schema"]["$ref"],
            "#/components/schemas/ShutdownResponse"
        );
        assert!(
            doc["components"]["responses"]["LoopbackForbidden"]["description"].is_string(),
            "missing LoopbackForbidden response"
        );
        for (path, item) in doc["paths"].as_object().expect("paths") {
            for (method, op) in item.as_object().expect("path item") {
                if path == ROUTE_PROBE_TOOLS && method == "post" {
                    let responses = &op["responses"];
                    assert!(responses.get("404").is_none());
                    for code in ["400", "403"] {
                        assert_eq!(
                            responses[code]["content"]["application/json"]["schema"]["$ref"],
                            GATEWAY_ERROR_REF,
                        );
                    }
                    let forbidden = responses["403"]["description"].as_str().unwrap();
                    assert!(
                        forbidden.contains("loopback")
                            && forbidden.contains("provider_rejected_key")
                    );
                    continue;
                }
                assert_eq!(
                    op["responses"]["403"]["$ref"], LOOPBACK_FORBIDDEN_REF,
                    "{method} {path} must declare 403 LoopbackForbidden"
                );
            }
        }
        for (path, method) in [
            (ROUTE_MODELS, "get"),
            (ROUTE_INFER, "post"),
            (ROUTE_PROBE_TOOLS, "post"),
            (ROUTE_SEARCH, "post"),
            (ROUTE_RELOAD, "post"),
            (ROUTE_SHUTDOWN, "post"),
        ] {
            assert_eq!(
                doc["paths"][path][method]["security"],
                json!([{"bearerAuth": []}]),
                "{method} {path} must require bearerAuth"
            );
        }
        let mcp_headers: BTreeSet<&str> = doc["paths"]["/mcp"]["post"]["parameters"]
            .as_array()
            .expect("mcp parameters")
            .iter()
            .map(|p| p["name"].as_str().expect("header name"))
            .collect();
        assert_eq!(
            mcp_headers,
            BTreeSet::from([
                "Mcp-Session-Id",
                "MCP-Protocol-Version",
                "Mcp-Method",
                "Mcp-Name",
            ])
        );
        assert_eq!(
            doc["components"]["securitySchemes"]["bearerAuth"],
            json!({"type": "http", "scheme": "bearer"})
        );

        let parsed: Value = serde_json::from_slice(&openapi_bytes()).expect("cached bytes JSON");
        assert_eq!(parsed, doc);
    }

    #[test]
    fn every_json_ref_in_openapi_document_resolves_cleanly() {
        let doc = openapi_document();
        let schemas = doc["components"]["schemas"]
            .as_object()
            .expect("components.schemas object");

        for required in [
            "HealthResponse",
            "ShutdownResponse",
            "InferWireRequest",
            "InferenceResponse",
            "InferWireEvent",
            "ModelsListResponse",
            "GatewayErrorResponse",
            "SearchRequest",
            "SearchResults",
        ] {
            assert!(
                schemas.get(required).is_some_and(Value::is_object),
                "missing schema `components.schemas.{required}`"
            );
        }

        let mut refs = Vec::new();
        collect_refs(&doc, &mut refs);
        assert!(
            !refs.is_empty(),
            "expected $ref pointers in OpenAPI document"
        );

        for reference in refs {
            assert!(
                reference.starts_with("#/"),
                "non-local $ref pointer `{reference}`"
            );
            assert!(
                !reference.starts_with("#/$defs/"),
                "unhoisted $defs pointer `{reference}`"
            );
            assert!(
                doc.pointer(&reference[1..]).is_some(),
                "dangling $ref pointer `{reference}`"
            );
        }
    }

    #[test]
    fn openapi_document_with_catalogs_emits_routes_auth_and_tool_schemas() {
        let public = CatalogSchema {
            slug: String::from("wg21"),
            requires_auth: false,
            tools: vec![json!({
                "name": "check_overloads",
                "title": "Check C++ overloads",
                "description": "Verify wording.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "declaration": { "type": "string" } },
                    "required": ["declaration"]
                },
                "annotations": { "readOnlyHint": true }
            })],
        };
        let secret = CatalogSchema {
            slug: String::from("internal_checks"),
            requires_auth: true,
            tools: vec![json!({
                "name": "audit",
                "description": "Run internal audit.",
                "inputSchema": { "type": "object", "properties": {} }
            })],
        };

        let doc = openapi_document_with_catalogs(&[public, secret]);
        assert!(doc["paths"]["/mcp/wg21"]["post"].is_object());
        assert!(doc["paths"]["/mcp/wg21"]["get"].is_object());
        assert!(doc["paths"]["/mcp/wg21"]["delete"].is_object());
        assert!(doc["paths"]["/mcp/wg21"]["post"].get("security").is_none());
        assert!(
            doc["paths"]["/mcp/wg21"]["post"]["responses"]
                .get("401")
                .is_none()
        );

        for method in ["post", "get", "delete"] {
            assert_eq!(
                doc["paths"]["/mcp/wg21"][method]["responses"]["403"]["$ref"],
                LOOPBACK_FORBIDDEN_REF
            );
            assert_eq!(
                doc["paths"]["/mcp/internal_checks"][method]["security"],
                json!([{"bearerAuth": []}])
            );
            assert!(
                doc["paths"]["/mcp/internal_checks"][method]["responses"]["401"]["description"]
                    .is_string()
            );
            assert_eq!(
                doc["paths"]["/mcp/internal_checks"][method]["responses"]["403"]["$ref"],
                LOOPBACK_FORBIDDEN_REF
            );
        }

        let catalogs = &doc["x-runvil-mcp-catalogs"];
        assert_eq!(catalogs["wg21"]["path"], "/mcp/wg21");
        assert_eq!(catalogs["wg21"]["authenticated"], false);
        assert_eq!(catalogs["wg21"]["tools"][0]["name"], "check_overloads");
        assert_eq!(
            catalogs["wg21"]["tools"][0]["annotations"]["readOnlyHint"],
            true
        );
        assert_eq!(catalogs["internal_checks"]["path"], "/mcp/internal_checks");
        assert_eq!(catalogs["internal_checks"]["authenticated"], true);
        assert_eq!(catalogs["internal_checks"]["tools"][0]["name"], "audit");

        let mut refs = Vec::new();
        collect_refs(&doc, &mut refs);
        for reference in refs {
            assert!(
                reference.starts_with("#/") && doc.pointer(&reference[1..]).is_some(),
                "dangling $ref pointer `{reference}`"
            );
        }
    }

    #[test]
    fn model_controls_allow_missing_null_or_boolean_image_tool_support() {
        let doc = openapi_document();
        let controls = &doc["components"]["schemas"]["ModelControls"];
        let name = "tools_with_image_input";
        assert_eq!(
            controls["properties"][name]["type"],
            json!(["boolean", "null"])
        );
        assert!(
            controls["required"]
                .as_array()
                .is_none_or(|names| !names.contains(&json!(name)))
        );
    }

    #[test]
    fn model_selection_role_models_schema_uses_lowercase_role_pattern() {
        let doc = openapi_document();
        let schemas = &doc["components"]["schemas"];
        let role_models = &schemas["ModelSelection"]["properties"]["role_models"];
        assert_eq!(role_models["type"], "object", "{role_models}");
        assert_eq!(role_models["additionalProperties"], false, "{role_models}");
        assert_eq!(
            role_models["patternProperties"]["^[a-z][a-z0-9_-]{0,63}$"]["$ref"],
            "#/components/schemas/ModelId",
            "{role_models}"
        );
        assert!(
            role_models.get("properties").is_none(),
            "role_models must not hardcode fixed role properties: {role_models}"
        );
        let lists = &schemas["ModelSelection"]["properties"]["role_lists"];
        let members = &lists["patternProperties"]["^[a-z][a-z0-9_-]{0,63}$"];
        assert_eq!(members["type"], "array", "{lists}");
        assert_eq!(
            members["items"]["$ref"],
            "#/components/schemas/ModelRoleMember"
        );
        let role_options = &schemas["ModelSelection"]["properties"]["role_options"];
        assert_eq!(role_options["type"], "object", "{role_options}");
        assert_eq!(
            role_options["patternProperties"]["^[a-z][a-z0-9_-]{0,63}$"]["$ref"],
            "#/components/schemas/ModelBindingOptions",
            "{role_options}"
        );
        let mcp_tools = doc["x-runvil-mcp-tools"].as_array().expect("mcp tools");
        for name in ["runvil_run", "runvil_replay"] {
            let tool = mcp_tools.iter().find(|t| t["name"] == name).unwrap();
            let roles = &tool["inputSchema"]["properties"]["roles"];
            let member = json!({"type":["string","object"]});
            assert_eq!(roles["properties"]["default"], member);
            assert_eq!(
                roles["additionalProperties"],
                json!({
                    "type":["string","object","array"], "items":member
                })
            );
        }
        assert!(
            mcp_tools.iter().any(|t| t["name"] == "runvil_describe"),
            "OpenAPI x-runvil-mcp-tools must include runvil_describe"
        );
    }
}
