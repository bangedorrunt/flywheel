//! Minimal MCP-over-Streamable-HTTP client (protocol 2026-07-28, stateless).
//!
//! Used by the toron remote mail facade (ADR-0003 V1, bd-euav single-backend):
//! flywheel POSTs JSON-RPC to the toron daemon's `/mcp` endpoint and drives
//! its tool surface. No rmcp dep — the wire contract below was
//! verified byte-for-byte against the live daemon on 2026-08-06.
//!
//! Wire contract (2026-07-28 stateless, SEP-2567):
//! - every POST carries `MCP-Protocol-Version: 2026-07-28`;
//! - the request body carries `_meta` INSIDE `params` (SEP-1319/SEP-2575
//!   RequestMetaObject) with the namespaced keys
//!   `io.modelcontextprotocol/{protocolVersion,clientCapabilities,clientInfo}`;
//! - `tools/call` additionally requires the SEP-2243 standard headers
//!   `Mcp-Method: tools/call` and `Mcp-Name: <tool>`;
//! - the tool's structured JSON rides in `result.content[0].text` (toron
//!   emits a text ContentBlock, not `structuredContent`); `result.isError`
//!   carries tool-level failures.
//!
//! Lazy by construction: `McpClient::new` builds the endpoint string only and
//! never dials; the `initialize` handshake runs once on first `call_tool`.
//!
//! governed-by: ADR-0003

use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

/// Protocol version spoken by the client (toron's rmcp server prefers it).
const PROTOCOL_VERSION: &str = "2026-07-28";

/// Streamable HTTP allows BOTH a bare JSON document and an event stream
/// (`data:` frames with optional `id:`/`retry:` lines and empty separator
/// events). toron 1.7.2 answers `initialize` with SSE, so parsing only JSON
/// makes every remote call fail before the handshake completes (bd-1o41y).
fn parse_response(label: &str, method: &str, body: &str) -> Result<Value> {
    let text = body.trim();
    if text.starts_with('{') {
        return serde_json::from_str(text)
            .with_context(|| format!("{label} MCP {method}: non-JSON: {text}"));
    }
    for frame in body.split("\n\n") {
        let data = frame
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("\n");
        if data.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(&data)
            .with_context(|| format!("{label} MCP {method}: SSE data is not JSON: {data}"))?;
        if value.get("result").is_some() || value.get("error").is_some() {
            return Ok(value);
        }
    }
    bail!("{label} MCP {method}: no JSON or SSE result in response: {body}")
}

/// Which server a client targets. Drives error-string labels only — the wire
/// envelope is identical across servers (ADR-0003 V1). Single variant since
/// bd-euav (toron only); kept as an enum so error labels stay explicit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerKind {
    /// The toron daemon (default `http://127.0.0.1:18080`).
    Toron,
}

impl ServerKind {
    /// The truthful backend label used in error strings (BUG3 fix).
    pub fn label(self) -> &'static str {
        match self {
            Self::Toron => "toron",
        }
    }
}

/// Transport-vs-tool error distinction, so backends can give actionable
/// guidance when a server is unreachable (ADR-0003 V4) without conflating a
/// genuine tool failure.
#[derive(Debug)]
pub enum McpError {
    /// The server could not be reached (connection refused / timeout / DNS).
    Transport(anyhow::Error),
    /// The server responded but rejected the request (HTTP status, JSON-RPC
    /// error, or a tool-level `isError`).
    Tool(anyhow::Error),
}

impl std::fmt::Display for McpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(e) => write!(f, "transport: {e}"),
            Self::Tool(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for McpError {}

/// Minimal MCP-over-HTTP client bound to one server endpoint. The methods are
/// synchronous (`ureq`), matching flywheel's sync dispatch; `call_tool` runs
/// the `initialize` handshake once on first use (stateless mode accepts
/// requests without it, but the handshake is part of the MCP contract).
///
/// Timeouts (bd-gtqe): every request carries a connect timeout and an overall
/// timeout. A daemon that accepts TCP but never answers (wedged runtime)
/// must surface a loud `McpError::Transport` within seconds — never park the
/// CLI silently. Defaults: 3s connect / 10s total; override the total via
/// env `FLYWHEEL_MCP_TIMEOUT_SECS`.
#[derive(Debug)]
pub struct McpClient {
    /// `{base}/mcp` — the Streamable HTTP mount both servers serve.
    endpoint: String,
    /// Optional bearer token (`Authorization: Bearer …`).
    token: Option<String>,
    /// Which server this client targets (labels error strings).
    kind: ServerKind,
    /// Lazily-runs `initialize` once per client (per server endpoint).
    initialized: OnceLock<()>,
    /// The version the server actually negotiated. toron 1.7.2 answers the
    /// 2026-07-28 offer with 2025-11-25; later requests must use the answer.
    negotiated_version: OnceLock<String>,
    /// Monotonic JSON-RPC id.
    next_id: std::sync::atomic::AtomicU64,
    /// Shared ureq agent carrying the bd-gtqe connect+overall timeouts.
    agent: ureq::Agent,
}

/// Default connect timeout (bd-gtqe).
const DEFAULT_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
/// Default overall request timeout (bd-gtqe); `FLYWHEEL_MCP_TIMEOUT_SECS` overrides.
const DEFAULT_TOTAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

fn default_total_timeout() -> std::time::Duration {
    std::env::var("FLYWHEEL_MCP_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(std::time::Duration::from_secs)
        .unwrap_or(DEFAULT_TOTAL_TIMEOUT)
}

impl Clone for McpClient {
    fn clone(&self) -> Self {
        Self {
            endpoint: self.endpoint.clone(),
            token: self.token.clone(),
            kind: self.kind,
            initialized: self.initialized.clone(),
            negotiated_version: self.negotiated_version.clone(),
            next_id: std::sync::atomic::AtomicU64::new(
                self.next_id.load(std::sync::atomic::Ordering::Relaxed),
            ),
            agent: self.agent.clone(),
        }
    }
}

impl McpClient {
    /// The `{base}/mcp` endpoint this client talks to.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Build a client for a server at `base_url` (e.g. `http://127.0.0.1:8765`
    /// or `http://127.0.0.1:18080`). Lazy: constructs the endpoint string only,
    /// never dials. A base already ending in `/mcp` is accepted as-is (no
    /// double-append — legacy configs carried the `/mcp` suffix).
    pub fn new(base_url: &str, token: Option<String>, kind: ServerKind) -> Result<Self> {
        Self::with_timeouts(
            base_url,
            token,
            kind,
            DEFAULT_CONNECT_TIMEOUT,
            default_total_timeout(),
        )
    }

    /// Explicit connect + overall timeouts (tests; operators with slow relays).
    /// The overall timeout is what turns a wedged daemon into a loud
    /// `McpError::Transport` instead of an unbounded silent park (bd-gtqe).
    pub fn with_timeouts(
        base_url: &str,
        token: Option<String>,
        kind: ServerKind,
        connect_timeout: std::time::Duration,
        total_timeout: std::time::Duration,
    ) -> Result<Self> {
        let base = base_url.trim_end_matches('/');
        if base.is_empty() {
            bail!("{} url is empty", kind.label());
        }
        let endpoint = if base.ends_with("/mcp") {
            base.to_string()
        } else {
            format!("{base}/mcp")
        };
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(connect_timeout)
            .timeout(total_timeout)
            .build();
        Ok(Self {
            endpoint,
            token,
            kind,
            initialized: OnceLock::new(),
            negotiated_version: OnceLock::new(),
            next_id: std::sync::atomic::AtomicU64::new(1),
            agent,
        })
    }

    /// Call a tool on the server; returns the tool's structured JSON (parsed
    /// from the text ContentBlock the server emits). `Transport` errors mean
    /// the server was unreachable; `Tool` errors mean it responded in error.
    pub fn call_tool(&self, name: &str, arguments: Value) -> std::result::Result<Value, McpError> {
        if self.initialized.get().is_none() {
            self.initialize()?;
            let _ = self.initialized.set(());
        }
        let result = self.post(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )?;
        Self::parse_tool_result(self.kind.label(), name, &result).map_err(McpError::Tool)
    }

    /// Run the `initialize` handshake (result is ignored — stateless mode).
    ///
    /// Propagates `post`'s `McpError` verbatim so a server that ANSWERS the
    /// handshake with an error stays a `Tool` error instead of being relabeled
    /// `Transport` (ADR-0003 V4: Transport = unreachable, Tool = responded in
    /// error — conflating them sends operators chasing the wrong daemon).
    fn initialize(&self) -> std::result::Result<(), McpError> {
        let mut params = serde_json::Map::new();
        params.insert("protocolVersion".into(), json!(PROTOCOL_VERSION));
        params.insert("capabilities".into(), json!({}));
        params.insert(
            "clientInfo".into(),
            json!({ "name": "flywheel", "version": env!("CARGO_PKG_VERSION") }),
        );
        let result = self.post("initialize", Value::Object(params))?;
        if let Some(version) = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        {
            let _ = self.negotiated_version.set(version.to_string());
        }
        Ok(())
    }

    fn protocol_version(&self) -> &str {
        self.negotiated_version
            .get()
            .map(String::as_str)
            .unwrap_or(PROTOCOL_VERSION)
    }

    /// Extract the tool's structured JSON from a `tools/call` result.
    fn parse_tool_result(label: &str, name: &str, result: &Value) -> Result<Value> {
        if result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let text = result
                .pointer("/content/0/text")
                .and_then(Value::as_str)
                .unwrap_or("tool error (no detail)");
            bail!("{label} {name} failed: {text}");
        }
        if let Some(sc) = result.get("structuredContent") {
            return Ok(sc.clone());
        }
        let text = result
            .pointer("/content/0/text")
            .and_then(Value::as_str)
            .with_context(|| {
                format!("{label} {name}: tool result has no text content: {result}")
            })?;
        serde_json::from_str(text)
            .with_context(|| format!("{label} {name}: result text is not JSON"))
    }

    /// POST one JSON-RPC request; returns the `result` field of the response.
    fn post(&self, method: &str, params: Value) -> std::result::Result<Value, McpError> {
        let label = self.kind.label();
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // The handshake offers our version; every later request uses the answer.
        let version = if method == "initialize" {
            PROTOCOL_VERSION
        } else {
            self.protocol_version()
        };
        let mut map = params.as_object().cloned().unwrap_or_default();
        map.insert(
            "_meta".into(),
            json!({
                "io.modelcontextprotocol/protocolVersion": version,
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": { "name": "flywheel", "version": env!("CARGO_PKG_VERSION") },
            }),
        );
        let body = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": map });

        let mut req = self
            .agent
            .post(&self.endpoint)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream")
            .set("MCP-Protocol-Version", version);
        if let Some(token) = &self.token {
            req = req.set("Authorization", &format!("Bearer {token}"));
        }
        if method == "tools/call" {
            let name = map.get("name").and_then(Value::as_str).unwrap_or_default();
            req = req.set("Mcp-Method", "tools/call").set("Mcp-Name", name);
        }

        let resp = match req.send_json(&body) {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                let text = r.into_string().unwrap_or_default();
                return Err(McpError::Tool(anyhow::anyhow!(
                    "{label} MCP {method} HTTP {code}: {text}"
                )));
            }
            Err(e) => {
                return Err(McpError::Transport(anyhow::anyhow!(
                    "{label} MCP {method}: {e}"
                )));
            }
        };
        if !(200..300).contains(&resp.status()) {
            return Err(McpError::Tool(anyhow::anyhow!(
                "{label} MCP {method} HTTP {}",
                resp.status()
            )));
        }
        let body = resp
            .into_string()
            .map_err(|e| McpError::Transport(anyhow::anyhow!("{label} MCP {method}: {e}")))?;
        let value = parse_response(label, method, &body).map_err(McpError::Tool)?;

        if let Some(err) = value.get("error") {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("MCP error");
            return Err(McpError::Tool(anyhow::anyhow!(
                "{label} MCP {method} error ({code}): {msg}"
            )));
        }
        value.get("result").cloned().map(Ok).unwrap_or_else(|| {
            Err(McpError::Tool(anyhow::anyhow!(
                "{label} MCP {method}: no result in response"
            )))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    /// Serve one HTTP response per accepted connection. `respond` maps a
    /// request body to the raw HTTP response bytes; the listener thread
    /// accepts connections until the test drops the listener. The full
    /// request (headers + Content-Length body) is read before responding so
    /// the handshake is deterministic even when the client's request arrives
    /// in multiple TCP segments under parallel test load.
    fn serve_raw(respond: impl Fn(&[u8]) -> Vec<u8> + Send + 'static) -> String {
        use std::io::Read as _;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    match s.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        Err(_) => break,
                    }
                    let head_done = buf.windows(4).any(|w| w == b"\r\n\r\n");
                    if head_done {
                        match content_length(&buf) {
                            Some(need) => {
                                let head_end =
                                    buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
                                if buf.len() >= head_end + 4 + need {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                }
                let _ = s.write_all(&respond(&buf));
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    /// Content-Length of the HTTP request in `buf`, if the header is present.
    fn content_length(buf: &[u8]) -> Option<usize> {
        let head = std::str::from_utf8(buf).ok()?;
        let head_end = head.find("\r\n\r\n")?;
        head[..head_end].lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") {
                v.trim().parse().ok()
            } else {
                None
            }
        })
    }

    fn http(status_line: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes()
    }

    fn sse_http(status_line: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes()
    }

    #[test]
    fn sse_data_frames_and_plain_json_are_both_parsed() {
        let sse = "id: 1\nretry: 100\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-11-25\"}}\n\n";
        let value = super::parse_response("toron", "initialize", sse).expect("SSE parsed");
        assert_eq!(value["result"]["protocolVersion"], "2025-11-25");

        let json = r#"{"jsonrpc":"2.0","id":2,"result":{"ok":true}}"#;
        let value = super::parse_response("toron", "tools/call", json).expect("JSON parsed");
        assert_eq!(value["result"]["ok"], true);
    }

    #[test]
    fn remote_client_survives_an_sse_initialize() {
        let base = serve_raw(|req| {
            let req = String::from_utf8_lossy(req);
            if req.contains("\"initialize\"") {
                sse_http(
                    "200 OK",
                    "id: 1\nretry: 100\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{}}}\n\n",
                )
            } else {
                http(
                    "200 OK",
                    r#"{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"{\"ok\":true}"}]}}"#,
                )
            }
        });
        let client = McpClient::new(&base, None, ServerKind::Toron).expect("client");
        let out = client
            .call_tool("health_check", json!({}))
            .expect("SSE handshake then JSON tool result");
        assert_eq!(out["ok"], true, "tool result parsed: {out}");
    }

    /// The live toron 1.7.2 initialize answer: a leading EMPTY `data:` event
    /// with `id`/`retry`, then the JSON-RPC result in a second `data:` frame.
    /// It negotiates down to 2025-11-25; the next request must use that
    /// version, not the one we offered.
    #[test]
    fn real_initialize_sse_negotiation_is_used_on_the_next_call() {
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let base = serve_raw(move |req| {
            let req = String::from_utf8_lossy(req).to_string();
            recorded.lock().expect("record").push(req.clone());
            if req.contains("\"initialize\"") {
                sse_http(
                    "200 OK",
                    "data: \nid: 0\nretry: 3000\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{},\"serverInfo\":{\"name\":\"toron\",\"version\":\"1.7.2\"}}}\n\n",
                )
            } else {
                http(
                    "200 OK",
                    r#"{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"{\"ok\":true}"}]}}"#,
                )
            }
        });
        let client = McpClient::new(&base, None, ServerKind::Toron).expect("client");
        let out = client
            .call_tool("health_check", json!({}))
            .expect("live-shaped SSE initialize then tool call");
        assert_eq!(out["ok"], true, "tool result parsed: {out}");
        let requests = seen.lock().expect("seen").join("\n").to_ascii_lowercase();
        assert!(
            requests.contains("mcp-protocol-version: 2025-11-25"),
            "the negotiated version must be sent on the tool call: {requests}"
        );
        assert_eq!(
            requests.matches("mcp-protocol-version: 2026-07-28").count(),
            1,
            "only the initialize offer uses the newer version: {requests}"
        );
    }

    #[test]
    fn initialize_http_error_stays_tool_not_transport() {
        let base = serve_raw(|_| {
            http(
                "400 Bad Request",
                r#"{"jsonrpc":"2.0","error":{"code":-32600,"message":"bad protocol"}}"#,
            )
        });
        let client = McpClient::new(&base, None, ServerKind::Toron).expect("client");
        let err = client.call_tool("health_check", json!({})).unwrap_err();
        assert!(
            matches!(err, McpError::Tool(_)),
            "handshake rejection must be Tool, got: {err}"
        );
        let msg = err.to_string();
        assert!(
            !msg.contains("transport"),
            "Tool error must not be labeled transport: {msg}"
        );
    }

    #[test]
    fn refused_connection_is_transport() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let client = McpClient::new(&format!("http://127.0.0.1:{port}"), None, ServerKind::Toron)
            .expect("client");
        let err = client.call_tool("health_check", json!({})).unwrap_err();
        assert!(
            matches!(err, McpError::Transport(_)),
            "refused connection must be Transport, got: {err}"
        );
    }

    /// A server that accepts TCP, reads the request, and NEVER responds —
    /// the exact shape of the bd-gtqe wedge (daemon runtime starved, socket
    /// open, handler never runs). The client must fail loudly as Transport
    /// within its configured timeout instead of parking the CLI forever.
    fn serve_wedged() -> String {
        use std::io::Read as _;
        use std::sync::{Arc, Mutex};
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let kept: Arc<Mutex<Vec<std::net::TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                kept.lock().unwrap().push(s);
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    #[test]
    fn wedged_server_times_out_as_transport() {
        let base = serve_wedged();
        let client = McpClient::with_timeouts(
            &base,
            None,
            ServerKind::Toron,
            std::time::Duration::from_millis(200),
            std::time::Duration::from_millis(400),
        )
        .expect("client");
        let (tx, rx) = std::sync::mpsc::channel();
        let started = std::time::Instant::now();
        std::thread::spawn(move || {
            let r = client.call_tool("health_check", json!({}));
            let _ = tx.send((r, started.elapsed()));
        });
        let (res, elapsed) = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("call_tool must return on a wedged server within 5s (bd-gtqe)");
        assert!(
            matches!(res, Err(McpError::Transport(_))),
            "wedged server must be Transport, got: {res:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "timeout must fire promptly, took {elapsed:?}"
        );
    }

    #[test]
    fn healthy_server_handshakes_once_then_calls_tool() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let inits = Arc::new(AtomicUsize::new(0));
        let inits_closure = Arc::clone(&inits);
        let base = serve_raw(move |req| {
            let req = String::from_utf8_lossy(req);
            if req.contains("\"initialize\"") {
                inits_closure.fetch_add(1, Ordering::SeqCst);
                http(
                    "200 OK",
                    r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2026-07-28","capabilities":{}}}"#,
                )
            } else {
                http(
                    "200 OK",
                    r#"{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"{\"ok\":true}"}]}}"#,
                )
            }
        });
        let client = McpClient::new(&base, None, ServerKind::Toron).expect("client");
        let out = client
            .call_tool("health_check", json!({}))
            .expect("tool call succeeds");
        assert_eq!(out["ok"], true, "structured result parsed: {out}");
        let out2 = client
            .call_tool("health_check", json!({}))
            .expect("second tool call succeeds");
        assert_eq!(out2["ok"], true);
        assert_eq!(inits.load(Ordering::SeqCst), 1, "initialize runs once");
    }
}
