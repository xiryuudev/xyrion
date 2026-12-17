//! Minimal MCP (Model Context Protocol) client over stdio JSON-RPC 2.0.
//!
//! No extra crates: messages are newline-delimited JSON (with Content-Length
//! framing tolerated on read); a reader thread routes responses to pending
//! request channels so calls can time out. Servers are started lazily on first
//! need and dropped/reconnected on `SettingsChanged`.

use crate::backend::proc::resolve_binary;
use crate::backend::{truncate_chars, truncate_exact};
use crate::config::{McpConfig, McpServerConfig};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const PROTOCOL_VERSION: &str = "2024-11-05";
const MAX_TOOLS_PER_SERVER: usize = 40;
const MAX_MCP_TOOLS: usize = 32;
const MAX_DESC_CHARS: usize = 500;
const STDERR_TAIL: usize = 25;

/// A tool discovered from an MCP server and mapped for the LLM.
#[derive(Clone, Debug)]
pub struct McpToolDef {
    pub server: String,
    pub upstream: String,
    pub llm_name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Transport or protocol failure from `McpClient::call_tool`.
/// `bool` = transport-level (connection dead) vs tool-level error.
type CallError = (bool, String);

struct McpClient {
    server: String,
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Arc<Mutex<HashMap<u64, Sender<Value>>>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    alive: Arc<AtomicBool>,
    next_id: u64,
}

impl Drop for McpClient {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Dropping the stdin lock closes the pipe; the reader exits on EOF.
    }
}

fn stderr_tail_text(tail: &Arc<Mutex<VecDeque<String>>>) -> String {
    let lines: Vec<String> = tail
        .lock()
        .map(|t| t.iter().cloned().collect())
        .unwrap_or_default();
    if lines.is_empty() {
        return String::new();
    }
    let joined = lines.join(" | ");
    format!(" [stderr: {}]", truncate_exact(joined.trim(), 300))
}

impl McpClient {
    fn stderr_hint(&self) -> String {
        stderr_tail_text(&self.stderr_tail)
    }

    fn connect(scfg: &McpServerConfig) -> Result<(McpClient, Vec<McpToolDef>), String> {
        let name = scfg.name.clone();
        let bin = resolve_binary(&scfg.command).ok_or_else(|| {
            format!(
                "binary '{}' untuk MCP '{}' tidak ditemukan di PATH, ~/.cargo/bin, atau ~/.local/bin",
                scfg.command, scfg.name
            )
        })?;
        let mut cmd = Command::new(&bin);
        cmd.args(&scfg.args);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "gagal menjalankan MCP '{}' ({}): {e}",
                scfg.name,
                bin.display()
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("MCP '{}': stdin tidak tersedia", scfg.name))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("MCP '{}': stdout tidak tersedia", scfg.name))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| format!("MCP '{}': stderr tidak tersedia", scfg.name))?;

        let stdin = Arc::new(Mutex::new(stdin));
        let pending: Arc<Mutex<HashMap<u64, Sender<Value>>>> = Arc::new(Mutex::new(HashMap::new()));
        let stderr_tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let alive = Arc::new(AtomicBool::new(true));

        // Drain stderr into a small ring buffer (for diagnostics on failure).
        {
            let stderr_tail = stderr_tail.clone();
            let server = name.clone();
            let _ = thread::Builder::new()
                .name(format!("xyrion-mcp-err-{}", server))
                .spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines() {
                        match line {
                            Ok(l) => {
                                let l = l.trim().to_string();
                                if l.is_empty() {
                                    continue;
                                }
                                if let Ok(mut t) = stderr_tail.lock() {
                                    t.push_back(truncate_exact(&l, 240));
                                    while t.len() > STDERR_TAIL {
                                        t.pop_front();
                                    }
                                }
                            }
                            Err(_) => break,
                        }
                    }
                });
        }

        // Reader thread: route JSON-RPC responses to waiting callers.
        {
            let pending = pending.clone();
            let alive = alive.clone();
            let stdin = stdin.clone();
            let server = name.clone();
            let _ = thread::Builder::new()
                .name(format!("xyrion-mcp-{}", server))
                .spawn(move || {
                    reader_loop(server, stdout, stdin, pending, alive);
                });
        }

        let mut client = McpClient {
            server: name.clone(),
            child,
            stdin,
            pending,
            stderr_tail,
            alive,
            next_id: 1,
        };

        let handshake = client.handshake();
        match handshake {
            Ok(tools) => Ok((client, tools)),
            Err(e) => {
                let hint = client.stderr_hint();
                drop(client);
                Err(format!("handshake MCP '{}' gagal: {e}{}", name, hint))
            }
        }
    }

    fn handshake(&mut self) -> Result<Vec<McpToolDef>, String> {
        let init_params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "xyrion", "version": env!("CARGO_PKG_VERSION") },
        });
        let init = self
            .request("initialize", init_params, Duration::from_secs(15))
            .map_err(|(_, e)| e)?;
        if init.get("protocolVersion").is_none() {
            // Not fatal: some servers omit it; continue.
        }
        self.notify("notifications/initialized")?;
        let list = self
            .request("tools/list", json!({}), Duration::from_secs(15))
            .map_err(|(_, e)| e)?;
        let mut tools = Vec::new();
        if let Some(arr) = list.get("tools").and_then(|t| t.as_array()) {
            for item in arr.iter().take(MAX_TOOLS_PER_SERVER) {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let upstream = obj
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if upstream.is_empty() {
                    continue;
                }
                let description = obj
                    .get("description")
                    .and_then(|d| d.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let mut schema = obj
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                if !schema.is_object() {
                    schema = json!({"type": "object", "properties": {}});
                }
                if let Some(so) = schema.as_object_mut() {
                    so.entry("type").or_insert_with(|| json!("object"));
                    if !so.contains_key("properties") {
                        so.insert("properties".into(), json!({}));
                    }
                }
                let llm_name = map_tool_name(&self.server, &upstream);
                tools.push(McpToolDef {
                    server: self.server.clone(),
                    upstream,
                    llm_name,
                    description: truncate_exact(&description, MAX_DESC_CHARS),
                    input_schema: schema,
                });
            }
        }
        Ok(tools)
    }

    fn notify(&mut self, method: &str) -> Result<(), String> {
        let msg = json!({ "jsonrpc": "2.0", "method": method });
        let mut stdin = self.stdin.lock().unwrap_or_else(|p| p.into_inner());
        writeln!(stdin, "{}", msg)
            .and_then(|_| stdin.flush())
            .map_err(|e| format!("gagal menulis notifikasi ke MCP '{}': {e}", self.server))
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, CallError> {
        if !self.alive.load(Ordering::SeqCst) {
            return Err((
                true,
                format!(
                    "server '{}' sudah berhenti{}",
                    self.server,
                    self.stderr_hint()
                ),
            ));
        }
        let id = self.next_id;
        self.next_id += 1;
        let (tx, rx): (Sender<Value>, Receiver<Value>) = mpsc::channel();
        if let Ok(mut p) = self.pending.lock() {
            p.insert(id, tx);
        }
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let write_res = {
            let mut stdin = self.stdin.lock().unwrap_or_else(|p| p.into_inner());
            writeln!(stdin, "{}", msg).and_then(|_| stdin.flush())
        };
        if let Err(e) = write_res {
            if let Ok(mut p) = self.pending.lock() {
                p.remove(&id);
            }
            self.alive.store(false, Ordering::SeqCst);
            return Err((
                true,
                format!(
                    "gagal menulis ke MCP '{}': {e}{}",
                    self.server,
                    self.stderr_hint()
                ),
            ));
        }
        match rx.recv_timeout(timeout) {
            Ok(v) => {
                if let Some(err) = v.get("error") {
                    let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
                    let message = err
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("unknown error");
                    return Err((false, format!("JSON-RPC error {}: {}", code, message)));
                }
                Ok(v.get("result").cloned().unwrap_or(Value::Null))
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Ok(mut p) = self.pending.lock() {
                    p.remove(&id);
                }
                Err((
                    true,
                    format!(
                        "timeout {} dtk menunggu '{}'{}",
                        timeout.as_secs(),
                        method,
                        self.stderr_hint()
                    ),
                ))
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.alive.store(false, Ordering::SeqCst);
                Err((
                    true,
                    format!(
                        "server '{}' terputus saat '{}'{}",
                        self.server,
                        method,
                        self.stderr_hint()
                    ),
                ))
            }
        }
    }

    fn call_tool(
        &mut self,
        upstream: &str,
        args: &Value,
        timeout: Duration,
    ) -> Result<String, CallError> {
        let params = json!({ "name": upstream, "arguments": args });
        let result = self.request("tools/call", params, timeout)?;
        let is_error = result
            .get("isError")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let content = extract_content(&result);
        if is_error {
            let msg = if content.trim().is_empty() {
                "tool mengembalikan error tanpa pesan".to_string()
            } else {
                content
            };
            Err((false, msg))
        } else {
            Ok(content)
        }
    }
}

/// Concatenate MCP `content` blocks into text; image blocks become a short note.
fn extract_content(result: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(arr) = result.get("content").and_then(|c| c.as_array()) {
        for item in arr {
            let Some(obj) = item.as_object() else {
                if let Some(s) = item.as_str() {
                    parts.push(s.to_string());
                }
                continue;
            };
            let ty = obj.get("type").and_then(|t| t.as_str()).unwrap_or("");
            match ty {
                "text" => {
                    if let Some(t) = obj.get("text").and_then(|t| t.as_str()) {
                        parts.push(t.to_string());
                    }
                }
                "image" => {
                    let mime = obj
                        .get("mimeType")
                        .and_then(|m| m.as_str())
                        .unwrap_or("image");
                    parts.push(format!(
                        "[gambar dari tool MCP: {} — tidak ditampilkan sebagai teks; gunakan browser/vision atau deskripsikan]",
                        mime
                    ));
                }
                "audio" => parts.push("[audio dari tool MCP — tidak didukung]".into()),
                "resource" => {
                    let res = obj.get("resource").cloned().unwrap_or(Value::Null);
                    if let Some(t) = res.get("text").and_then(|t| t.as_str()) {
                        parts.push(t.to_string());
                    } else {
                        let uri = res.get("uri").and_then(|u| u.as_str()).unwrap_or("?");
                        parts.push(format!("[resource: {}]", uri));
                    }
                }
                "resource_link" => {
                    let uri = obj.get("uri").and_then(|u| u.as_str()).unwrap_or("?");
                    let name = obj.get("name").and_then(|n| n.as_str()).unwrap_or("");
                    parts.push(format!("[resource link: {} {}]", name, uri));
                }
                other => {
                    if let Some(t) = obj.get("text").and_then(|t| t.as_str()) {
                        parts.push(t.to_string());
                    } else {
                        parts.push(format!("[konten MCP bertipe '{}']", other));
                    }
                }
            }
        }
    }
    if parts.is_empty() {
        if let Some(s) = result.get("content").and_then(|c| c.as_str()) {
            return s.to_string();
        }
        if let Some(sc) = result.get("structuredContent") {
            if !sc.is_null() {
                return serde_json::to_string(sc).unwrap_or_default();
            }
        }
        if !result.is_null() {
            return serde_json::to_string(result).unwrap_or_default();
        }
    }
    parts.join("\n")
}

fn reader_loop(
    server: String,
    stdout: ChildStdout,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Arc<Mutex<HashMap<u64, Sender<Value>>>>,
    alive: Arc<AtomicBool>,
) {
    let mut reader = BufReader::new(stdout);
    let mut lines = Vec::<String>::new();
    loop {
        lines.clear();
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Option<Value> = {
            let bytes = trimmed.as_bytes();
            if bytes.len() >= 15 && bytes[..15].eq_ignore_ascii_case(b"content-length:") {
                // LSP-style framing fallback.
                let len = trimmed[15..].trim().parse::<usize>().unwrap_or(0);
                if len == 0 || len > 64 * 1024 * 1024 {
                    None
                } else {
                    // Consume any remaining headers until the blank line.
                    loop {
                        let mut h = String::new();
                        match reader.read_line(&mut h) {
                            Ok(0) => break,
                            Ok(_) => {
                                if h.trim().is_empty() {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let mut buf = vec![0u8; len];
                    match reader.read_exact(&mut buf) {
                        Ok(()) => serde_json::from_slice::<Value>(&buf).ok(),
                        Err(_) => None,
                    }
                }
            } else {
                serde_json::from_str::<Value>(trimmed).ok()
            }
        };
        let Some(value) = value else { continue };
        let Some(obj) = value.as_object() else {
            continue;
        };
        let has_method = obj.contains_key("method");
        let id = obj.get("id").and_then(|v| v.as_u64());
        match id {
            Some(id) => {
                let sender = pending.lock().ok().and_then(|mut p| p.remove(&id));
                if let Some(tx) = sender {
                    let _ = tx.send(value);
                } else if has_method {
                    // Server-initiated request (sampling/roots/etc.): politely refuse.
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": "xyrion: method not supported" }
                    });
                    if let Ok(mut stdin) = stdin.lock() {
                        let _ = writeln!(stdin, "{}", resp);
                        let _ = stdin.flush();
                    }
                }
            }
            None => {
                // Notification from server: ignore.
            }
        }
    }
    alive.store(false, Ordering::SeqCst);
    if let Ok(mut p) = pending.lock() {
        p.clear();
    }
    let _ = server;
}

fn sanitize_ident(s: &str) -> String {
    let mut out = String::new();
    for ch in s.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
        if out.len() >= 48 {
            break;
        }
    }
    if out.is_empty() {
        "tool".into()
    } else {
        out
    }
}

/// Map an upstream MCP tool name to the LLM tool name.
/// - donsetch keeps upstream names (`web_search`, `web_fetch`, `web_crawl`, ...)
/// - bladebro tools are prefixed `browser_`
/// - any other server gets `<server>_<tool>`
pub fn map_tool_name(server: &str, upstream: &str) -> String {
    match server {
        "donsetch" => sanitize_ident(upstream),
        "bladebro" => format!("browser_{}", sanitize_ident(upstream)),
        other => format!("{}_{}", sanitize_ident(other), sanitize_ident(upstream)),
    }
}

fn allowed(scfg: &McpServerConfig, upstream: &str) -> bool {
    scfg.allowlist.is_empty() || scfg.allowlist.iter().any(|a| a == upstream)
}

#[derive(Default)]
struct ServerSlot {
    name: String,
    client: Option<McpClient>,
    attempted: bool,
    failed: Option<String>,
    tools: Vec<McpToolDef>,
}

/// Manager for all configured MCP servers (lazy connect, per-server state).
#[derive(Default)]
pub struct McpManager {
    slots: Vec<ServerSlot>,
}

pub fn server_enabled(cfg: &McpConfig, name: &str) -> bool {
    cfg.servers.iter().any(|s| s.enabled && s.name == name)
}

impl McpManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop every client (kills children). Next use reconnects with fresh config.
    pub fn reset(&mut self) {
        self.slots.clear();
    }

    pub fn is_connected(&self, server: &str) -> bool {
        self.slots
            .iter()
            .any(|s| s.name == server && s.client.is_some())
    }

    pub fn last_error(&self, server: &str) -> Option<String> {
        self.slots
            .iter()
            .find(|s| s.name == server)
            .and_then(|s| s.failed.clone())
    }

    fn slot_mut(&mut self, name: &str) -> &mut ServerSlot {
        let pos = match self.slots.iter().position(|s| s.name == name) {
            Some(pos) => pos,
            None => {
                self.slots.push(ServerSlot {
                    name: name.to_string(),
                    ..Default::default()
                });
                self.slots.len() - 1
            }
        };
        &mut self.slots[pos]
    }

    /// Try to connect a server once (per config generation). Returns true when connected.
    fn ensure_server(&mut self, scfg: &McpServerConfig) -> bool {
        {
            let slot = self.slot_mut(&scfg.name);
            if slot.attempted {
                return slot.client.is_some();
            }
            slot.attempted = true;
        }
        match McpClient::connect(scfg) {
            Ok((client, tools)) => {
                let slot = self.slot_mut(&scfg.name);
                slot.client = Some(client);
                slot.tools = tools;
                slot.failed = None;
                true
            }
            Err(e) => {
                eprintln!("xyrion mcp: server '{}' tidak tersedia: {}", scfg.name, e);
                let slot = self.slot_mut(&scfg.name);
                slot.client = None;
                slot.tools.clear();
                slot.failed = Some(e);
                false
            }
        }
    }

    fn ensure_all(&mut self, cfg: &McpConfig) {
        let cfgs: Vec<McpServerConfig> =
            cfg.servers.iter().filter(|s| s.enabled).cloned().collect();
        for scfg in &cfgs {
            self.ensure_server(scfg);
        }
    }

    /// Connect enabled servers (once) and return the MCP tools to expose to the LLM.
    pub fn llm_tools(&mut self, cfg: &McpConfig) -> Vec<McpToolDef> {
        self.ensure_all(cfg);
        let mut out: Vec<McpToolDef> = Vec::new();
        for scfg in cfg.servers.iter().filter(|s| s.enabled) {
            let Some(slot) = self.slots.iter().find(|s| s.name == scfg.name) else {
                continue;
            };
            if slot.client.is_none() {
                continue;
            }
            for tool in &slot.tools {
                if !allowed(scfg, &tool.upstream) {
                    continue;
                }
                let llm_name = map_tool_name(&scfg.name, &tool.upstream);
                // Builtin tools (e.g. web_search/web_fetch/web_crawl) are always
                // defined by the backend; MCP calls are routed to donsetch for them.
                if crate::backend::tools::is_builtin_name(&llm_name) {
                    continue;
                }
                if out.iter().any(|t| t.llm_name == llm_name) {
                    continue;
                }
                out.push(McpToolDef {
                    server: scfg.name.clone(),
                    upstream: tool.upstream.clone(),
                    llm_name,
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                });
                if out.len() >= MAX_MCP_TOOLS {
                    return out;
                }
            }
        }
        out
    }

    /// Call `upstream` on `server` (connecting lazily if needed).
    pub fn call(
        &mut self,
        cfg: &McpConfig,
        server: &str,
        upstream: &str,
        args: &Value,
        timeout: Duration,
    ) -> Result<String, String> {
        let Some(scfg) = cfg
            .servers
            .iter()
            .find(|s| s.enabled && s.name == server)
            .cloned()
        else {
            return Err(format!(
                "Server MCP '{}' tidak aktif atau tidak dikonfigurasi.",
                server
            ));
        };
        if !self.ensure_server(&scfg) {
            let err = self
                .last_error(&scfg.name)
                .unwrap_or_else(|| "tidak bisa terhubung".to_string());
            return Err(format!("MCP '{}' tidak tersedia: {}", scfg.name, err));
        }
        let result = {
            let slot = self.slot_mut(&scfg.name);
            match slot.client.as_mut() {
                Some(client) => client.call_tool(upstream, args, timeout),
                None => Err((true, "client tidak tersedia".to_string())),
            }
        };
        match result {
            Ok(text) => Ok(text),
            Err((transport, msg)) => {
                if transport {
                    // Connection died: drop it so the next turn can reconnect.
                    let slot = self.slot_mut(&scfg.name);
                    slot.client = None;
                    slot.tools.clear();
                    slot.attempted = false;
                    slot.failed = Some(msg.clone());
                }
                Err(format!(
                    "MCP '{}' gagal memanggil '{}': {}",
                    scfg.name, upstream, msg
                ))
            }
        }
    }

    fn route(&self, cfg: &McpConfig, llm_name: &str) -> Option<(String, String)> {
        // 1) Tools discovered from a connected server (respecting allowlist).
        for scfg in cfg.servers.iter().filter(|s| s.enabled) {
            let Some(slot) = self.slots.iter().find(|s| s.name == scfg.name) else {
                continue;
            };
            if slot.client.is_none() {
                continue;
            }
            if let Some(tool) = slot.tools.iter().find(|t| t.llm_name == llm_name) {
                if allowed(scfg, &tool.upstream) {
                    return Some((scfg.name.clone(), tool.upstream.clone()));
                }
            }
        }
        // 2) bladebro browser_* tools.
        if let Some(rest) = llm_name.strip_prefix("browser_") {
            if let Some(scfg) = cfg
                .servers
                .iter()
                .find(|s| s.enabled && s.name == "bladebro")
            {
                if allowed(scfg, rest) {
                    return Some(("bladebro".into(), rest.to_string()));
                }
            }
        }
        // 3) donsetch upstream names (web_screenshot etc. when allowlisted).
        if let Some(scfg) = cfg
            .servers
            .iter()
            .find(|s| s.enabled && s.name == "donsetch")
        {
            let allow_empty_or_has =
                scfg.allowlist.is_empty() || scfg.allowlist.iter().any(|a| a == llm_name);
            if allow_empty_or_has && (llm_name.starts_with("web_") || !scfg.allowlist.is_empty()) {
                return Some(("donsetch".into(), llm_name.to_string()));
            }
        }
        // 4) Other servers: <server>_<tool>.
        for scfg in cfg.servers.iter().filter(|s| s.enabled) {
            if scfg.name == "donsetch" || scfg.name == "bladebro" {
                continue;
            }
            let prefix = format!("{}_", sanitize_ident(&scfg.name));
            if let Some(rest) = llm_name.strip_prefix(&prefix) {
                if !rest.is_empty() && allowed(scfg, rest) {
                    return Some((scfg.name.clone(), rest.to_string()));
                }
            }
        }
        None
    }

    /// Route an LLM tool name to an MCP server. Returns `None` when the name is
    /// not an MCP tool, `Some(Result)` otherwise.
    pub fn call_llm_tool(
        &mut self,
        cfg: &McpConfig,
        llm_name: &str,
        args: &Value,
        timeout: Duration,
    ) -> Option<Result<String, String>> {
        let (server, upstream) = self.route(cfg, llm_name)?;
        Some(self.call(cfg, &server, &upstream, args, timeout))
    }

    /// Truncated description of MCP state (used by selftest / diagnostics).
    pub fn summary(&self) -> String {
        if self.slots.is_empty() {
            return "belum ada server yang dicoba".into();
        }
        self.slots
            .iter()
            .map(|s| {
                if s.client.is_some() {
                    format!("{}({} tools)", s.name, s.tools.len())
                } else if let Some(e) = &s.failed {
                    format!("{}(gagal: {})", s.name, truncate_exact(e, 80))
                } else {
                    format!("{}(belum terhubung)", s.name)
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Truncate an MCP result for the LLM (kept separate so callers can tune).
pub fn truncate_mcp_result(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let cut = truncate_chars(text, max_chars.saturating_sub(80));
        format!("{cut}\n… (hasil MCP dipotong pada {} karakter)", max_chars)
    }
}
