//! OpenAPI 3.1.0 and MCP tool schema generator for the loopback daemon.

use std::sync::LazyLock;

use agent_host::operations;
use agent_service::DEFAULT_PORT;
use bytes::Bytes;
use rmcp::model::ProtocolVersion;
use serde_json::{Map, Value, json};

pub(crate) const ROUTE_HEALTH: &str = "/health";
pub(crate) const ROUTE_OPENAPI: &str = "/openapi.json";
pub(crate) const ROUTE_MCP: &str = "/mcp";
pub(crate) const ROUTE_MCP_SLASH: &str = "/mcp/";
pub(crate) const ROUTE_INTERNAL_SHUTDOWN: &str = "/internal/shutdown";

const HEALTH_STATUS_OK: &str = "ok";
const SHUTDOWN_STATUS: &str = "shutting_down";

/// Every HTTP route dispatched by `server::handle_http`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HttpRoute {
    Health,
    OpenApi,
    Mcp,
    InternalShutdown,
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
        route: HttpRoute::InternalShutdown,
        path: ROUTE_INTERNAL_SHUTDOWN,
        methods: &["post"],
    },
];

static OPENAPI_BYTES: LazyLock<Bytes> =
    LazyLock::new(|| Bytes::from(openapi_document().to_string()));

/// Builds the OpenAPI 3.1.0 schema document for `runvil serve`.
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
/// ```
#[must_use]
pub fn openapi_document() -> Value {
    json!({
        "openapi": "3.1.0",
        "jsonSchemaDialect": "https://spec.openapis.org/oas/3.1/dialect/base",
        "info": {
            "title": "Runvil Agent API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Loopback HTTP and Streamable HTTP MCP API served by `runvil serve`."
        },
        "servers": [
            {
                "url": format!("http://127.0.0.1:{DEFAULT_PORT}"),
                "description": "Default local Runvil daemon"
            }
        ],
        "paths": paths_object(),
        "components": components_object(),
        "x-runvil-mcp-tools": mcp_tools_array(),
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

pub(crate) fn shutdown_payload() -> Value {
    json!({
        "status": SHUTDOWN_STATUS,
    })
}

fn paths_object() -> Value {
    let mut paths = Map::new();
    for spec in HTTP_ROUTES {
        paths.insert(spec.path.into(), path_item(spec.route));
    }
    Value::Object(paths)
}

fn path_item(route: HttpRoute) -> Value {
    match route {
        HttpRoute::Health => health_path_item(),
        HttpRoute::OpenApi => openapi_path_item(),
        HttpRoute::Mcp => mcp_path_item(),
        HttpRoute::InternalShutdown => shutdown_path_item(),
    }
}

const LOOPBACK_FORBIDDEN_REF: &str = "#/components/responses/LoopbackForbidden";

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

fn shutdown_path_item() -> Value {
    json!({
        "post": {
            "operationId": "postInternalShutdown",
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
                    "description": "When present, reject shutdown with 409 Conflict if any jobs are active.",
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
                    "description": "Daemon has active jobs and X-Runvil-If-Idle was set."
                }
            }
        }
    })
}

fn components_object() -> Value {
    json!({
        "schemas": {
            "HealthResponse": health_response_schema(),
            "ShutdownResponse": shutdown_response_schema(),
        },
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
            crate::server::match_route(&http::Method::GET, ROUTE_INTERNAL_SHUTDOWN),
            None
        );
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
            doc["paths"]["/internal/shutdown"]["post"]["responses"]["200"]["content"]["application/json"]
                ["schema"]["$ref"],
            "#/components/schemas/ShutdownResponse"
        );
        assert!(
            doc["components"]["responses"]["LoopbackForbidden"]["description"].is_string(),
            "missing LoopbackForbidden response"
        );
        for (path, item) in doc["paths"].as_object().expect("paths") {
            for (method, op) in item.as_object().expect("path item") {
                assert_eq!(
                    op["responses"]["403"]["$ref"], LOOPBACK_FORBIDDEN_REF,
                    "{method} {path} must declare 403 LoopbackForbidden"
                );
            }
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
        assert_eq!(
            doc["paths"]["/internal/shutdown"]["post"]["security"],
            json!([{"bearerAuth": []}])
        );

        let parsed: Value = serde_json::from_slice(&openapi_bytes()).expect("cached bytes JSON");
        assert_eq!(parsed, doc);
    }
}
