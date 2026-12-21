//! MCP client integration: connects to configured MCP servers (stdio
//! processes on the worker, or streamable HTTP) and exposes their tools as
//! carbon6 tools named `mcp__<server>__<tool>`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use c6_llm::ToolSpec;
use c6_tools::{Concurrency, Tool, ToolCtx, ToolOutput};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ContentBlock};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const CALL_TIMEOUT: Duration = Duration::from_secs(600);

/// A configured server, as stored on the head.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ServerConfig {
    pub name: String,
    #[serde(flatten)]
    pub transport: Transport,
    /// Labels a session must all have for the server to start in it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub applies_to: Vec<String>,
}

impl ServerConfig {
    /// The config with `${NAME}` replaced by the secrets' values (in the
    /// command, arguments, environment, URL and bearer token). Err with the
    /// names of secrets it needs that are not given.
    pub fn with_secrets(&self, secrets: &[(String, String)]) -> Result<ServerConfig, Vec<String>> {
        let mut missing = Vec::new();
        let mut sub = |s: &str| -> String {
            let mut out = String::new();
            let mut rest = s;
            while let Some(i) = rest.find("${") {
                out.push_str(&rest[..i]);
                let after = &rest[i + 2..];
                match after.find('}') {
                    Some(j) => {
                        let name = &after[..j];
                        match secrets.iter().find(|(n, _)| n == name) {
                            Some((_, v)) => out.push_str(v),
                            None => {
                                if !missing.contains(&name.to_owned()) {
                                    missing.push(name.to_owned());
                                }
                            }
                        }
                        rest = &after[j + 1..];
                    }
                    None => {
                        out.push_str(&rest[i..]);
                        rest = "";
                    }
                }
            }
            out.push_str(rest);
            out
        };
        let transport = match &self.transport {
            Transport::Stdio { command, args, env } => Transport::Stdio {
                command: sub(command),
                args: args.iter().map(|a| sub(a)).collect(),
                env: env.iter().map(|(k, v)| (k.clone(), sub(v))).collect(),
            },
            Transport::Http { url, bearer } => Transport::Http { url: sub(url), bearer: bearer.as_deref().map(&mut sub) },
        };
        if missing.is_empty() { Ok(ServerConfig { transport, ..self.clone() }) } else { Err(missing) }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum Transport {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: HashMap<String, String>,
    },
    Http {
        url: String,
        /// Sent as `Authorization: Bearer …` (usually `${SOME_SECRET}`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bearer: Option<String>,
    },
}

type Client = RunningService<RoleClient, ()>;

/// Connected servers for one session.
pub struct McpSet {
    clients: Vec<(String, Arc<Client>)>,
}

impl McpSet {
    /// Connects to every server; failures are logged and skipped so one bad
    /// server does not take down the session.
    pub async fn connect(servers: &[ServerConfig], cwd: &std::path::Path) -> (Self, Vec<String>) {
        let mut clients = Vec::new();
        let mut errors = Vec::new();
        for s in servers {
            match tokio::time::timeout(CONNECT_TIMEOUT, connect_one(s, cwd)).await {
                Ok(Ok(c)) => {
                    info!(server = %s.name, "MCP server connected");
                    clients.push((s.name.clone(), Arc::new(c)));
                }
                Ok(Err(e)) => errors.push(format!("{}: {e:#}", s.name)),
                Err(_) => errors.push(format!("{}: timed out connecting", s.name)),
            }
        }
        for e in &errors {
            warn!("MCP server unavailable: {e}");
        }
        (Self { clients }, errors)
    }

    /// The servers' tools, sorted for a stable prompt prefix.
    pub async fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let mut out: Vec<Arc<dyn Tool>> = Vec::new();
        for (server, client) in &self.clients {
            match client.list_all_tools().await {
                Ok(tools) => {
                    for t in tools {
                        let name = format!("mcp__{}__{}", sanitize(server), sanitize(&t.name));
                        let (parameters, wrapped) = normalize_schema(Value::Object((*t.input_schema).clone()));
                        if wrapped {
                            warn!(tool = %name, "wrapped incompatible MCP input schema under arguments");
                        } else if !t.input_schema.contains_key("type") {
                            warn!(tool = %name, "added missing object type to MCP input schema");
                        }
                        let spec = ToolSpec { name, description: t.description.map(|d| d.into_owned()).unwrap_or_default(), parameters };
                        let read_only = t.annotations.as_ref().and_then(|a| a.read_only_hint).unwrap_or(false);
                        out.push(Arc::new(McpTool { spec, wrapped, remote_name: t.name.into_owned(), client: client.clone(), read_only }));
                    }
                }
                Err(e) => warn!(%server, "listing MCP tools failed: {e}"),
            }
        }
        out.sort_by(|a, b| a.spec().name.cmp(&b.spec().name));
        out
    }
}

async fn connect_one(s: &ServerConfig, cwd: &std::path::Path) -> anyhow::Result<Client> {
    match &s.transport {
        Transport::Stdio { command, args, env } => {
            if command.trim().is_empty() {
                bail!("empty command");
            }
            let mut cmd = c6_tools::process::session_command(command);
            cmd.args(args).envs(env).current_dir(cwd);
            let transport = TokioChildProcess::new(cmd).with_context(|| format!("starting {command}"))?;
            Ok(().serve(transport).await.context("MCP handshake")?)
        }
        Transport::Http { url, bearer } => {
            c6_llm::install_crypto_provider();
            let mut config = rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(url.clone());
            if let Some(b) = bearer {
                config = config.auth_header(b.clone());
            }
            let transport = StreamableHttpClientTransport::from_config(config);
            Ok(().serve(transport).await.context("MCP handshake")?)
        }
    }
}

/// Tool names must be `[A-Za-z0-9_-]` for model APIs.
fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}

// Keep variant constraints intact, but off the root for Anthropic. MCP
// arguments are objects even when a server omits the explicit type.
fn normalize_schema(mut schema: Value) -> (Value, bool) {
    if schema.get("type").is_none() {
        schema["type"] = json!("object");
    }
    if schema["type"] == "object" && ["oneOf", "anyOf", "allOf"].iter().all(|key| schema.get(*key).is_none()) {
        return (schema, false);
    }
    let mut outer = json!({"type":"object", "required":["arguments"], "additionalProperties":false});
    // Local references such as #/$defs/Filter still resolve from the root.
    for key in ["$defs", "definitions"] {
        if let Some(defs) = schema.as_object_mut().and_then(|m| m.remove(key)) {
            outer[key] = defs;
        }
    }
    outer["properties"] = json!({"arguments":schema});
    (outer, true)
}

fn remote_input(mut input: Value, wrapped: bool) -> Value {
    if wrapped { input["arguments"].take() } else { input }
}

struct McpTool {
    wrapped: bool,
    spec: ToolSpec,
    remote_name: String,
    client: Arc<Client>,
    read_only: bool,
}

#[async_trait]
impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn concurrency(&self) -> Concurrency {
        if self.read_only { Concurrency::Shared } else { Concurrency::Exclusive }
    }

    async fn call(&self, ctx: &ToolCtx, input: Value) -> ToolOutput {
        let mut params = CallToolRequestParams::new(self.remote_name.clone());
        if self.wrapped && !input["arguments"].is_object() {
            return ToolOutput::err("arguments must be a JSON object");
        }
        params.arguments = match remote_input(input, self.wrapped) {
            Value::Object(m) => Some(m),
            Value::Null => None,
            _ => return ToolOutput::err("input must be a JSON object"),
        };
        let result = tokio::select! {
            _ = ctx.cancel.cancelled() => return ToolOutput::err("interrupted"),
            r = tokio::time::timeout(CALL_TIMEOUT, self.client.call_tool(params)) => r,
        };
        match result {
            Err(_) => ToolOutput::err("MCP tool call timed out"),
            Ok(Err(e)) => ToolOutput::err(format!("MCP error: {e}")),
            Ok(Ok(r)) => {
                let mut parts: Vec<String> = r
                    .content
                    .iter()
                    .map(|c| match c {
                        ContentBlock::Text(t) => t.text.clone(),
                        ContentBlock::Image(i) => format!("[image: {}]", i.mime_type),
                        ContentBlock::Resource(r) => format!("[resource: {}]", serde_json::to_string(&r.resource).unwrap_or_default()),
                        ContentBlock::ResourceLink(l) => format!("[resource link: {}]", l.uri),
                        ContentBlock::Audio(_) => "[audio]".to_owned(),
                        _ => "[unsupported content]".to_owned(),
                    })
                    .collect();
                if parts.is_empty()
                    && let Some(s) = &r.structured_content
                {
                    parts.push(s.to_string());
                }
                ToolOutput::limited(parts.join("\n"), r.is_error.unwrap_or(false))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incompatible_roots_round_trip_without_changing_remote_arguments() {
        for key in ["oneOf", "anyOf", "allOf"] {
            let mut schema = json!({"$defs":{"item":{"type":"object"}}});
            schema[key] = json!([{"$ref":"#/$defs/item"}]);
            let (root, wrapped) = normalize_schema(schema.clone());
            assert!(wrapped);
            assert_eq!(root["type"], "object");
            assert!(root.get(key).is_none());
            assert_eq!(root["$defs"], schema["$defs"]);
            assert_eq!(root["properties"]["arguments"][key], schema[key]);
            assert_eq!(remote_input(json!({"arguments":{"a":1}}), wrapped), json!({"a":1}));
        }
        let schema = json!({"type":"object","properties":{"arguments":{"anyOf":[{"type":"string"}]}}});
        assert_eq!(normalize_schema(schema.clone()), (schema, false));
        let input = json!({"arguments":"hello"});
        assert_eq!(remote_input(input.clone(), false), input);
        assert_eq!(normalize_schema(json!({})), (json!({"type":"object"}), false));
    }

    #[test]
    fn secrets_fill_in_configs() {
        let cfg: ServerConfig = serde_json::from_str(
            r#"{"name":"gh","transport":"stdio","command":"npx","args":["-y","x","${DB}"],"env":{"TOKEN":"${GH_TOKEN}","PLAIN":"v"}}"#,
        )
        .unwrap();
        let secrets = vec![("GH_TOKEN".to_owned(), "t0k".to_owned()), ("DB".to_owned(), "postgres://x".to_owned())];
        let Transport::Stdio { args, env, .. } = cfg.with_secrets(&secrets).unwrap().transport else { panic!() };
        assert_eq!(args, ["-y", "x", "postgres://x"]);
        assert_eq!((env["TOKEN"].as_str(), env["PLAIN"].as_str()), ("t0k", "v"));
        assert_eq!(cfg.with_secrets(&[]).unwrap_err(), ["DB", "GH_TOKEN"]);
        let http: ServerConfig =
            serde_json::from_str(r#"{"name":"h","transport":"http","url":"https://x/mcp","bearer":"${K}","applies_to":["ops"]}"#).unwrap();
        assert_eq!(http.applies_to, ["ops"]);
        let Transport::Http { bearer, .. } = http.with_secrets(&[("K".into(), "kv".into())]).unwrap().transport else { panic!() };
        assert_eq!(bearer.as_deref(), Some("kv"));
    }
}
