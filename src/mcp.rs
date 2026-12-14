//! A Model Context Protocol client: Streamable HTTP (remote servers, HTTPS included) and stdio
//! (a local command). Just enough of the protocol for tools: initialize, tools/list, tools/call.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

const PROTOCOL_VERSION: &str = "2025-06-18";
const CALL_TIMEOUT: Duration = Duration::from_secs(180);

/// How to reach a server.
#[derive(Clone, Debug, PartialEq)]
pub enum Transport {
    Http {
        url: String,
        headers: Vec<(String, String)>,
    },
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
}

/// A configured server: its name (prefixes its tools), transport, and an optional allow-list.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerConfig {
    pub name: String,
    pub transport: Transport,
    /// Only these tool names, if non-empty
    pub allow: Vec<String>,
}

/// A tool a server offers.
#[derive(Clone, Debug)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// What a tool call returned: text for the model, and any images it produced.
#[derive(Debug, Default)]
pub struct ToolOutput {
    pub text: String,
    pub images: Vec<(String, Vec<u8>)>,
    pub is_error: bool,
}

enum Conn {
    Http {
        agent: ureq::Agent,
        session: Option<String>,
    },
    Stdio {
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
    },
}

pub struct Server {
    pub config: ServerConfig,
    pub tools: Vec<ToolSpec>,
    pub instructions: Option<String>,
    conn: Mutex<Conn>,
    next_id: Mutex<u64>,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Ok(Conn::Stdio { child, .. }) = self.conn.get_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// HTTPS agents by timeout. Clones share pooled connections, so repeated model, recognition
/// and speech requests don't each pay for another TCP/TLS handshake.
pub fn http_agent(timeout: Duration) -> ureq::Agent {
    static AGENTS: Mutex<Option<HashMap<Duration, ureq::Agent>>> = Mutex::new(None);
    let mut guard = AGENTS.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .get_or_insert_with(HashMap::new)
        .entry(timeout)
        .or_insert_with(|| {
            ureq::Agent::config_builder()
                .timeout_global(Some(timeout))
                .http_status_as_error(false)
                .build()
                .new_agent()
        })
        .clone()
}

impl Server {
    /// Connect, initialize and list tools.
    pub fn connect(config: ServerConfig) -> Result<Server, String> {
        let conn = match &config.transport {
            Transport::Http { .. } => Conn::Http {
                agent: http_agent(CALL_TIMEOUT),
                session: None,
            },
            Transport::Stdio { command, args, env } => {
                let mut child = Command::new(command)
                    .args(args)
                    .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    // A server's own logging could carry message content: not into our journal
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| format!("start {}: {}", command, e))?;
                let stdin = child.stdin.take().ok_or("no stdin")?;
                let stdout = BufReader::new(child.stdout.take().ok_or("no stdout")?);
                Conn::Stdio {
                    child,
                    stdin,
                    stdout,
                }
            }
        };
        let mut server = Server {
            config,
            tools: Vec::new(),
            instructions: None,
            conn: Mutex::new(conn),
            next_id: Mutex::new(1),
        };
        let init = server.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "signal-bot-crawly", "version": env!("CARGO_PKG_VERSION")},
            }),
        )?;
        server.instructions = init["instructions"].as_str().map(str::to_string);
        server.notify("notifications/initialized")?;
        server.tools = server.list_tools()?;
        Ok(server)
    }

    fn list_tools(&self) -> Result<Vec<ToolSpec>, String> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let res = self.request("tools/list", params)?;
            for t in res["tools"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                let Some(name) = t["name"].as_str() else {
                    continue;
                };
                if !self.config.allow.is_empty() && !self.config.allow.iter().any(|a| a == name) {
                    continue;
                }
                let schema = match &t["inputSchema"] {
                    Value::Object(_) => t["inputSchema"].clone(),
                    _ => json!({"type": "object", "properties": {}}),
                };
                tools.push(ToolSpec {
                    name: name.to_string(),
                    description: t["description"].as_str().unwrap_or("").to_string(),
                    input_schema: schema,
                });
            }
            cursor = res["nextCursor"].as_str().map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }

    /// Call a tool. Errors the tool reports come back as `is_error`, not `Err`.
    pub fn call(&self, tool: &str, arguments: Value) -> Result<ToolOutput, String> {
        let res = self.request("tools/call", json!({"name": tool, "arguments": arguments}))?;
        Ok(parse_tool_result(&res))
    }

    fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = {
            let mut n = self.next_id.lock().unwrap_or_else(|e| e.into_inner());
            *n += 1;
            *n
        };
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let reply = self.exchange(&msg, Some(id))?;
        let reply = reply.ok_or_else(|| format!("{}: no response", method))?;
        if let Some(err) = reply.get("error") {
            return Err(format!(
                "{}: {}",
                method,
                err["message"].as_str().unwrap_or("error")
            ));
        }
        Ok(reply["result"].clone())
    }

    fn notify(&self, method: &str) -> Result<(), String> {
        let msg = json!({"jsonrpc": "2.0", "method": method});
        self.exchange(&msg, None).map(|_| ())
    }

    /// Send one message; for a request (`id`), wait for its response.
    fn exchange(&self, msg: &Value, id: Option<u64>) -> Result<Option<Value>, String> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *conn {
            Conn::Http { agent, session } => {
                let Transport::Http { url, headers } = &self.config.transport else {
                    unreachable!()
                };
                let mut req = agent
                    .post(url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json, text/event-stream")
                    .header("MCP-Protocol-Version", PROTOCOL_VERSION);
                for (k, v) in headers {
                    req = req.header(k, v);
                }
                if let Some(s) = session.as_deref() {
                    req = req.header("Mcp-Session-Id", s);
                }
                let mut resp = req
                    .send(msg.to_string())
                    .map_err(|e| format!("{}: {}", self.config.name, e))?;
                let status = resp.status().as_u16();
                if let Some(s) = resp.headers().get("mcp-session-id") {
                    *session = s.to_str().ok().map(str::to_string);
                }
                if status == 404 && session.is_some() {
                    *session = None;
                    return Err(format!("{}: session expired", self.config.name));
                }
                if !(200..300).contains(&status) {
                    return Err(format!("{}: HTTP {}", self.config.name, status));
                }
                let Some(id) = id else {
                    return Ok(None);
                };
                let is_sse = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.starts_with("text/event-stream"));
                let mut body = String::new();
                resp.body_mut()
                    .with_config()
                    .limit(64 * 1024 * 1024)
                    .reader()
                    .read_to_string(&mut body)
                    .map_err(|e| format!("{}: {}", self.config.name, e))?;
                if is_sse {
                    Ok(find_in_sse(&body, id))
                } else {
                    serde_json::from_str(&body)
                        .map(Some)
                        .map_err(|e| format!("{}: invalid response ({})", self.config.name, e))
                }
            }
            Conn::Stdio { stdin, stdout, .. } => {
                writeln!(stdin, "{}", msg).map_err(|e| e.to_string())?;
                stdin.flush().map_err(|e| e.to_string())?;
                let Some(id) = id else {
                    return Ok(None);
                };
                let mut line = String::new();
                loop {
                    line.clear();
                    if stdout.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
                        return Err(format!("{}: the server exited", self.config.name));
                    }
                    let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
                        continue;
                    };
                    if v["id"].as_u64() == Some(id) {
                        return Ok(Some(v));
                    }
                }
            }
        }
    }
}

/// The JSON-RPC response with `id` among the `data:` lines of a server-sent event stream.
fn find_in_sse(body: &str, id: u64) -> Option<Value> {
    let mut data = String::new();
    let mut found = None;
    for line in body.lines().chain(std::iter::once("")) {
        if let Some(rest) = line.strip_prefix("data:") {
            data.push_str(rest.trim_start());
        } else if line.is_empty() && !data.is_empty() {
            if let Ok(v) = serde_json::from_str::<Value>(&data) {
                if v["id"].as_u64() == Some(id) {
                    found = Some(v);
                }
            }
            data.clear();
        }
    }
    found
}

/// Text and images from a `tools/call` result.
pub fn parse_tool_result(res: &Value) -> ToolOutput {
    use base64::prelude::*;
    let mut out = ToolOutput {
        is_error: res["isError"].as_bool().unwrap_or(false),
        ..Default::default()
    };
    let mut texts = Vec::new();
    for (i, item) in res["content"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        match item["type"].as_str() {
            Some("text") => texts.push(item["text"].as_str().unwrap_or("").to_string()),
            Some("image") => {
                if let Some(bytes) = item["data"]
                    .as_str()
                    .and_then(|d| BASE64_STANDARD.decode(d).ok())
                {
                    let ext = item["mimeType"]
                        .as_str()
                        .and_then(|m| m.strip_prefix("image/"))
                        .unwrap_or("png");
                    out.images.push((format!("image-{}.{}", i + 1, ext), bytes));
                    texts.push("[image attached to the chat]".to_string());
                }
            }
            Some("resource") => {
                if let Some(t) = item["resource"]["text"].as_str() {
                    texts.push(t.to_string());
                }
            }
            Some("resource_link") => {
                texts.push(item["uri"].as_str().unwrap_or("").to_string());
            }
            _ => {}
        }
    }
    if texts.is_empty() && !res["structuredContent"].is_null() {
        texts.push(res["structuredContent"].to_string());
    }
    out.text = texts.join("\n");
    out
}

/// Servers from the standard `{"mcpServers": {...}}` config (as in Claude Desktop, Cursor and
/// most MCP READMEs): `{"command", "args", "env"}` for stdio, `{"url", "headers"}` for HTTP.
/// `${VAR}` in any string is replaced by that environment variable, so secrets can stay out of
/// the file.
pub fn parse_config_file(text: &str) -> Result<Vec<ServerConfig>, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("MCP config: {}", e))?;
    let servers = v
        .get("mcpServers")
        .or_else(|| v.get("servers"))
        .and_then(Value::as_object)
        .ok_or("MCP config: no \"mcpServers\" object")?;
    let mut out = Vec::new();
    for (name, s) in servers {
        if s["disabled"].as_bool() == Some(true) || s["enabled"].as_bool() == Some(false) {
            continue;
        }
        let pairs = |v: &Value| -> Vec<(String, String)> {
            v.as_object()
                .map(|o| {
                    o.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), expand_env(s))))
                        .collect()
                })
                .unwrap_or_default()
        };
        let transport = if let Some(url) = s["url"].as_str().or(s["serverUrl"].as_str()) {
            Transport::Http {
                url: expand_env(url),
                headers: pairs(&s["headers"]),
            }
        } else if let Some(command) = s["command"].as_str() {
            Transport::Stdio {
                command: expand_env(command),
                args: s["args"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).map(expand_env).collect())
                    .unwrap_or_default(),
                env: pairs(&s["env"]),
            }
        } else {
            return Err(format!(
                "MCP config: server '{}' has no url or command",
                name
            ));
        };
        let allow = s["allowedTools"]
            .as_array()
            .or(s["tools"].as_array())
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        out.push(ServerConfig {
            name: name.clone(),
            transport,
            allow,
        });
    }
    Ok(out)
}

/// MCP servers added in Open WebUI (Admin Settings → External Tools), from its
/// `tool_server.connections`. Only enabled MCP connections with bearer or no auth: OAuth needs
/// a person signing in, which a bot can't do.
pub fn parse_openwebui_connections(v: &Value) -> (Vec<ServerConfig>, Vec<String>) {
    let mut servers = Vec::new();
    let mut skipped = Vec::new();
    for c in v["TOOL_SERVER_CONNECTIONS"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        if c["type"].as_str() != Some("mcp") || c["config"]["enable"].as_bool() != Some(true) {
            continue;
        }
        let name = c["info"]["id"]
            .as_str()
            .or(c["info"]["name"].as_str())
            .unwrap_or("mcp")
            .to_string();
        let Some(url) = c["url"].as_str().filter(|u| !u.is_empty()) else {
            continue;
        };
        let mut headers: Vec<(String, String)> = Vec::new();
        let custom = match &c["headers"] {
            Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
            other => other.clone(),
        };
        if let Some(o) = custom.as_object() {
            headers.extend(
                o.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string()))),
            );
        }
        match c["auth_type"].as_str().unwrap_or("bearer") {
            "bearer" => {
                let key = c["key"].as_str().unwrap_or("").trim();
                if !key.is_empty() {
                    headers.push(("Authorization".to_string(), format!("Bearer {}", key)));
                }
            }
            "none" | "" => {}
            other => {
                skipped.push(format!(
                    "{} (auth '{}' needs a person to sign in)",
                    name, other
                ));
                continue;
            }
        }
        let allow = match &c["config"]["function_name_filter_list"] {
            Value::String(s) => s
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            Value::Array(a) => a
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        };
        servers.push(ServerConfig {
            name,
            transport: Transport::Http {
                url: url.to_string(),
                headers,
            },
            allow,
        });
    }
    (servers, skipped)
}

fn expand_env(s: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap());
    let vars: HashMap<String, String> = std::env::vars().collect();
    re.replace_all(s, |c: &regex::Captures| {
        vars.get(&c[1]).cloned().unwrap_or_default()
    })
    .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_file_standard_format() {
        std::env::set_var("CRAWLY_TEST_KEY", "sekret");
        let servers = parse_config_file(
            r#"{"mcpServers": {
                "open-uncensored": {"url": "https://openuncensored.com/mcp",
                                    "headers": {"Authorization": "Bearer ${CRAWLY_TEST_KEY}"}},
                "fs": {"command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "/srv"],
                       "env": {"A": "b"}, "allowedTools": ["read_file"]},
                "off": {"command": "x", "disabled": true}
            }}"#,
        )
        .unwrap();
        assert_eq!(servers.len(), 2);
        let ou = servers
            .iter()
            .find(|s| s.name == "open-uncensored")
            .unwrap();
        assert_eq!(
            ou.transport,
            Transport::Http {
                url: "https://openuncensored.com/mcp".into(),
                headers: vec![("Authorization".into(), "Bearer sekret".into())]
            }
        );
        let fs = servers.iter().find(|s| s.name == "fs").unwrap();
        assert!(
            matches!(&fs.transport, Transport::Stdio { command, args, .. } if command == "npx" && args.len() == 3)
        );
        assert_eq!(fs.allow, vec!["read_file"]);
    }

    #[test]
    fn test_openwebui_connections() {
        let v = json!({"TOOL_SERVER_CONNECTIONS": [
            {"type": "mcp", "url": "https://a.example/mcp", "auth_type": "bearer", "key": "k1",
             "config": {"enable": true, "function_name_filter_list": "chat, generate_image"},
             "info": {"id": "ou", "name": "OpenUncensored"}},
            {"type": "mcp", "url": "https://b.example/mcp", "auth_type": "oauth_2.1",
             "config": {"enable": true}, "info": {"id": "oauthy"}},
            {"type": "mcp", "url": "https://c.example/mcp", "config": {"enable": false}, "info": {"id": "off"}},
            {"type": "openapi", "url": "https://d.example", "config": {"enable": true}, "info": {"id": "api"}}
        ]});
        let (servers, skipped) = parse_openwebui_connections(&v);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "ou");
        assert_eq!(servers[0].allow, vec!["chat", "generate_image"]);
        assert!(
            matches!(&servers[0].transport, Transport::Http { headers, .. }
            if headers == &vec![("Authorization".to_string(), "Bearer k1".to_string())])
        );
        assert_eq!(skipped.len(), 1);
    }

    #[test]
    fn test_sse_response_and_tool_result() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n\
                    event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"content\":[\
                    {\"type\":\"text\",\"text\":\"done\"},{\"type\":\"image\",\"mimeType\":\"image/jpeg\",\"data\":\"aGk=\"}]}}\n\n";
        let v = find_in_sse(body, 7).unwrap();
        let out = parse_tool_result(&v["result"]);
        assert_eq!(out.text, "done\n[image attached to the chat]");
        assert_eq!(
            out.images,
            vec![("image-2.jpeg".to_string(), b"hi".to_vec())]
        );
        assert!(!out.is_error);
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// `cargo test --bin signal-bot-crawly -- --ignored mcp_live`: needs the internet.
    #[test]
    #[ignore]
    fn mcp_live_openuncensored() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let server = Server::connect(ServerConfig {
            name: "ou".into(),
            transport: Transport::Http {
                url: "https://openuncensored.com/mcp".into(),
                headers: vec![],
            },
            allow: vec![],
        })
        .unwrap();
        assert!(server.tools.iter().any(|t| t.name == "generate_image"));
        let out = server.call("list_models", json!({})).unwrap();
        assert!(
            !out.is_error && out.text.contains("uncensored"),
            "{}",
            out.text
        );
    }
}
