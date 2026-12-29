//! Backend tests: offline unit checks + end-to-end worker tests against a local
//! mock OpenAI-compatible HTTP server (no real network, no API key, no audio).

use crate::backend::tools;
use crate::config::{AppPaths, Config, LlmProfile, PermissionMode};
use crate::db::Database;
use crate::state::{
    new_shared, with_shared, ActivityKind, AssistantState, BackendMsg, ChatRole, Shared,
    SharedState,
};
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

// ── harness ─────────────────────────────────────────────────────────────────

fn temp_paths(tag: &str) -> (AppPaths, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "xyrion-test-{}-{}",
        tag,
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir_all(&root).expect("buat temp root");
    let paths = AppPaths {
        config_dir: root.join("config"),
        data_dir: root.join("data"),
        socket_path: root.join("xyrion.sock"),
    };
    (paths, root)
}

fn test_config(port: u16) -> Config {
    let mut cfg = Config::default();
    cfg.llm.profiles = vec![LlmProfile {
        name: "mock".into(),
        base_url: format!("http://127.0.0.1:{port}/v1"),
        api_key: "sk-test-mock".into(),
        model: "mock-model".into(),
        temperature: 0.0,
        max_tokens: 512,
        supports_tools: true,
        vision: false,
        context_window: 0,
        reasoning_effort: String::new(),
    }];
    cfg.llm.active_profile = "mock".into();
    cfg.llm.request_timeout_s = 20;
    cfg.llm.max_tool_iterations = 8;
    cfg.memory.enabled = true;
    cfg.memory.auto_extract = false;
    cfg.mcp.servers = vec![];
    cfg.jobs.poll_interval_ms = 100;
    // Keep tests quiet/offline: scheduled jobs must not spawn notify-send,
    // play sounds, call TTS or raise windows unless a test opts in explicitly.
    cfg.jobs.notify_desktop = false;
    cfg.jobs.sound = false;
    cfg.jobs.speak = false;
    cfg.jobs.open_window = false;
    cfg.jobs.ask_timeout_s = 900;
    // Keep tests offline: no GitHub update check on worker startup.
    cfg.updates.auto_check = false;
    // Deterministic tests: no automatic screen capture (needs niri/X11 screen
    // and would add a context prefix to every mock turn); screen-context
    // helpers are tested separately and live-verified in acceptance.
    cfg.screen.auto_context = false;
    // Deterministic tests: `tampilkan` media goes to egui artifact windows
    // instead of spawning the real Quickshell overlay (overlay routing is
    // covered by unit tests in src/overlay.rs + scripts/overlay_smoke.py).
    cfg.overlay.enabled = false;
    cfg
}

fn wait_until(shared: &Shared, timeout: Duration, pred: impl Fn(&SharedState) -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if with_shared(shared, |s| pred(s)) {
            return true;
        }
        thread::sleep(Duration::from_millis(15));
    }
    false
}

fn send_and_wait(
    shared: &Shared,
    tx: &crate::state::BackendTx,
    text: &str,
    expected_messages: usize,
) -> bool {
    let _ = tx.send(BackendMsg::UserText {
        text: text.into(),
        speak: false,
    });
    wait_until(shared, Duration::from_secs(25), |s| {
        s.conversation.len() >= expected_messages && s.state == AssistantState::Idle
    })
}

fn shutdown(tx: &crate::state::BackendTx, root: &PathBuf) {
    let _ = tx.send(BackendMsg::Shutdown);
    thread::sleep(Duration::from_millis(200));
    let _ = fs::remove_dir_all(root);
}

// ── tiny mock OpenAI-compatible server ──────────────────────────────────────

struct MockServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&Value) -> Value + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().expect("local_addr").port();
        listener.set_nonblocking(true).ok();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handler: Arc<dyn Fn(&Value) -> Value + Send + Sync> = Arc::new(handler);
        let handle = thread::spawn(move || {
            while !stop2.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let h = handler.clone();
                        thread::spawn(move || serve_http(stream, h));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn serve_http(mut stream: TcpStream, handler: Arc<dyn Fn(&Value) -> Value + Send + Sync>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(8)));
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 8192];
    let mut header_end: Option<usize> = None;
    while header_end.is_none() {
        match stream.read(&mut tmp) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                header_end = find_subslice(&buf, b"\r\n\r\n").map(|p| p + 4);
            }
            Err(_) => return,
        }
    }
    let header_end = header_end.unwrap_or(0);
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_ascii_lowercase();
    let content_len = headers
        .lines()
        .find_map(|l| {
            l.strip_prefix("content-length:")
                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
    let end = (header_end + content_len).min(buf.len());
    let req: Value = serde_json::from_slice(&buf[header_end..end]).unwrap_or(Value::Null);
    let resp = handler(&req);
    let body = serde_json::to_string(&resp).unwrap_or_else(|_| "{}".into());
    let out = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(out.as_bytes());
    let _ = stream.flush();
}

fn req_messages(req: &Value) -> &[Value] {
    req.get("messages")
        .and_then(|m| m.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
}

fn msg_role(m: &Value) -> &str {
    m.get("role").and_then(|r| r.as_str()).unwrap_or("")
}

fn last_user_text(req: &Value) -> String {
    req_messages(req)
        .iter()
        .rev()
        .find(|m| msg_role(m) == "user")
        .and_then(|m| m.get("content").and_then(|c| c.as_str()))
        .unwrap_or("")
        .to_string()
}

fn has_tool_result(req: &Value) -> bool {
    req_messages(req).iter().any(|m| msg_role(m) == "tool")
}

fn tool_results(req: &Value) -> Vec<String> {
    req_messages(req)
        .iter()
        .filter(|m| msg_role(m) == "tool")
        .map(|m| {
            m.get("content")
                .and_then(|c| c.as_str())
                .unwrap_or("")
                .to_string()
        })
        .collect()
}

fn is_memory_extraction(req: &Value) -> bool {
    req_messages(req)
        .iter()
        .find(|m| msg_role(m) == "system")
        .and_then(|m| m.get("content").and_then(|c| c.as_str()))
        .map(|s| s.contains("modul ekstraksi memori"))
        .unwrap_or(false)
}

fn mock_final(content: &str) -> Value {
    json!({
        "model": "mock-model",
        "choices": [{
            "message": { "role": "assistant", "content": content },
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": 20, "completion_tokens": 9 }
    })
}

fn mock_tool_calls(calls: &[(&str, &str, Value)]) -> Value {
    let tool_calls: Vec<Value> = calls
        .iter()
        .map(|(id, name, args)| {
            json!({
                "id": id,
                "type": "function",
                "function": {
                    "name": name,
                    "arguments": serde_json::to_string(args).unwrap_or_else(|_| "{}".into())
                }
            })
        })
        .collect();
    json!({
        "model": "mock-model",
        "choices": [{
            "message": { "role": "assistant", "content": null, "tool_calls": tool_calls },
            "finish_reason": "tool_calls"
        }],
        "usage": { "prompt_tokens": 14, "completion_tokens": 6 }
    })
}

fn mock_tool(id: &str, name: &str, args: &Value) -> Value {
    mock_tool_calls(&[(id, name, args.clone())])
}

// ── tests ───────────────────────────────────────────────────────────────────

#[test]
fn selftest_checks_pass_in_temp_dir() {
    let (paths, root) = temp_paths("selftest");
    let res = crate::backend::checks::run(&paths);
    let _ = fs::remove_dir_all(&root);
    if let Err(e) = res {
        panic!("selftest checks gagal: {e}");
    }
}

#[test]
fn request_body_reasoning_effort_mapping() {
    use crate::backend::llm::{build_request_body, build_stream_request_body, OutgoingMessage};

    let msgs = vec![
        OutgoingMessage::system("sistem"),
        OutgoingMessage::user("halo"),
    ];
    let mut profile = LlmProfile::default();
    profile.model = "mock-model".into();

    // Auto / empty → neither reasoning field (blocking and streaming).
    for effort in ["", "auto", " AUTO "] {
        profile.reasoning_effort = effort.into();
        let body = build_request_body(&profile, &msgs, &[]);
        assert!(
            body.get("reasoning_effort").is_none(),
            "auto/empty tidak boleh mengirim reasoning_effort: {effort:?}"
        );
        assert!(
            body.get("enable_thinking").is_none(),
            "auto/empty tidak boleh mengirim enable_thinking: {effort:?}"
        );
        let stream = build_stream_request_body(&profile, &msgs, &[], true);
        assert!(stream.get("reasoning_effort").is_none());
        assert!(stream.get("enable_thinking").is_none());
        assert_eq!(stream.get("stream").and_then(|v| v.as_bool()), Some(true));
    }

    // Explicit levels → reasoning_effort only; never enable_thinking.
    for effort in ["low", "medium", "high", "max"] {
        profile.reasoning_effort = effort.into();
        let body = build_request_body(&profile, &msgs, &[]);
        assert_eq!(
            body.get("reasoning_effort").and_then(|v| v.as_str()),
            Some(effort)
        );
        assert!(
            body.get("enable_thinking").is_none(),
            "level {effort} tidak boleh mengirim enable_thinking"
        );
        let stream = build_stream_request_body(&profile, &msgs, &[], false);
        assert_eq!(
            stream.get("reasoning_effort").and_then(|v| v.as_str()),
            Some(effort)
        );
        assert!(stream.get("enable_thinking").is_none());
        assert!(stream.get("stream_options").is_none());
    }

    // "none" (plus aliases, case-insensitive) → enable_thinking:false and no
    // reasoning_effort, in both blocking and streaming bodies.
    for effort in ["none", "NONE", " None ", "off", "disabled"] {
        profile.reasoning_effort = effort.into();
        let body = build_request_body(&profile, &msgs, &[]);
        assert_eq!(
            body.get("enable_thinking").and_then(|v| v.as_bool()),
            Some(false),
            "effort {effort:?} harus mengirim enable_thinking=false"
        );
        assert!(
            body.get("reasoning_effort").is_none(),
            "effort {effort:?} tidak boleh mengirim reasoning_effort"
        );
        let stream = build_stream_request_body(&profile, &msgs, &[], true);
        assert_eq!(
            stream.get("enable_thinking").and_then(|v| v.as_bool()),
            Some(false),
            "stream effort {effort:?}"
        );
        assert!(stream.get("reasoning_effort").is_none());
        assert_eq!(stream.get("stream").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            stream
                .get("stream_options")
                .and_then(|v| v.get("include_usage"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }
}

#[test]
fn chat_stream_request_body_for_none_and_low_effort() {
    use crate::backend::llm::{chat_stream, OutgoingMessage};
    use std::sync::Mutex;

    // Mock server returns plain JSON (like providers that ignore stream:true);
    // chat_stream still sends the streaming body, which is what we assert on.
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_for_server = seen.clone();
    let server = MockServer::start(move |req| {
        seen_for_server.lock().unwrap().push(req.clone());
        mock_final("jawaban tanpa reasoning")
    });
    let mut profile = LlmProfile::default();
    profile.base_url = format!("http://127.0.0.1:{}/v1", server.port);
    profile.api_key = "sk-test-mock".into();
    profile.model = "mock-model".into();
    let cancel = AtomicBool::new(false);

    // effort "none": enable_thinking=false, no reasoning_effort.
    profile.reasoning_effort = "none".into();
    let mut reasoning_out = String::new();
    let resp = chat_stream(
        &profile,
        &[OutgoingMessage::user("halo")],
        &[],
        10,
        &cancel,
        &mut |delta| reasoning_out.push_str(delta),
    )
    .expect("chat_stream effort none");
    assert_eq!(resp.content, "jawaban tanpa reasoning");
    assert!(resp.reasoning.is_empty());
    assert!(reasoning_out.is_empty());

    // effort "low": reasoning_effort=low, no enable_thinking.
    profile.reasoning_effort = "low".into();
    let resp = chat_stream(
        &profile,
        &[OutgoingMessage::user("halo")],
        &[],
        10,
        &cancel,
        &mut |_| {},
    )
    .expect("chat_stream effort low");
    assert_eq!(resp.content, "jawaban tanpa reasoning");

    let reqs = seen.lock().unwrap();
    assert_eq!(reqs.len(), 2, "dua request streaming terkirim");
    assert_eq!(
        reqs[0].get("enable_thinking").and_then(|v| v.as_bool()),
        Some(false)
    );
    assert!(reqs[0].get("reasoning_effort").is_none());
    assert_eq!(reqs[0].get("stream").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(
        reqs[1].get("reasoning_effort").and_then(|v| v.as_str()),
        Some("low")
    );
    assert!(reqs[1].get("enable_thinking").is_none());
    assert_eq!(reqs[1].get("stream").and_then(|v| v.as_bool()), Some(true));
}

#[test]
fn job_time_helpers() {
    use crate::backend::tools::jobs::{format_local, parse_at};
    use crate::schedule::{ScheduleKind, ScheduleSpec};

    let dt = parse_at("2026-12-17T15:30:00+07:00").expect("rfc3339");
    let utc = parse_at("2026-12-17T08:30:00Z").expect("utc rfc3339");
    // Instants with an explicit offset format identically in whatever the host
    // timezone is (CI runners are UTC; the dev machine is UTC+7).
    assert_eq!(format_local(&dt), format_local(&utc));
    let dt2 = parse_at("2026-12-17 15:30:00").expect("local datetime");
    assert_eq!(format_local(&dt2), "2026-12-17 15:30:00");
    let dt3 = parse_at("2026-12-17").expect("date only");
    assert_eq!(format_local(&dt3), "2026-12-17 09:00:00");
    assert!(parse_at("besok pagi").is_err());
    assert!(parse_at("").is_err());

    // Interval jobs keep their phase and skip missed occurrences.
    let spec = ScheduleSpec {
        kind: ScheduleKind::Interval,
        interval_s: Some(3600),
        ..Default::default()
    };
    let now = parse_at("2026-12-17 07:05:00").unwrap();
    let prev = parse_at("2026-12-17 07:00:00").unwrap();
    let next = crate::schedule::next_after(&spec, prev, now)
        .unwrap()
        .expect("next interval");
    assert_eq!(format_local(&next), "2026-12-17 08:00:00");
    // After a long downtime the next occurrence jumps past `now` without replaying every slot.
    let later = parse_at("2026-12-20 08:00:00").unwrap();
    let next = crate::schedule::next_after(&spec, prev, later)
        .unwrap()
        .expect("next interval after downtime");
    assert_eq!(format_local(&next), "2026-12-20 09:00:00");
}

#[test]
fn ddg_html_parser_and_html_text() {
    use crate::backend::tools::web::{
        decode_entities, html_to_text, parse_ddg_html, url_decode, url_encode,
    };
    assert_eq!(
        url_encode("jadwal salat Jakarta"),
        "jadwal%20salat%20Jakarta"
    );
    assert_eq!(
        url_decode("https%3A%2F%2Fexample.com%2F%3Fa%3D1%26b%3D2"),
        "https://example.com/?a=1&b=2"
    );
    assert_eq!(
        decode_entities("A &amp; B &#39;x&#39; &lt;y&gt;"),
        "A & B 'x' <y>"
    );

    let html = r#"<html><head><title>Hasil</title><style>.x{}</style></head><body>
      <div class="result results_links">
        <h2 class="result__title"><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fjadwal%3Fkota%3Djakarta&amp;rut=abc">Jadwal <b>Salat</b> Jakarta</a></h2>
        <a class="result__snippet" href="//duckduckgo.com/l/?uddg=x">Jadwal salat hari ini untuk <b>Jakarta</b> &amp; sekitarnya.</a>
      </div>
      <div class="result results_links">
        <h2 class="result__title"><a rel="nofollow" class="result__a" href="https://contoh.id/artikel">Artikel Contoh</a></h2>
        <a class="result__snippet" href="https://contoh.id/artikel">Snippet kedua.</a>
      </div>
      <div class="result result--ad"><a class="result__a" href="https://duckduckgo.com/y.js?ad=1">Iklan</a></div>
    </body></html>"#;
    let hits = parse_ddg_html(html, 5);
    assert_eq!(hits.len(), 2, "hits: {:?}", hits);
    assert_eq!(hits[0].title, "Jadwal Salat Jakarta");
    assert_eq!(hits[0].url, "https://example.com/jadwal?kota=jakarta");
    assert!(
        hits[0]
            .snippet
            .contains("Jadwal salat hari ini untuk Jakarta & sekitarnya"),
        "snippet: {}",
        hits[0].snippet
    );
    assert_eq!(hits[1].title, "Artikel Contoh");
    assert_eq!(hits[1].url, "https://contoh.id/artikel");
    assert_eq!(hits[1].snippet, "Snippet kedua.");

    // Bing RSS fallback parser (used when DuckDuckGo blocks automated clients).
    let rss = r#"<?xml version="1.0" encoding="utf-8" ?><rss version="2.0"><channel><title>Bing: OpenAI</title>
      <item><title>OpenAI | Research &amp; Deployment</title><link>https://openai.com/</link><description>OpenAI for business &lt;b&gt;View all&lt;/b&gt;</description></item>
      <item><title><![CDATA[OpenAI Platform]]></title><link>https://platform.openai.com/</link><description><![CDATA[Platform API &amp; docs]]></description></item>
    </channel></rss>"#;
    let bing_hits = crate::backend::tools::web::parse_bing_rss(rss, 5);
    assert_eq!(bing_hits.len(), 2, "bing hits: {:?}", bing_hits);
    assert_eq!(bing_hits[0].title, "OpenAI | Research & Deployment");
    assert_eq!(bing_hits[0].url, "https://openai.com/");
    assert_eq!(bing_hits[0].snippet, "OpenAI for business View all");
    assert_eq!(bing_hits[1].title, "OpenAI Platform");
    assert_eq!(bing_hits[1].url, "https://platform.openai.com/");
    assert_eq!(bing_hits[1].snippet, "Platform API & docs");

    let text = html_to_text(
        "<html><head><title>T</title><script>alert(1)</script></head><body><h1>Judul</h1><p>Paragraf <b>satu</b>.</p><p>Paragraf dua.</p></body></html>",
    );
    assert!(text.contains("Judul"), "text: {text}");
    assert!(text.contains("Paragraf satu."), "text: {text}");
    assert!(!text.contains("alert"), "script tidak dibuang: {text}");
    assert!(text.contains('\n'));
}

#[test]
fn mcp_name_mapping_and_permission_defaults() {
    use crate::backend::mcp::map_tool_name;
    assert_eq!(map_tool_name("donsetch", "web_search"), "web_search");
    assert_eq!(
        map_tool_name("donsetch", "web_screenshot"),
        "web_screenshot"
    );
    assert_eq!(map_tool_name("bladebro", "act"), "browser_act");
    assert_eq!(map_tool_name("bladebro", "vision"), "browser_vision");
    assert_eq!(map_tool_name("my.server", "do.thing"), "my_server_do_thing");
    assert!(tools::is_builtin_name("bash"));
    assert!(!tools::is_builtin_name("browser_act"));
    // The built-in screenshot tool/permission was removed: users build their
    // own screenshot skills if they need one.
    assert!(!tools::is_builtin_name("screenshot"));
    assert!(!tools::builtin_tool_defs()
        .iter()
        .any(|d| d.name == "screenshot"));
    let cfg = Config::default();
    assert_eq!(
        tools::permission_mode(&cfg, "bash"),
        PermissionMode::Confirm
    );
    assert_eq!(
        tools::permission_mode(&cfg, "file_write"),
        PermissionMode::Confirm
    );
    assert_eq!(
        tools::permission_mode(&cfg, "browser"),
        PermissionMode::Confirm
    );
    assert_eq!(
        tools::permission_mode(&cfg, "file_read"),
        PermissionMode::Auto
    );
    assert_eq!(tools::permission_mode(&cfg, "web"), PermissionMode::Auto);
    assert_eq!(
        tools::permission_mode(&cfg, "skill_run"),
        PermissionMode::Auto
    );
    assert_eq!(
        tools::permission_mode(&cfg, "skill_manage"),
        PermissionMode::Auto
    );
    assert_eq!(tools::permission_mode(&cfg, "system"), PermissionMode::Auto);
    assert_eq!(tools::permission_mode(&cfg, "jobs"), PermissionMode::Auto);
    // v0.12: overlay/inbox must honour their config (they used to fall through
    // to Confirm, so Auto still showed an approval modal for every overlay).
    assert_eq!(
        tools::permission_mode(&cfg, "overlay"),
        PermissionMode::Auto
    );
    assert_eq!(tools::permission_mode(&cfg, "inbox"), PermissionMode::Auto);
    let mut custom = Config::default();
    custom.permissions.overlay = PermissionMode::Confirm;
    custom.permissions.inbox = PermissionMode::Block;
    assert_eq!(
        tools::permission_mode(&custom, "overlay"),
        PermissionMode::Confirm
    );
    assert_eq!(
        tools::permission_mode(&custom, "inbox"),
        PermissionMode::Block
    );
    // Unknown category keeps the safe fallback.
    assert_eq!(
        tools::permission_mode(&custom, "tidak_dikenal"),
        PermissionMode::Confirm
    );
}

#[test]
fn worker_e2e_skill_time_and_auto_memory() {
    let server = MockServer::start(|req| {
        if is_memory_extraction(req) {
            return mock_final("[\"User suka kopi hitam\"]");
        }
        if has_tool_result(req) {
            // The tool result must carry the real skill output.
            let tr = tool_results(req).join("\n");
            if !tr.contains("Sekarang") && !tr.contains("WIB") && !tr.contains("pukul") {
                return mock_final("(skill output tidak terlihat)");
            }
            return mock_final("Sekarang jam 11.00.");
        }
        mock_tool("call_time", "skill_time", &json!({}))
    });
    let (paths, root) = temp_paths("e2e");
    let mut cfg = test_config(server.port);
    cfg.memory.auto_extract = true;
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );
    assert!(
        send_and_wait(&shared, &tx, "jam berapa sekarang", 2),
        "tidak ada balasan asisten"
    );
    assert!(wait_until(&shared, Duration::from_secs(5), |s| s.state
        == AssistantState::Idle));

    let (conv, activity, usage) = with_shared(&shared, |s| {
        (s.conversation.clone(), s.activity.clone(), s.usage.clone())
    });
    assert_eq!(
        conv.len(),
        2,
        "harus user + assistant, dapat {}",
        conv.len()
    );
    assert_eq!(conv[0].role, ChatRole::User);
    assert_eq!(conv[0].text, "jam berapa sekarang");
    assert_eq!(conv[1].role, ChatRole::Assistant);
    assert_eq!(conv[1].text, "Sekarang jam 11.00.");
    assert_eq!(conv[1].steps, vec!["skill_time".to_string()]);
    assert!(!conv[1].error);
    assert!(
        activity
            .iter()
            .any(|a| a.kind == ActivityKind::Llm && a.summary.contains("mock-model")),
        "activity LLM dengan model/token tidak ada"
    );
    assert!(
        activity
            .iter()
            .any(|a| a.kind == ActivityKind::Skill && a.title == "skill_time"),
        "activity tool skill_time tidak ada"
    );
    // 2 LLM calls for the turn (tool round + final); auto-extraction may add a 3rd.
    assert!(usage.requests >= 2, "usage requests: {}", usage.requests);
    assert!(
        usage.prompt_tokens >= 34,
        "prompt tokens: {}",
        usage.prompt_tokens
    );
    assert!(
        usage.completion_tokens >= 15,
        "completion tokens: {}",
        usage.completion_tokens
    );

    // DB: user + assistant saved to the active session.
    let db = Database::open(&paths.db_file()).expect("buka db");
    let sid = with_shared(&shared, |s| s.active_session.clone());
    let msgs = db.recent_messages(&sid, 10).expect("recent messages");
    assert_eq!(
        msgs,
        vec![
            ("user".to_string(), "jam berapa sekarang".to_string()),
            ("assistant".to_string(), "Sekarang jam 11.00.".to_string())
        ]
    );

    // Auto memory extraction (detached thread): fact + Memory activity, no extra chat.
    assert!(
        wait_until(&shared, Duration::from_secs(8), |s| {
            s.facts.iter().any(|f| f.content.contains("kopi"))
        }),
        "fakta hasil auto-extract tidak muncul"
    );
    let (activity, facts, usage) = with_shared(&shared, |s| {
        (s.activity.clone(), s.facts.clone(), s.usage.clone())
    });
    assert!(
        activity
            .iter()
            .any(|a| a.kind == ActivityKind::Memory && a.title == "Memori diperbarui"),
        "activity Memory tidak ada"
    );
    assert_eq!(facts.len(), 1);
    assert!(facts[0].content.contains("kopi"));
    // extraction call usage is accounted too (2 + 1; refresh happens before facts are published).
    // turn: 14+6 and 20+9; extraction: 20+9 -> totals 54 / 24 over 3 requests.
    assert_eq!(
        usage.requests, 3,
        "usage setelah ekstraksi: {}",
        usage.requests
    );
    assert_eq!(
        usage.prompt_tokens, 54,
        "prompt tokens total: {}",
        usage.prompt_tokens
    );
    assert_eq!(
        usage.completion_tokens, 24,
        "completion tokens total: {}",
        usage.completion_tokens
    );

    // NewSession: creates a fresh DB session, clears visible chat.
    let old_sid = sid.clone();
    let _ = tx.send(BackendMsg::NewSession);
    assert!(
        wait_until(&shared, Duration::from_secs(5), |s| {
            s.conversation.is_empty() && s.active_session != old_sid
        }),
        "NewSession tidak membersihkan percakapan / mengganti sesi"
    );
    let new_sid = with_shared(&shared, |s| s.active_session.clone());
    assert!(!new_sid.is_empty());
    // A new message goes to the new session.
    assert!(
        send_and_wait(&shared, &tx, "halo lagi", 2),
        "turn setelah NewSession gagal"
    );
    let msgs_new = db
        .recent_messages(&new_sid, 10)
        .expect("messages sesi baru");
    assert_eq!(msgs_new.len(), 2);
    assert_eq!(msgs_new[0].0, "user");
    let msgs_old = db
        .recent_messages(&old_sid, 10)
        .expect("messages sesi lama");
    assert_eq!(msgs_old.len(), 2, "pesan sesi lama tidak boleh bertambah");

    shutdown(&tx, &root);
}

#[test]
fn worker_confirm_approved_then_denied() {
    let server = MockServer::start(|req| {
        if has_tool_result(req) {
            let tr = tool_results(req).join("\n");
            if tr.contains("menolak") || tr.contains("ditolak") {
                return mock_final("Baik, tidak dijalankan.");
            }
            return mock_final("Selesai: halo");
        }
        mock_tool("call_bash", "bash", &json!({"command": "echo halo"}))
    });
    let (paths, root) = temp_paths("confirm");
    let mut cfg = test_config(server.port);
    cfg.permissions.bash = PermissionMode::Confirm;
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );

    // UI-side confirmation responder: approve.
    let shared_ui = shared.clone();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_clone = stop_flag.clone();
    let responder = thread::spawn(move || {
        while !stop_clone.load(Ordering::SeqCst) {
            let req = with_shared(&shared_ui, |s| s.confirm.clone());
            if let Some(r) = req {
                assert_eq!(r.category, "bash");
                assert!(
                    r.detail.contains("echo halo"),
                    "detail konfirmasi tidak memuat perintah: {}",
                    r.detail
                );
                crate::state::resolve_confirm(&shared_ui, r.id, true);
            }
            thread::sleep(Duration::from_millis(8));
        }
    });
    assert!(
        send_and_wait(&shared, &tx, "jalankan echo halo", 2),
        "tidak ada balasan (approve)"
    );
    let (conv, activity) = with_shared(&shared, |s| (s.conversation.clone(), s.activity.clone()));
    assert_eq!(conv.last().unwrap().text, "Selesai: halo");
    assert_eq!(conv.last().unwrap().steps, vec!["bash".to_string()]);
    let bash_act = activity
        .iter()
        .find(|a| a.kind == ActivityKind::Bash)
        .expect("activity bash tidak ada");
    assert!(bash_act.ok, "activity bash harus ok: {:?}", bash_act);
    let detail = bash_act.detail.clone().unwrap_or_default();
    assert!(detail.contains("exit_code: 0"), "detail bash: {detail}");
    assert!(
        detail.contains("halo"),
        "detail bash tanpa output: {detail}"
    );
    assert!(activity
        .iter()
        .any(|a| a.kind == ActivityKind::Confirm || a.kind == ActivityKind::Bash));
    assert!(with_shared(&shared, |s| s.confirm.is_none()));
    stop_flag.store(true, Ordering::SeqCst);
    let _ = responder.join();

    // UI-side confirmation responder: deny.
    let shared_ui = shared.clone();
    let stop_flag2 = Arc::new(AtomicBool::new(false));
    let stop_clone2 = stop_flag2.clone();
    let responder2 = thread::spawn(move || {
        while !stop_clone2.load(Ordering::SeqCst) {
            let req = with_shared(&shared_ui, |s| s.confirm.clone());
            if let Some(r) = req {
                crate::state::resolve_confirm(&shared_ui, r.id, false);
            }
            thread::sleep(Duration::from_millis(8));
        }
    });
    assert!(
        send_and_wait(&shared, &tx, "jalankan echo halo lagi", 4),
        "tidak ada balasan (deny)"
    );
    let (conv, activity) = with_shared(&shared, |s| (s.conversation.clone(), s.activity.clone()));
    assert_eq!(conv.last().unwrap().text, "Baik, tidak dijalankan.");
    assert!(conv.last().unwrap().steps.contains(&"bash".to_string()));
    // No successful bash activity for the denied attempt.
    let denied_bash = activity
        .iter()
        .filter(|a| a.kind == ActivityKind::Bash)
        .filter(|a| !a.ok)
        .count();
    assert!(
        denied_bash >= 1,
        "activity bash gagal (ditolak) tidak tercatat"
    );
    stop_flag2.store(true, Ordering::SeqCst);
    let _ = responder2.join();

    shutdown(&tx, &root);
}

#[test]
fn worker_skill_create_update_and_rollback() {
    let server = MockServer::start(|req| {
        if is_memory_extraction(req) {
            return mock_final("[]");
        }
        if has_tool_result(req) {
            return mock_final("Beres.");
        }
        let text = last_user_text(req);
        if text.contains("update") {
            return mock_tool(
                "call_upd",
                "update_skill",
                &json!({
                    "name": "echo_test",
                    "code": "#!/bin/bash\ncat\n# versi dua\n",
                    "reason": "tambah komentar versi dua",
                    "test_args": {"pesan": "halo"}
                }),
            );
        }
        mock_tool(
            "call_new",
            "buat_skill",
            &json!({
                "name": "echo_test",
                "description": "Mengembalikan argumen JSON apa adanya (uji e2e)",
                "lang": "bash",
                "code": "#!/bin/bash\ncat\n",
                "params": {"type": "object", "properties": {"pesan": {"type": "string"}}},
                "test_args": {"pesan": "halo"},
                "reason": "uji e2e"
            }),
        )
    });
    let (paths, root) = temp_paths("skills");
    let cfg = test_config(server.port);
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );
    let skill_dir = paths.skills_dir().join("echo_test");

    // 1) Create.
    assert!(
        send_and_wait(&shared, &tx, "buat skill echo_test", 2),
        "turn buat_skill gagal"
    );
    let (conv, skills, diffs, activity) = with_shared(&shared, |s| {
        (
            s.conversation.clone(),
            s.skills.clone(),
            s.diffs.clone(),
            s.activity.clone(),
        )
    });
    assert_eq!(conv.last().unwrap().text, "Beres.");
    assert_eq!(conv.last().unwrap().steps, vec!["buat_skill".to_string()]);
    let sk = skills
        .iter()
        .find(|s| s.slug == "echo_test")
        .expect("skill tidak muncul di shared.skills");
    assert_eq!(sk.version, 1);
    assert_eq!(sk.source, "learned");
    assert_eq!(sk.lang, "bash");
    assert_eq!(
        sk.description,
        "Mengembalikan argumen JSON apa adanya (uji e2e)"
    );
    assert!(sk.enabled);
    assert!(skill_dir.join("run.sh").exists(), "run.sh tidak ditulis");
    assert!(
        skill_dir.join("manifest.json").exists(),
        "manifest.json tidak ditulis"
    );
    let manifest: Value =
        serde_json::from_str(&fs::read_to_string(skill_dir.join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["name"], "echo_test");
    assert_eq!(manifest["version"], 1);
    assert_eq!(manifest["source"], "learned");
    assert_eq!(manifest["entry"], "run.sh");
    assert_eq!(manifest["lang"], "bash");
    let create_diff = diffs
        .iter()
        .find(|d| d.source == "skill" && !d.before_exists)
        .expect("diff skill baru tidak ada");
    let create_id = create_diff.id;
    assert!(
        create_diff.path.ends_with("echo_test/run.sh"),
        "path diff: {}",
        create_diff.path
    );
    assert!(
        create_diff.diff.contains("+#!/bin/bash") && create_diff.diff.contains("+cat"),
        "diff skill baru tidak berisi kode:\n{}",
        create_diff.diff
    );
    assert!(create_diff.backup_path.is_none());
    assert!(
        activity
            .iter()
            .any(|a| a.kind == ActivityKind::Skill && a.title == "Skill dibuat"),
        "activity Skill dibuat tidak ada"
    );

    // 2) Dynamic tool is exposed in the next request (tools list includes skill_echo_test).
    //    Update the skill.
    assert!(
        send_and_wait(&shared, &tx, "update skill echo_test", 4),
        "turn update_skill gagal"
    );
    let (conv, skills, diffs, activity) = with_shared(&shared, |s| {
        (
            s.conversation.clone(),
            s.skills.clone(),
            s.diffs.clone(),
            s.activity.clone(),
        )
    });
    assert_eq!(conv.last().unwrap().text, "Beres.");
    assert_eq!(conv.last().unwrap().steps, vec!["update_skill".to_string()]);
    let sk = skills.iter().find(|s| s.slug == "echo_test").unwrap();
    assert_eq!(sk.version, 2, "versi harus naik ke 2");
    assert!(sk.code.contains("versi dua"));
    assert_eq!(
        sk.description,
        "Mengembalikan argumen JSON apa adanya (uji e2e)"
    );
    let upd_diff = diffs
        .iter()
        .find(|d| d.source == "skill" && d.before_exists)
        .expect("diff update tidak ada");
    let upd_id = upd_diff.id;
    let backup = upd_diff
        .backup_path
        .clone()
        .expect("backup_path update kosong");
    let backup_dir = PathBuf::from(&backup);
    assert!(backup_dir.is_dir(), "backup skill tidak ada: {backup}");
    let backup_code = fs::read_to_string(backup_dir.join("run.sh")).unwrap_or_default();
    assert!(
        !backup_code.contains("versi dua"),
        "backup harus berisi kode v1, dapat: {backup_code}"
    );
    assert_eq!(
        upd_diff.path,
        skill_dir.join("run.sh").to_string_lossy().to_string()
    );
    assert!(
        upd_diff.diff.contains("+# versi dua"),
        "diff update:\n{}",
        upd_diff.diff
    );
    assert!(
        activity
            .iter()
            .any(|a| a.kind == ActivityKind::Skill && a.title == "Skill diperbarui"),
        "activity Skill diperbarui tidak ada"
    );
    assert_eq!(
        fs::read_to_string(skill_dir.join("run.sh")).unwrap(),
        "#!/bin/bash\ncat\n# versi dua\n"
    );

    // 3) Rollback the update -> v1 restored on disk + in registry.
    let _ = tx.send(BackendMsg::RollbackDiff(upd_id));
    // Wait for the complete rollback (registry reload happens before the diff
    // entry/activity are updated in a second lock, so checking only the skill
    // version can race on a loaded machine).
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| {
            s.skills
                .iter()
                .find(|k| k.slug == "echo_test")
                .map(|k| k.version == 1)
                .unwrap_or(false)
                && s.diffs.iter().any(|d| d.id == upd_id && d.rolled_back)
        }),
        "rollback update tidak mengembalikan v1"
    );
    assert_eq!(
        fs::read_to_string(skill_dir.join("run.sh")).unwrap(),
        "#!/bin/bash\ncat\n",
        "isi run.sh tidak kembali ke v1"
    );
    let diffs = with_shared(&shared, |s| s.diffs.clone());
    assert!(diffs.iter().find(|d| d.id == upd_id).unwrap().rolled_back);
    assert!(
        !diffs
            .iter()
            .find(|d| d.id == create_id)
            .unwrap()
            .rolled_back
    );

    // 4) Rollback the creation -> skill directory removed + registry updated.
    let _ = tx.send(BackendMsg::RollbackDiff(create_id));
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| {
            !s.skills.iter().any(|k| k.slug == "echo_test")
                && s.diffs.iter().any(|d| d.id == create_id && d.rolled_back)
                && s.activity
                    .iter()
                    .filter(|a| a.kind == ActivityKind::File && a.title == "Rollback")
                    .count()
                    >= 2
        }),
        "rollback pembuatan skill tidak menghapus skill dari daftar"
    );
    assert!(
        !skill_dir.exists(),
        "folder skill baru tidak dihapus saat rollback"
    );
    let diffs = with_shared(&shared, |s| s.diffs.clone());
    assert!(
        diffs
            .iter()
            .find(|d| d.id == create_id)
            .unwrap()
            .rolled_back
    );
    let activity = with_shared(&shared, |s| s.activity.clone());
    assert!(
        activity
            .iter()
            .filter(|a| a.kind == ActivityKind::File && a.title == "Rollback")
            .count()
            >= 2,
        "activity rollback tidak tercatat"
    );

    shutdown(&tx, &root);
}

#[test]
fn worker_file_tools_multi_call_and_rollback() {
    let server = MockServer::start(|req| {
        if is_memory_extraction(req) {
            return mock_final("[]");
        }
        if has_tool_result(req) {
            let tr = tool_results(req);
            if tr.len() != 2 {
                return mock_final(&format!("(jumlah tool result salah: {})", tr.len()));
            }
            return mock_final("File dibuat dan diedit.");
        }
        // Two tool calls in a single assistant message: create then edit.
        mock_tool_calls(&[
            (
                "call_write",
                "tulis_file",
                json!({"path": "catatan.txt", "content": "halo dunia\nbaris dua\n"}),
            ),
            (
                "call_edit",
                "edit_file",
                json!({"path": "catatan.txt", "old_text": "dunia", "new_text": "Xyrion"}),
            ),
        ])
    });
    let (paths, root) = temp_paths("files");
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    let mut cfg = test_config(server.port);
    cfg.workspace.root = work.to_string_lossy().to_string();
    cfg.permissions.file_write = PermissionMode::Auto;
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );
    assert!(
        send_and_wait(&shared, &tx, "buat dan edit catatan.txt", 2),
        "turn file gagal"
    );
    let (conv, diffs, activity) = with_shared(&shared, |s| {
        (s.conversation.clone(), s.diffs.clone(), s.activity.clone())
    });
    assert_eq!(conv.last().unwrap().text, "File dibuat dan diedit.");
    assert_eq!(
        conv.last().unwrap().steps,
        vec!["tulis_file".to_string(), "edit_file".to_string()]
    );
    let target = work.join("catatan.txt");
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "halo Xyrion\nbaris dua\n"
    );
    let file_diffs: Vec<_> = diffs.iter().filter(|d| d.source == "file").collect();
    assert_eq!(file_diffs.len(), 2, "harus ada 2 diff file");
    let create = file_diffs
        .iter()
        .find(|d| !d.before_exists)
        .expect("diff create");
    let edit = file_diffs
        .iter()
        .find(|d| d.before_exists)
        .expect("diff edit");
    assert_eq!(create.path, target.to_string_lossy());
    assert!(create.backup_path.is_none());
    assert!(create.diff.contains("+halo dunia"));
    assert!(edit.backup_path.is_some());
    assert!(edit.diff.contains("-halo dunia") && edit.diff.contains("+halo Xyrion"));
    let edit_id = edit.id;
    let create_id = create.id;
    assert!(
        activity
            .iter()
            .any(|a| a.kind == ActivityKind::File && a.title == "File dibuat"),
        "activity File dibuat tidak ada"
    );
    assert!(
        activity
            .iter()
            .any(|a| a.kind == ActivityKind::File && a.title == "File diubah"),
        "activity File diubah tidak ada"
    );
    // Rollback edit -> content before edit; rollback create -> file removed.
    let _ = tx.send(BackendMsg::RollbackDiff(edit_id));
    assert!(
        wait_until(&shared, Duration::from_secs(8), |s| {
            s.diffs.iter().any(|d| d.id == edit_id && d.rolled_back)
        }),
        "rollback edit tidak selesai"
    );
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "halo dunia\nbaris dua\n",
        "isi file setelah rollback edit"
    );
    let _ = tx.send(BackendMsg::RollbackDiff(create_id));
    assert!(
        wait_until(&shared, Duration::from_secs(8), |s| {
            s.diffs.iter().any(|d| d.id == create_id && d.rolled_back)
        }),
        "rollback create tidak selesai"
    );
    assert!(
        !target.exists(),
        "file baru harus dihapus saat rollback create"
    );
    shutdown(&tx, &root);
}

fn due_job(kind: &str, deliver: &str, prompt: &str, next_run: &str) -> crate::db::JobInput {
    crate::db::JobInput {
        prompt: prompt.into(),
        kind: kind.into(),
        deliver: deliver.into(),
        schedule_kind: "once".into(),
        next_run: next_run.into(),
        interval_s: None,
        at_time: None,
        weekdays: Vec::new(),
        month_day: None,
        cron: None,
        until: None,
        remaining: None,
        notify: None,
        sound: None,
        speak: None,
        open_window: None,
        enabled: true,
    }
}

fn now_db_string() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

#[test]
fn worker_jobs_inbox_notify_routine_modes_and_history() {
    let server = MockServer::start(|req| {
        if is_memory_extraction(req) {
            return mock_final("[]");
        }
        if has_tool_result(req) {
            return mock_final("Baik, pengingat dibuat.");
        }
        let text = last_user_text(req);
        if text.contains("ingatkan") {
            return mock_tool(
                "call_job",
                "buat_job",
                &json!({"prompt": "Minum obat", "mode": "inbox", "in_secs": 2}),
            );
        }
        // Background routine prompt (no tool calls).
        mock_final("Jadwal kuliah besok: Matematika 08.00.")
    });
    let (paths, root) = temp_paths("jobs");
    let cfg = test_config(server.port);
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );
    assert!(
        send_and_wait(&shared, &tx, "ingatkan aku minum obat 2 detik lagi", 2),
        "turn buat_job gagal"
    );
    let (conv, jobs) = with_shared(&shared, |s| (s.conversation.clone(), s.jobs.clone()));
    assert_eq!(conv.last().unwrap().text, "Baik, pengingat dibuat.");
    assert_eq!(conv.last().unwrap().steps, vec!["buat_job".to_string()]);
    assert_eq!(jobs.len(), 1, "job pengingat tidak tersimpan: {:?}", jobs);
    assert_eq!(jobs[0].kind, "inbox");
    assert_eq!(jobs[0].prompt, "Minum obat");
    assert_eq!(jobs[0].schedule_kind, "once");
    assert!(
        jobs[0].schedule_desc.contains("sekali"),
        "{}",
        jobs[0].schedule_desc
    );

    // Insert one-shot notify and routine(inbox) jobs that are due immediately.
    let db = Database::open(&paths.db_file()).expect("buka db");
    let now_str = now_db_string();
    db.add_job(&due_job("notify", "inbox", "Matikan kompor", &now_str))
        .expect("insert notify job");
    db.add_job(&due_job(
        "routine",
        "inbox",
        "Cek jadwal kuliah besok",
        &now_str,
    ))
    .expect("insert routine job");

    // All three fire from the idle poll loop: results -> Inbox; flags are off
    // in test_config so notify mode stays silent (no OS notif/sound/TTS/window).
    assert!(
        wait_until(&shared, Duration::from_secs(20), |s| {
            s.inbox.iter().any(|i| i.body == "Minum obat")
                && s.inbox.iter().any(|i| i.body == "Matikan kompor")
                && s.inbox.iter().any(|i| i.body.contains("Matematika"))
        }),
        "job tidak masuk Inbox; inbox={:?}",
        with_shared(&shared, |s| s.inbox.clone())
    );
    let (inbox, conv, activity) = with_shared(&shared, |s| {
        (s.inbox.clone(), s.conversation.clone(), s.activity.clone())
    });
    let rem = inbox
        .iter()
        .find(|i| i.body == "Minum obat")
        .expect("pengingat tidak ada di inbox");
    assert!(
        rem.title.contains("Pengingat"),
        "title pengingat: {}",
        rem.title
    );
    assert!(!rem.read);
    let ntf = inbox
        .iter()
        .find(|i| i.body == "Matikan kompor")
        .expect("notify tidak ada di inbox");
    assert!(
        ntf.title.contains("Pengingat"),
        "title notify: {}",
        ntf.title
    );
    let rou = inbox
        .iter()
        .find(|i| i.body.contains("Matematika"))
        .expect("hasil rutinitas tidak ada di inbox");
    assert!(
        rou.title.starts_with("Rutinitas"),
        "title rutinitas: {}",
        rou.title
    );
    assert_eq!(rou.body, "Jadwal kuliah besok: Matematika 08.00.");

    // One-shot jobs are deleted after firing.
    assert!(
        wait_until(&shared, Duration::from_secs(8), |s| s.jobs.is_empty()),
        "job sekali-jalan tidak dihapus: {:?}",
        with_shared(&shared, |s| s.jobs.clone())
    );
    // Only the user's first turn is in chat: inbox/notify/routine(inbox) add no chat.
    assert_eq!(
        conv.len(),
        2,
        "job latar tidak boleh menambah chat: {:?}",
        conv
    );
    assert!(
        !activity.iter().any(|a| a.kind == ActivityKind::Tts),
        "job latar tidak boleh memicu TTS"
    );
    assert!(
        activity
            .iter()
            .any(|a| a.kind == ActivityKind::Job && a.title == "Pengingat masuk Inbox"),
        "activity pengingat inbox tidak ada"
    );
    assert!(
        activity
            .iter()
            .any(|a| a.kind == ActivityKind::Job && a.title == "Pengingat terkirim"),
        "activity pengingat notify tidak ada"
    );
    assert!(
        activity
            .iter()
            .any(|a| a.kind == ActivityKind::Job && a.title == "Job latar selesai"),
        "activity job latar selesai tidak ada"
    );
    assert!(
        !activity.iter().any(|a| a.kind == ActivityKind::Error),
        "tidak boleh ada activity Error: {:?}",
        activity
            .iter()
            .filter(|a| a.kind == ActivityKind::Error)
            .collect::<Vec<_>>()
    );
    // Execution history: three successful scheduled runs, not late.
    assert!(
        wait_until(&shared, Duration::from_secs(8), |s| s.job_runs.len() >= 3),
        "riwayat job kurang: {:?}",
        with_shared(&shared, |s| s.job_runs.clone())
    );
    let runs = with_shared(&shared, |s| s.job_runs.clone());
    for kind in ["inbox", "notify", "routine"] {
        let run = runs
            .iter()
            .find(|r| r.job_kind == kind)
            .unwrap_or_else(|| panic!("run {kind} tidak ada: {:?}", runs));
        assert_eq!(run.status, "ok", "run {kind}: {:?}", run);
        assert!(!run.late, "run {kind} tidak boleh late: {:?}", run);
        assert_eq!(run.triggered_by, "schedule");
    }
    shutdown(&tx, &root);
}

#[test]
fn worker_jobs_ask_mode_asks_user_and_continues() {
    let server = MockServer::start(|req| {
        if is_memory_extraction(req) {
            return mock_final("[]");
        }
        if has_tool_result(req) {
            let tr = tool_results(req).join("\n");
            if tr.contains("\"status\":\"submitted\"") || tr.contains("\"status\": \"submitted\"") {
                return mock_final("Oke, makan nasi goreng ya!");
            }
            return mock_final("(tool result tak terduga)");
        }
        let text = last_user_text(req);
        if text.contains("mode: tanya") {
            return mock_tool(
                "call_ask",
                "tanya_user",
                &json!({
                    "title": "Makan malam",
                    "questions": [{
                        "id": "makan",
                        "question": "Mau makan apa malam ini?",
                        "options": [{"label": "Nasi goreng"}, {"label": "Mie ayam"}]
                    }]
                }),
            );
        }
        mock_final("?")
    });
    let (paths, root) = temp_paths("jobs-ask");
    let mut cfg = test_config(server.port);
    cfg.jobs.ask_timeout_s = 10;
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );
    let db = Database::open(&paths.db_file()).expect("buka db");
    let now_str = now_db_string();
    db.add_job(&due_job(
        "ask",
        "inbox",
        "Tanyakan user mau makan apa malam ini",
        &now_str,
    ))
    .expect("insert ask job");
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.input_request.is_some()
        }),
        "pertanyaan tanya_user tidak muncul; activity={:?}",
        with_shared(&shared, |s| s.activity.clone())
    );
    let (req, before_chat) = with_shared(&shared, |s| {
        (
            s.input_request.clone().expect("input request"),
            s.conversation.len(),
        )
    });
    let mut answers = crate::state::InputAnswers::default();
    match &req.kind {
        crate::state::InputKind::Questions { questions } => {
            for q in questions {
                answers.answers.insert(
                    q.id.clone(),
                    crate::state::QuestionAnswer {
                        selected: vec!["Nasi goreng".into()],
                        custom: String::new(),
                    },
                );
            }
        }
        other => panic!("bukan pertanyaan: {other:?}"),
    }
    crate::state::resolve_input(
        &shared,
        req.id,
        crate::state::InputResponse::Submitted(answers),
    );
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle
                && s.input_request.is_none()
                && s.conversation.len() >= before_chat + 2
        }),
        "ask tidak selesai setelah dijawab; conv={:?}",
        with_shared(&shared, |s| s.conversation.clone())
    );
    let (conv, runs, jobs) = with_shared(&shared, |s| {
        (s.conversation.clone(), s.job_runs.clone(), s.jobs.clone())
    });
    let last = conv.last().expect("balasan");
    assert_eq!(last.text, "Oke, makan nasi goreng ya!");
    assert_eq!(last.steps, vec!["tanya_user".to_string()]);
    assert!(
        conv.iter().any(|m| m.role == ChatRole::System
            && (m.text.contains("Tanya") || m.text.contains("Questions"))
            && m.text.contains("Makan malam")
            && m.text.contains("Nasi goreng")),
        "ringkasan jawaban tidak ada di chat: {:?}",
        conv
    );
    let run = runs.first().expect("riwayat ask");
    assert_eq!(run.job_kind, "ask");
    assert_eq!(run.status, "ok");
    assert_eq!(run.triggered_by, "schedule");
    assert_eq!(run.summary, "terkirim ke chat (langkah: tanya_user)");
    assert!(
        jobs.is_empty(),
        "job sekali-jalan harus dihapus: {:?}",
        jobs
    );
    shutdown(&tx, &root);
}

#[test]
fn worker_jobs_ask_timeout_records_unanswered() {
    let server = MockServer::start(|req| {
        if is_memory_extraction(req) {
            return mock_final("[]");
        }
        if has_tool_result(req) {
            let tr = tool_results(req).join("\n");
            if tr.contains("timed_out") {
                return mock_final("Belum dijawab; mau makan apa malam ini?");
            }
            return mock_final("(tool result tak terduga)");
        }
        let text = last_user_text(req);
        if text.contains("mode: tanya") {
            return mock_tool(
                "call_ask",
                "tanya_user",
                &json!({
                    "title": "Makan malam",
                    "questions": [{"id": "makan", "question": "Mau makan apa malam ini?", "options": [{"label": "Nasi goreng"}]}]
                }),
            );
        }
        mock_final("?")
    });
    let (paths, root) = temp_paths("jobs-ask-timeout");
    let mut cfg = test_config(server.port);
    cfg.jobs.ask_timeout_s = 1;
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );
    let db = Database::open(&paths.db_file()).expect("buka db");
    let now_str = now_db_string();
    db.add_job(&due_job(
        "ask",
        "inbox",
        "Tanyakan user mau makan apa malam ini",
        &now_str,
    ))
    .expect("insert ask job");
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| s
            .input_request
            .is_some()),
        "pertanyaan tidak muncul"
    );
    assert!(
        wait_until(&shared, Duration::from_secs(20), |s| {
            s.state == AssistantState::Idle
                && s.input_request.is_none()
                && s.inbox.iter().any(|i| i.title.contains("belum dijawab"))
        }),
        "timeout ask tidak tercatat; inbox={:?} conv={:?}",
        with_shared(&shared, |s| s.inbox.clone()),
        with_shared(&shared, |s| s.conversation.clone())
    );
    let (conv, inbox, runs, jobs, activity) = with_shared(&shared, |s| {
        (
            s.conversation.clone(),
            s.inbox.clone(),
            s.job_runs.clone(),
            s.jobs.clone(),
            s.activity.clone(),
        )
    });
    let last = conv.last().expect("balasan");
    assert!(
        last.text.contains("Belum dijawab"),
        "balasan: {}",
        last.text
    );
    let un = inbox
        .iter()
        .find(|i| i.title.contains("belum dijawab"))
        .expect("inbox belum dijawab");
    assert!(
        un.title.contains("Makan malam") || un.body.contains("Mau makan apa"),
        "inbox: {:?}",
        un
    );
    assert!(
        un.body.contains("Mau makan apa malam ini?"),
        "pertanyaan tidak tersimpan: {}",
        un.body
    );
    let run = runs.first().expect("riwayat timeout");
    assert_eq!(run.status, "timeout");
    assert_eq!(run.job_kind, "ask");
    assert!(
        jobs.is_empty(),
        "job harus dihapus setelah timeout: {:?}",
        jobs
    );
    assert!(
        activity
            .iter()
            .any(|a| a.title == "Pertanyaan belum dijawab"),
        "activity belum dijawab tidak ada"
    );
    shutdown(&tx, &root);
}

#[test]
fn worker_jobs_chat_mode_posts_proactive_message_and_focuses_window() {
    let server = MockServer::start(|req| {
        if is_memory_extraction(req) {
            return mock_final("[]");
        }
        let text = last_user_text(req);
        if text.contains("mode: pesan proaktif") {
            return mock_final("Selamat pagi! Jangan lupa sarapan.");
        }
        mock_final("?")
    });
    let (paths, root) = temp_paths("jobs-chat");
    let mut cfg = test_config(server.port);
    cfg.jobs.open_window = true; // notify/sound/speak stay off; only focus counters are bumped
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );
    let (before, focus_before, show_before) = with_shared(&shared, |s| {
        (
            s.conversation.len(),
            s.focus_chat_request,
            s.window_show_request,
        )
    });
    let db = Database::open(&paths.db_file()).expect("buka db");
    let now_str = now_db_string();
    db.add_job(&due_job(
        "chat",
        "inbox",
        "Kirim pesan selamat pagi dan ingatkan sarapan",
        &now_str,
    ))
    .expect("insert chat job");
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle
                && s.conversation.len() >= before + 1
                && s.jobs.is_empty()
        }),
        "chat job tidak terkirim; conv={:?}",
        with_shared(&shared, |s| s.conversation.clone())
    );
    let (conv, focus_after, show_after, runs, inbox) = with_shared(&shared, |s| {
        (
            s.conversation.clone(),
            s.focus_chat_request,
            s.window_show_request,
            s.job_runs.clone(),
            s.inbox.clone(),
        )
    });
    // Exactly one assistant message; a scheduled proactive turn adds no fake user message.
    assert_eq!(conv.len(), before + 1, "conv: {:?}", conv);
    let last = conv.last().expect("balasan");
    assert_eq!(last.role, ChatRole::Assistant);
    assert_eq!(last.text, "Selamat pagi! Jangan lupa sarapan.");
    assert!(last.steps.is_empty());
    assert!(focus_after > focus_before, "focus_chat_request tidak naik");
    assert!(show_after > show_before, "window_show_request tidak naik");
    assert!(
        inbox.is_empty(),
        "mode chat tidak menulis Inbox: {:?}",
        inbox
    );
    let run = runs.first().expect("riwayat chat");
    assert_eq!(run.job_kind, "chat");
    assert_eq!(run.status, "ok");
    assert_eq!(
        run.detail.as_deref(),
        Some("Selamat pagi! Jangan lupa sarapan.")
    );
    shutdown(&tx, &root);
}

#[test]
fn worker_jobs_catch_up_runs_overdue_once_at_startup() {
    // No LLM call is needed for an inbox-mode reminder; mock answers anything.
    let server = MockServer::start(|_req| mock_final("?"));
    let (paths, root) = temp_paths("jobs-catchup");
    let past = (chrono::Local::now() - chrono::Duration::seconds(90))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    {
        let db = Database::open(&paths.db_file()).expect("buka db");
        db.add_job(&due_job("inbox", "inbox", "Pengingat terlewat", &past))
            .expect("insert overdue job");
    }
    let cfg = test_config(server.port);
    assert_eq!(cfg.jobs.catch_up_policy(), "once");
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.inbox.iter().any(|i| i.body == "Pengingat terlewat") && s.jobs.is_empty()
        }),
        "catch-up tidak jalan; inbox={:?} jobs={:?}",
        with_shared(&shared, |s| s.inbox.clone()),
        with_shared(&shared, |s| s.jobs.clone())
    );
    assert!(
        wait_until(&shared, Duration::from_secs(8), |s| s.job_runs.len() >= 1),
        "riwayat catch-up tidak ada"
    );
    let runs = with_shared(&shared, |s| s.job_runs.clone());
    let run = runs.first().expect("run catch-up");
    assert_eq!(run.status, "ok");
    assert!(run.late, "run catch-up harus late: {:?}", run);
    assert_eq!(run.triggered_by, "catch-up");
    assert_eq!(run.scheduled_for, past);
    shutdown(&tx, &root);
}

#[test]
fn worker_jobs_tools_create_edit_pause_snooze_and_run_now() {
    let server = MockServer::start(|req| {
        if is_memory_extraction(req) {
            return mock_final("[]");
        }
        if has_tool_result(req) {
            return mock_final("OK");
        }
        let text = last_user_text(req);
        if text.contains("buat jadwal") {
            return mock_tool(
                "j1",
                "buat_job",
                &json!({"prompt": "Minum air", "mode": "inbox", "daily_at": "07:00"}),
            );
        }
        if text.contains("tunda") {
            return mock_tool("j2", "ubah_job", &json!({"id": 1, "snooze_minutes": 10}));
        }
        if text.contains("jeda") {
            return mock_tool("j3", "ubah_job", &json!({"id": 1, "pause": true}));
        }
        if text.contains("lanjut") {
            return mock_tool("j4", "ubah_job", &json!({"id": 1, "resume": true}));
        }
        if text.contains("ganti jam") {
            return mock_tool("j5", "ubah_job", &json!({"id": 1, "daily_at": "08:00"}));
        }
        if text.contains("jalankan") {
            return mock_tool("j6", "jalankan_job", &json!({"id": 1}));
        }
        mock_final("?")
    });
    let (paths, root) = temp_paths("jobs-tools");
    let cfg = test_config(server.port);
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );

    // 1) buat_job: daily at 07:00, inbox mode.
    assert!(send_and_wait(&shared, &tx, "buat jadwal harian", 2));
    let job = with_shared(&shared, |s| s.jobs.clone()).pop().expect("job");
    assert_eq!(job.id, 1);
    assert_eq!(job.kind, "inbox");
    assert_eq!(job.schedule_kind, "daily");
    assert_eq!(job.at_time.as_deref(), Some("07:00"));
    assert!(
        job.next_run.ends_with("07:00:00"),
        "next_run: {}",
        job.next_run
    );
    assert!(
        job.schedule_desc.contains("setiap hari"),
        "{}",
        job.schedule_desc
    );
    let daily_next = job.next_run.clone();

    // 2) snooze 10 minutes -> next_run ~ now+10m; enabled.
    let now = chrono::Local::now();
    assert!(send_and_wait(&shared, &tx, "tunda 10 menit", 4));
    let job = with_shared(&shared, |s| s.jobs.clone()).pop().expect("job");
    let snoozed = chrono::NaiveDateTime::parse_from_str(&job.next_run, "%Y-%m-%d %H:%M:%S")
        .expect("parse next_run");
    let delta_m = (snoozed - now.naive_local()).num_minutes();
    assert!(
        (8..=11).contains(&delta_m),
        "snooze harus ~10 menit, dapat {} menit ({})",
        delta_m,
        job.next_run
    );
    assert_ne!(job.next_run, daily_next);
    assert!(job.enabled);

    // 3) pause -> disabled, next_run kept.
    let paused_next = job.next_run.clone();
    assert!(send_and_wait(&shared, &tx, "jeda job itu", 6));
    let job = with_shared(&shared, |s| s.jobs.clone()).pop().expect("job");
    assert!(!job.enabled, "job harus dijeda");
    assert_eq!(
        job.next_run, paused_next,
        "pause tidak boleh mengubah next_run"
    );

    // 4) resume -> enabled.
    assert!(send_and_wait(&shared, &tx, "lanjutkan job itu", 8));
    let job = with_shared(&shared, |s| s.jobs.clone()).pop().expect("job");
    assert!(job.enabled, "job harus aktif lagi");

    // 5) change schedule to 08:00 -> next_run is the next 08:00, at_time updated.
    assert!(send_and_wait(&shared, &tx, "ganti jam ke 8 pagi", 10));
    let job = with_shared(&shared, |s| s.jobs.clone()).pop().expect("job");
    assert_eq!(job.at_time.as_deref(), Some("08:00"));
    assert!(
        job.next_run.ends_with("08:00:00"),
        "next_run: {}",
        job.next_run
    );
    assert!(job.enabled);
    let next_after_change = job.next_run.clone();

    // 6) run now: runs an extra early occurrence; future schedule is kept.
    assert!(send_and_wait(&shared, &tx, "jalankan sekarang", 12));
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| {
            s.inbox.iter().any(|i| i.body == "Minum air") && s.job_runs.len() >= 1
        }),
        "run_now tidak masuk Inbox; inbox={:?} runs={:?}",
        with_shared(&shared, |s| s.inbox.clone()),
        with_shared(&shared, |s| s.job_runs.clone())
    );
    let (jobs, runs) = with_shared(&shared, |s| (s.jobs.clone(), s.job_runs.clone()));
    let job = jobs.first().expect("job berulang harus tetap ada");
    assert_eq!(
        job.next_run, next_after_change,
        "run now tidak boleh menggeser jadwal berikutnya"
    );
    let run = runs.first().expect("run manual");
    assert_eq!(run.job_kind, "inbox");
    assert_eq!(run.status, "ok");
    assert_eq!(run.triggered_by, "manual");
    shutdown(&tx, &root);
}

fn draft_from_job(job: &crate::state::JobInfo, nonce: u64) -> crate::state::JobDraft {
    crate::state::JobDraft {
        id: Some(job.id),
        prompt: job.prompt.clone(),
        kind: job.kind.clone(),
        deliver: job.deliver.clone(),
        schedule_kind: job.schedule_kind.clone(),
        at: if job.schedule_kind == "once" {
            job.next_run.chars().take(16).collect()
        } else {
            String::new()
        },
        in_secs: 0,
        interval_s: job.interval_s.unwrap_or(0),
        at_time: job.at_time.clone().unwrap_or_default(),
        weekdays: job.weekdays.clone(),
        month_day: job.month_day.unwrap_or(0),
        cron: job.cron.clone().unwrap_or_default(),
        until: job.until.clone().unwrap_or_default(),
        count: job.remaining.unwrap_or(0),
        notify: job.notify,
        sound: job.sound,
        speak: job.speak,
        open_window: job.open_window,
        enabled: job.enabled,
        nonce,
    }
}

#[test]
fn worker_jobs_ui_save_edit_duplicate_pause_snooze_and_history() {
    // No LLM call is needed: notify mode with alert flags off only writes Inbox.
    let server = MockServer::start(|_req| mock_final("?"));
    let (paths, root) = temp_paths("jobs-ui");
    let cfg = test_config(server.port);
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );

    // 1) SaveJob create: notify, daily 07:00.
    let draft = crate::state::JobDraft {
        prompt: "Minum air".into(),
        kind: "notify".into(),
        deliver: "inbox".into(),
        schedule_kind: "daily".into(),
        at: String::new(),
        in_secs: 0,
        interval_s: 0,
        at_time: "07:00".into(),
        weekdays: vec![],
        month_day: 0,
        cron: String::new(),
        until: String::new(),
        count: 0,
        notify: None,
        sound: None,
        speak: None,
        open_window: None,
        enabled: true,
        nonce: 1,
        id: None,
    };
    let _ = tx.send(BackendMsg::SaveJob(draft));
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| {
            s.job_save_result
                .as_ref()
                .map(|r| r.nonce == 1 && r.ok)
                .unwrap_or(false)
                && s.jobs.len() == 1
        }),
        "SaveJob create gagal: result={:?} jobs={:?}",
        with_shared(&shared, |s| s.job_save_result.clone()),
        with_shared(&shared, |s| s.jobs.clone())
    );
    let job = with_shared(&shared, |s| s.jobs[0].clone());
    assert_eq!(job.id, 1);
    assert_eq!(job.kind, "notify");
    assert_eq!(job.schedule_kind, "daily");
    assert_eq!(job.at_time.as_deref(), Some("07:00"));
    assert!(
        job.next_run.ends_with("07:00:00"),
        "next_run: {}",
        job.next_run
    );
    let original_next = job.next_run.clone();

    // 2) Edit prompt only: schedule/next_run preserved.
    let mut edit = draft_from_job(&job, 2);
    edit.prompt = "Minum air 2 gelas".into();
    let _ = tx.send(BackendMsg::SaveJob(edit));
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| {
            s.job_save_result
                .as_ref()
                .map(|r| r.nonce == 2 && r.ok)
                .unwrap_or(false)
                && s.jobs[0].prompt == "Minum air 2 gelas"
        }),
        "SaveJob edit gagal: result={:?}",
        with_shared(&shared, |s| s.job_save_result.clone())
    );
    let job = with_shared(&shared, |s| s.jobs[0].clone());
    assert_eq!(
        job.next_run, original_next,
        "edit prompt tidak boleh menggeser jadwal"
    );

    // 3) Invalid: weekly without weekdays -> inline error; job unchanged.
    let mut bad = draft_from_job(&job, 3);
    bad.id = None;
    bad.prompt = "Job invalid".into();
    bad.schedule_kind = "weekly".into();
    bad.at_time = "08:00".into();
    bad.weekdays = vec![];
    bad.nonce = 3;
    let _ = tx.send(BackendMsg::SaveJob(bad));
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| {
            s.job_save_result
                .as_ref()
                .map(|r| r.nonce == 3 && !r.ok)
                .unwrap_or(false)
        }),
        "validasi weekly kosong tidak menolak"
    );
    let res = with_shared(&shared, |s| s.job_save_result.clone()).unwrap();
    assert!(
        res.error.to_lowercase().contains("hari"),
        "error: {}",
        res.error
    );
    assert_eq!(
        with_shared(&shared, |s| s.jobs.len()),
        1,
        "job invalid tidak boleh tersimpan"
    );

    // 4) Invalid: past once time -> inline error.
    let mut past = draft_from_job(&job, 4);
    past.id = None;
    past.prompt = "Job lewat".into();
    past.schedule_kind = "once".into();
    past.at = "2020-01-01 00:00".into();
    past.at_time = String::new();
    past.nonce = 4;
    let _ = tx.send(BackendMsg::SaveJob(past));
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| {
            s.job_save_result
                .as_ref()
                .map(|r| r.nonce == 4 && !r.ok)
                .unwrap_or(false)
        }),
        "waktu lampau tidak ditolak"
    );
    let res = with_shared(&shared, |s| s.job_save_result.clone()).unwrap();
    assert!(res.error.contains("lewat"), "error: {}", res.error);

    // 5) Snooze 60s from the UI message.
    let before_snooze = with_shared(&shared, |s| s.jobs[0].next_run.clone());
    let _ = tx.send(BackendMsg::SnoozeJob { id: 1, seconds: 60 });
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| {
            s.jobs[0].next_run != before_snooze && s.jobs[0].enabled
        }),
        "SnoozeJob gagal: {:?}",
        with_shared(&shared, |s| s.jobs.clone())
    );

    // 6) Pause + resume from the UI messages.
    let _ = tx.send(BackendMsg::SetJobEnabled {
        id: 1,
        enabled: false,
    });
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| !s.jobs[0].enabled),
        "pause gagal"
    );
    let _ = tx.send(BackendMsg::SetJobEnabled {
        id: 1,
        enabled: true,
    });
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| s.jobs[0].enabled),
        "resume gagal"
    );

    // 7) Duplicate -> second job with "(salinan)".
    let _ = tx.send(BackendMsg::DuplicateJob(1));
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| s.jobs.len() == 2),
        "duplicate gagal: {:?}",
        with_shared(&shared, |s| s.jobs.clone())
    );
    let jobs = with_shared(&shared, |s| s.jobs.clone());
    let dup = jobs.iter().find(|j| j.id != 1).expect("job duplikat");
    assert!(
        dup.prompt.ends_with("(salinan)"),
        "prompt duplikat: {}",
        dup.prompt
    );
    let dup_id = dup.id;

    // 8) Run now from UI -> Inbox + manual history entry.
    let _ = tx.send(BackendMsg::RunJob(1));
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| {
            s.inbox.iter().any(|i| i.body == "Minum air 2 gelas")
                && s.job_runs.iter().any(|r| r.triggered_by == "manual")
        }),
        "RunJob UI gagal: inbox={:?} runs={:?}",
        with_shared(&shared, |s| s.inbox.clone()),
        with_shared(&shared, |s| s.job_runs.clone())
    );
    let run = with_shared(&shared, |s| s.job_runs[0].clone());
    assert_eq!(run.job_kind, "notify");
    assert_eq!(run.status, "ok");
    assert_eq!(run.triggered_by, "manual");

    // 9) Clear history + delete duplicate.
    let _ = tx.send(BackendMsg::ClearJobHistory);
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| s.job_runs.is_empty()),
        "ClearJobHistory gagal"
    );
    let _ = tx.send(BackendMsg::DeleteJob(dup_id));
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| s.jobs.len() == 1),
        "DeleteJob gagal"
    );
    shutdown(&tx, &root);
}

#[test]
fn worker_jobs_notify_opens_chat_when_configured_and_catch_up_skip_policy() {
    // Part A: notify mode with open_window=true (other alert flags off) adds a
    // chat reminder and bumps focus, while staying silent (no TTS/notify/sound).
    let server = MockServer::start(|_req| mock_final("?"));
    let (paths, root) = temp_paths("jobs-notify-open");
    let mut cfg = test_config(server.port);
    cfg.jobs.open_window = true;
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );
    let (before, focus_before) =
        with_shared(&shared, |s| (s.conversation.len(), s.focus_chat_request));
    {
        let db = Database::open(&paths.db_file()).expect("buka db");
        let now_str = now_db_string();
        db.add_job(&due_job("notify", "inbox", "Matikan kompor", &now_str))
            .expect("insert notify job");
    }
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.conversation.len() >= before + 1
                && s.inbox.iter().any(|i| i.body == "Matikan kompor")
                && s.state == AssistantState::Idle
        }),
        "notify open-window tidak jalan; conv={:?}",
        with_shared(&shared, |s| s.conversation.clone())
    );
    let (conv, focus_after, activity) = with_shared(&shared, |s| {
        (
            s.conversation.clone(),
            s.focus_chat_request,
            s.activity.clone(),
        )
    });
    let last = conv.last().expect("chat pengingat");
    assert!(
        last.text.contains("Pengingat:") && last.text.contains("Matikan kompor"),
        "chat pengingat: {}",
        last.text
    );
    assert!(focus_after > focus_before, "focus_chat_request tidak naik");
    assert_eq!(conv.len(), before + 1, "hanya 1 pesan pengingat");
    assert!(
        !activity.iter().any(|a| a.kind == ActivityKind::Tts),
        "TTS off di test_config; tidak boleh ada activity TTS"
    );
    shutdown(&tx, &root);

    // Part B: catch-up policy "skip" records overdue jobs as missed, does not
    // fire them, advances/deletes them and notes it in the Inbox.
    let server = MockServer::start(|_req| mock_final("?"));
    let (paths, root) = temp_paths("jobs-catchup-skip");
    let past = (chrono::Local::now() - chrono::Duration::seconds(120))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    {
        let db = Database::open(&paths.db_file()).expect("buka db");
        db.add_job(&due_job("inbox", "inbox", "Pengingat terlewat", &past))
            .expect("insert overdue job");
    }
    let mut cfg = test_config(server.port);
    cfg.jobs.catch_up = "skip".into();
    assert_eq!(cfg.jobs.catch_up_policy(), "skip");
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.jobs.is_empty()
                && s.job_runs.iter().any(|r| r.status == "missed")
                && s.inbox.iter().any(|i| i.title.contains("Job terlewat"))
        }),
        "catch-up skip tidak jalan; jobs={:?} runs={:?} inbox={:?}",
        with_shared(&shared, |s| s.jobs.clone()),
        with_shared(&shared, |s| s.job_runs.clone()),
        with_shared(&shared, |s| s.inbox.clone())
    );
    let (inbox, runs) = with_shared(&shared, |s| (s.inbox.clone(), s.job_runs.clone()));
    assert!(
        !inbox.iter().any(|i| i.body == "Pengingat terlewat"),
        "job terlewat tidak boleh dijalankan pada policy skip: {:?}",
        inbox
    );
    let run = runs.first().expect("run missed");
    assert_eq!(run.status, "missed");
    assert!(run.late);
    assert_eq!(run.triggered_by, "catch-up");
    assert!(run.scheduled_for == past);
    shutdown(&tx, &root);
}

#[test]
fn worker_memory_deletes_and_adds_are_serviced_while_turn_busy() {
    // Reproduces the "Delete in Memory does nothing until I close and reopen
    // the dashboard" report: the worker used to queue DeleteFact/AddFact while
    // an LLM/TTS/recording wait was in progress, so the Memory list stayed
    // stale until the turn finished. Memory/inbox UI mutations are now
    // serviced immediately from pump_control, and the UI also hides the row
    // optimistically.
    let server = MockServer::start(|req| {
        if is_memory_extraction(req) {
            return mock_final("[]");
        }
        let text = last_user_text(req);
        if text.contains("lambat") {
            std::thread::sleep(Duration::from_millis(2200));
            return mock_final("Selesai lambat.");
        }
        mock_final("?")
    });
    let (paths, root) = temp_paths("memory-busy");
    let id = {
        let db = Database::open(&paths.db_file()).expect("buka db");
        assert!(db
            .add_fact("Fakta uji yang akan dihapus saat sibuk")
            .unwrap());
        db.list_facts().expect("list facts")[0].id
    };
    let cfg = test_config(server.port);
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle
                && !s.skills.is_empty()
                && s.facts.iter().any(|f| f.id == id)
        }),
        "worker tidak siap / fakta awal tidak termuat"
    );

    // Start a slow foreground turn (mock LLM sleeps ~2.2 s).
    let t0 = std::time::Instant::now();
    let _ = tx.send(BackendMsg::UserText {
        text: "Jawab lambat ya".into(),
        speak: false,
    });
    assert!(
        wait_until(&shared, Duration::from_secs(5), |s| {
            s.state == AssistantState::Thinking
        }),
        "turn lambat tidak mulai; state={:?}",
        with_shared(&shared, |s| s.state)
    );

    // DeleteFact must be processed immediately, well before the slow turn ends.
    let _ = tx.send(BackendMsg::DeleteFact(id));
    assert!(
        wait_until(&shared, Duration::from_millis(1200), |s| {
            s.facts.iter().all(|f| f.id != id)
        }),
        "DeleteFact tidak diproses saat turn sibuk; elapsed={:?} state={:?} facts={:?}",
        t0.elapsed(),
        with_shared(&shared, |s| s.state),
        with_shared(&shared, |s| s.facts.clone())
    );
    assert!(
        t0.elapsed() < Duration::from_millis(1700),
        "delete harus selesai sebelum turn lambat selesai (elapsed {:?})",
        t0.elapsed()
    );

    // AddFact during the same busy turn must also be immediate.
    let _ = tx.send(BackendMsg::AddFact("Fakta baru saat sibuk".into()));
    assert!(
        wait_until(&shared, Duration::from_millis(1200), |s| {
            s.facts.iter().any(|f| f.content == "Fakta baru saat sibuk")
        }),
        "AddFact tidak diproses saat turn sibuk; elapsed={:?}",
        t0.elapsed()
    );

    // The slow turn still completes normally after servicing the UI mutations.
    assert!(
        wait_until(&shared, Duration::from_secs(12), |s| {
            s.state == AssistantState::Idle
                && s.conversation.iter().any(|m| m.text == "Selesai lambat.")
        }),
        "turn lambat tidak selesai; conv={:?}",
        with_shared(&shared, |s| s.conversation.clone())
    );
    let db = Database::open(&paths.db_file()).expect("buka db");
    let contents: Vec<String> = db
        .list_facts()
        .expect("list facts")
        .into_iter()
        .map(|f| f.content)
        .collect();
    assert!(
        !contents.iter().any(|c| c.contains("akan dihapus")),
        "fakta yang dihapus masih ada di DB: {:?}",
        contents
    );
    assert!(
        contents.iter().any(|c| c == "Fakta baru saat sibuk"),
        "fakta baru tidak ada di DB: {:?}",
        contents
    );
    shutdown(&tx, &root);
}

// ── extra integration tests ─────────────────────────────────────────────────

/// Minimal GET-only HTTP server returning a fixed HTML body.
struct StaticHttp {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl StaticHttp {
    fn start(body: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind static http");
        let port = listener.local_addr().expect("local_addr").port();
        listener.set_nonblocking(true).ok();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle = thread::spawn(move || {
            while !stop2.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for StaticHttp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn worker_web_fetch_fallback_and_sistem_info() {
    let html = r#"<!doctype html><html><head><title>Halaman Uji Xyrion</title><style>body{color:red}</style><script>alert('xss')</script></head><body><h1>Halo dari halaman uji</h1><p>Ini <b>paragraf</b> pertama.</p><p>Paragraf kedua.</p></body></html>"#;
    let site = StaticHttp::start(html);
    let fetch_url = format!("http://127.0.0.1:{}/", site.port);
    let server = MockServer::start(move |req| {
        if is_memory_extraction(req) {
            return mock_final("[]");
        }
        if has_tool_result(req) {
            let tr = tool_results(req).join("\n");
            if tr.contains("Host:") && tr.contains("Memori:") && tr.contains("Disk") {
                return mock_final("Info sistem sudah dicek.");
            }
            if tr.contains("Halo dari halaman uji")
                && tr.contains("DATA TIDAK TEPERCAYA")
                && !tr.contains("alert('xss')")
                && !tr.contains("<script")
                && !tr.contains("color:red")
            {
                return mock_final("Halaman berhasil diambil.");
            }
            return mock_final("(hasil tool tidak sesuai)");
        }
        let text = last_user_text(req);
        if text.contains("info sistem") {
            return mock_tool("call_sys", "sistem_info", &json!({}));
        }
        mock_tool("call_fetch", "web_fetch", &json!({"url": fetch_url}))
    });
    let (paths, root) = temp_paths("webfetch");
    let cfg = test_config(server.port); // mcp.servers = [] -> builtin fallback path
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );

    assert!(
        send_and_wait(&shared, &tx, "ambil halaman web itu", 2),
        "turn web_fetch fallback gagal"
    );
    let (conv, activity) = with_shared(&shared, |s| (s.conversation.clone(), s.activity.clone()));
    assert_eq!(conv.last().unwrap().text, "Halaman berhasil diambil.");
    assert_eq!(conv.last().unwrap().steps, vec!["web_fetch".to_string()]);
    let web_act = activity
        .iter()
        .find(|a| a.kind == ActivityKind::Web && a.title == "web_fetch")
        .expect("activity web_fetch tidak ada");
    assert!(web_act.ok, "web_fetch fallback harus ok: {:?}", web_act);
    let detail = web_act.detail.clone().unwrap_or_default();
    assert!(detail.contains("Halo dari halaman uji"), "detail: {detail}");
    assert!(
        detail.contains("DATA TIDAK TEPERCAYA"),
        "catatan untrusted hilang: {detail}"
    );
    assert!(
        !detail.contains("<script"),
        "script harus dibuang: {detail}"
    );
    assert!(
        !detail.contains("alert('xss')"),
        "isi script bocor: {detail}"
    );

    assert!(
        send_and_wait(&shared, &tx, "cek info sistem", 4),
        "turn sistem_info gagal"
    );
    let (conv, activity) = with_shared(&shared, |s| (s.conversation.clone(), s.activity.clone()));
    assert_eq!(conv.last().unwrap().text, "Info sistem sudah dicek.");
    assert_eq!(conv.last().unwrap().steps, vec!["sistem_info".to_string()]);
    let sys_act = activity
        .iter()
        .find(|a| a.kind == ActivityKind::System && a.title == "sistem_info")
        .expect("activity sistem_info tidak ada");
    assert!(sys_act.ok, "sistem_info harus ok: {:?}", sys_act);
    let detail = sys_act.detail.clone().unwrap_or_default();
    assert!(detail.contains("Host:"), "detail sistem_info: {detail}");
    assert!(detail.contains("Memori:"), "detail sistem_info: {detail}");
    assert!(detail.contains("Baterai:"), "detail sistem_info: {detail}");
    assert!(detail.contains("Disk"), "detail sistem_info: {detail}");

    shutdown(&tx, &root);
}

#[test]
fn worker_start_listening_without_audio_is_handled() {
    // The voice pipeline needs a microphone + Whisper model; on machines without
    // them the backend must report an Error activity + toast and return to Idle.
    let server = MockServer::start(|_req| mock_final("tidak dipakai"));
    let (paths, root) = temp_paths("listen");
    let cfg = test_config(server.port);
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );
    let _ = tx.send(BackendMsg::StartListening);
    let done = wait_until(&shared, Duration::from_secs(30), |s| {
        s.state == AssistantState::Idle
            && s.activity.iter().any(|a| {
                matches!(
                    a.kind,
                    ActivityKind::Wake
                        | ActivityKind::Stt
                        | ActivityKind::Error
                        | ActivityKind::Llm
                ) && a.title != "Sesi suara dimulai"
                    || (a.kind == ActivityKind::Error)
            })
    });
    assert!(
        done,
        "StartListening tidak selesai / state tidak kembali ke Idle"
    );
    let (state, activity, toasts, conv) = with_shared(&shared, |s| {
        (
            s.state,
            s.activity.clone(),
            s.toasts.clone(),
            s.conversation.clone(),
        )
    });
    assert_eq!(state, AssistantState::Idle, "state harus kembali Idle");
    let wake = activity
        .iter()
        .find(|a| a.kind == ActivityKind::Wake && a.title == "Sesi suara dimulai")
        .expect("activity Wake (sesi suara dimulai) tidak ada");
    assert!(wake.ok);
    let errs: Vec<_> = activity
        .iter()
        .filter(|a| a.kind == ActivityKind::Error)
        .collect();
    if errs.is_empty() {
        // Audio + Whisper available: a voice turn ran (or silence was detected).
        eprintln!(
            "(audio tersedia; StartListening berjalan tanpa error, {} pesan chat)",
            conv.len()
        );
    } else {
        eprintln!("StartListening error ditangani: {}", errs[0].summary);
        assert!(
            toasts.iter().any(|t| t.error),
            "error StartListening harus memunculkan toast error"
        );
        assert!(
            activity.iter().any(|a| a.kind == ActivityKind::Stt) || errs[0].title != "Rekam gagal",
            "tidak ada jejak STT/error yang jelas"
        );
    }
    shutdown(&tx, &root);
}

#[test]
#[ignore = "butuh jaringan + binary MCP donsetch/bladebro"]
fn mcp_real_servers_handshake_and_web_fetch() {
    use crate::backend::mcp::McpManager;
    if crate::backend::proc::resolve_binary("donsetch").is_none()
        || crate::backend::proc::resolve_binary("bladebro").is_none()
    {
        eprintln!("SKIP: binary MCP donsetch/bladebro tidak lengkap");
        return;
    }
    let cfg = Config::default().mcp;
    let mut mgr = McpManager::new();
    let tools = mgr.llm_tools(&cfg);
    assert!(
        mgr.is_connected("donsetch"),
        "donsetch tidak terhubung: {:?}",
        mgr.last_error("donsetch")
    );
    assert!(
        mgr.is_connected("bladebro"),
        "bladebro tidak terhubung: {:?}",
        mgr.last_error("bladebro")
    );
    let names: Vec<String> = tools.iter().map(|t| t.llm_name.clone()).collect();
    for n in [
        "browser_act",
        "browser_see",
        "browser_run",
        "browser_state",
        "browser_vision",
    ] {
        assert!(
            names.contains(&n.to_string()),
            "tool MCP hilang: {n}; dapat {names:?}"
        );
    }
    for t in &tools {
        assert!(
            t.description.chars().count() <= 501,
            "deskripsi {} terlalu panjang: {}",
            t.llm_name,
            t.description.chars().count()
        );
        assert!(t.input_schema.get("type").and_then(|x| x.as_str()) == Some("object"));
    }
    assert!(
        !names
            .iter()
            .any(|n| n == "web_search" || n == "web_fetch" || n == "web_crawl"),
        "web_* builtin tidak boleh diduplikasi: {names:?}"
    );
    // Real call through donsetch MCP (network required).
    let text = mgr
        .call(
            &cfg,
            "donsetch",
            "web_fetch",
            &json!({"url": "https://example.com", "max_chars": 3000}),
            Duration::from_secs(70),
        )
        .unwrap_or_else(|e| panic!("panggilan donsetch web_fetch gagal: {e}"));
    assert!(!text.trim().is_empty(), "hasil donsetch kosong");
    assert!(
        text.to_ascii_lowercase().contains("example"),
        "hasil donsetch tidak terduga: {}",
        text.chars().take(300).collect::<String>()
    );
    eprintln!(
        "donsetch web_fetch OK: {}",
        text.chars().take(160).collect::<String>()
    );
    // Unknown tool routes to None.
    assert!(mgr
        .call_llm_tool(&cfg, "tidak_ada_tool", &json!({}), Duration::from_secs(5))
        .is_none());
    // Reconnect after reset (SettingsChanged drops clients).
    mgr.reset();
    assert!(!mgr.is_connected("donsetch"));
    let tools2 = mgr.llm_tools(&cfg);
    assert!(
        mgr.is_connected("donsetch") && mgr.is_connected("bladebro"),
        "reconnect gagal"
    );
    assert_eq!(tools2.len(), tools.len());
}

#[test]
#[ignore = "butuh jaringan"]
fn web_fallback_real_network() {
    use crate::backend::tools::web;
    let page = web::fallback_fetch("https://example.com").expect("fallback_fetch example.com");
    assert!(
        page.contains("Example Domain") || page.to_ascii_lowercase().contains("example"),
        "halaman tidak terduga: {}",
        page.chars().take(300).collect::<String>()
    );
    eprintln!(
        "fallback_fetch OK: {}",
        page.chars().take(160).collect::<String>()
    );
    match web::fallback_search("OpenAI", 3) {
        Ok(res) => {
            assert!(!res.trim().is_empty());
            eprintln!(
                "fallback_search OK: {}",
                res.chars().take(300).collect::<String>()
            );
        }
        Err(e) => eprintln!("fallback_search gagal (mungkin DuckDuckGo memblokir): {e}"),
    }
}

#[test]
fn worker_catatan_ingat_lupa_clipboard_tools() {
    use std::sync::Mutex;
    let note_id: Arc<Mutex<Option<i64>>> = Arc::new(Mutex::new(None));
    let note_id_handler = note_id.clone();
    let server = MockServer::start(move |req| {
        if is_memory_extraction(req) {
            return mock_final("[]");
        }
        if has_tool_result(req) {
            let tr = tool_results(req).join("\n");
            let text = last_user_text(req);
            if text.contains("lihat catatan") {
                if tr.contains("Belanja") && tr.contains("Beli kopi") {
                    return mock_final("Ada 1 catatan.");
                }
                return mock_final("(daftar catatan tidak sesuai)");
            }
            if text.contains("cari catatan") {
                if tr.contains("Belanja") {
                    return mock_final("Ketemu catatan Belanja.");
                }
                return mock_final("(pencarian catatan tidak sesuai)");
            }
            if text.contains("lupa") {
                if tr.contains("Dihapus 1 fakta") {
                    return mock_final("Fakta dihapus.");
                }
                return mock_final("(lupa tidak menghapus)");
            }
            if text.contains("hapus catatan") {
                if tr.contains("dihapus") {
                    return mock_final("Catatan dihapus.");
                }
                return mock_final("(hapus catatan gagal)");
            }
            if text.contains("clipboard") {
                // Either a value or a clear error is fine; the tool must not panic.
                return mock_final("Clipboard dicek.");
            }
            return mock_final("Selesai.");
        }
        let text = last_user_text(req);
        if text.contains("lihat catatan") {
            return mock_tool("c1", "catatan", &json!({"action": "list"}));
        }
        if text.contains("cari catatan") {
            return mock_tool(
                "c2",
                "catatan",
                &json!({"action": "search", "query": "kopi"}),
            );
        }
        if text.contains("ingat") {
            return mock_tool("c3", "ingat", &json!({"content": "User suka kopi hitam"}));
        }
        if text.contains("lupa") {
            return mock_tool("c4", "lupa", &json!({"content": "kopi"}));
        }
        if text.contains("hapus catatan") {
            let id = *note_id_handler.lock().unwrap_or_else(|p| p.into_inner());
            return mock_tool(
                "c5",
                "catatan",
                &json!({"action": "delete", "id": id.unwrap_or(1)}),
            );
        }
        if text.contains("clipboard") {
            return mock_tool("c6", "clipboard", &json!({"action": "get"}));
        }
        mock_tool(
            "c0",
            "catatan",
            &json!({"action": "add", "title": "Belanja", "body": "Beli kopi"}),
        )
    });
    let (paths, root) = temp_paths("notes");
    let cfg = test_config(server.port);
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );
    let db = Database::open(&paths.db_file()).expect("buka db");

    // catatan add
    assert!(
        send_and_wait(&shared, &tx, "catat belanja", 2),
        "catatan add gagal"
    );
    let (conv, notes) = with_shared(&shared, |s| (s.conversation.clone(), s.notes.clone()));
    assert_eq!(conv.last().unwrap().text, "Selesai.");
    assert_eq!(conv.last().unwrap().steps, vec!["catatan".to_string()]);
    assert_eq!(notes.len(), 1, "shared.notes harus ter-update");
    assert_eq!(notes[0].title, "Belanja");
    assert_eq!(notes[0].body, "Beli kopi");
    *note_id.lock().unwrap_or_else(|p| p.into_inner()) = Some(notes[0].id);

    // catatan list
    assert!(
        send_and_wait(&shared, &tx, "lihat catatan", 4),
        "catatan list gagal"
    );
    let conv = with_shared(&shared, |s| s.conversation.clone());
    assert_eq!(conv.last().unwrap().text, "Ada 1 catatan.");

    // catatan search
    assert!(
        send_and_wait(&shared, &tx, "cari catatan kopi", 6),
        "catatan search gagal"
    );
    let conv = with_shared(&shared, |s| s.conversation.clone());
    assert_eq!(conv.last().unwrap().text, "Ketemu catatan Belanja.");

    // ingat -> shared.facts + Memory activity
    assert!(
        send_and_wait(&shared, &tx, "tolong ingat itu", 8),
        "ingat gagal"
    );
    let (facts, activity) = with_shared(&shared, |s| (s.facts.clone(), s.activity.clone()));
    assert_eq!(facts.len(), 1, "fakta tidak tersimpan");
    assert_eq!(facts[0].content, "User suka kopi hitam");
    assert!(
        activity
            .iter()
            .any(|a| a.kind == ActivityKind::Memory && a.title == "Fakta diingat"),
        "activity Fakta diingat tidak ada"
    );
    let db_facts = db.list_facts().expect("db facts");
    assert_eq!(db_facts.len(), 1);

    // lupa by text -> removed from DB + shared
    assert!(
        send_and_wait(&shared, &tx, "lupa fakta kopi", 10),
        "lupa gagal"
    );
    let (facts, activity) = with_shared(&shared, |s| (s.facts.clone(), s.activity.clone()));
    assert!(
        facts.is_empty(),
        "fakta tidak terhapus dari shared: {:?}",
        facts
    );
    assert!(
        db.list_facts().expect("db facts").is_empty(),
        "fakta tidak terhapus dari DB"
    );
    assert!(
        activity
            .iter()
            .any(|a| a.kind == ActivityKind::Memory && a.title == "Fakta dihapus"),
        "activity Fakta dihapus tidak ada"
    );

    // catatan delete -> DB + shared notes empty
    assert!(
        send_and_wait(&shared, &tx, "hapus catatan belanja", 12),
        "catatan delete gagal"
    );
    let (conv, notes) = with_shared(&shared, |s| (s.conversation.clone(), s.notes.clone()));
    assert_eq!(conv.last().unwrap().text, "Catatan dihapus.");
    assert!(notes.is_empty(), "catatan tidak terhapus dari shared");
    assert!(
        db.list_notes().expect("db notes").is_empty(),
        "catatan tidak terhapus dari DB"
    );

    // clipboard get: works (Wayland clipboard) or fails with a clear error; never panics.
    assert!(
        send_and_wait(&shared, &tx, "cek clipboard", 14),
        "tool clipboard gagal/panic"
    );
    let (conv, activity) = with_shared(&shared, |s| (s.conversation.clone(), s.activity.clone()));
    assert_eq!(conv.last().unwrap().text, "Clipboard dicek.");
    let clip = activity
        .iter()
        .find(|a| a.title == "clipboard")
        .expect("activity clipboard tidak ada");
    let detail = clip.detail.clone().unwrap_or_default();
    assert!(
        detail.contains("wl-paste") || detail.contains("clipboard") || detail.contains("Clipboard"),
        "detail clipboard tidak informatif: {detail}"
    );
    eprintln!("clipboard get -> ok={} summary={}", clip.ok, clip.summary);

    shutdown(&tx, &root);
}

// ── v0.2: structured final answer, artifacts, thinking, context budget ──────

fn mock_final_with_reasoning(content: &str, reasoning: &str) -> Value {
    json!({
        "model": "mock-model",
        "choices": [{
            "message": {
                "role": "assistant",
                "content": content,
                "reasoning_content": reasoning
            },
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": 20, "completion_tokens": 9 }
    })
}

#[test]
fn parse_final_answer_json_fences_and_fallbacks() {
    use crate::backend::worker::{artifact_title, parse_final_answer};

    // Plain text (mock tests / non-compliant models): falls back to raw text.
    let plain = parse_final_answer("Halo dunia, apa kabar?");
    assert_eq!(plain.display, "Halo dunia, apa kabar?");
    assert_eq!(
        plain.speech,
        crate::voice::sanitize_for_tts("Halo dunia, apa kabar?")
    );
    assert_eq!(plain.lang, "");
    assert!(!plain.show);

    // Fenced JSON (```json ... ```) with all fields.
    let fenced = parse_final_answer(
        "```json\n{\"speech\":\"Hai!\",\"display\":\"# Halo\\n\\nIsi **tebal**\",\"lang\":\"id\",\"show\":true}\n```",
    );
    assert_eq!(fenced.speech, "Hai!");
    assert_eq!(fenced.display, "# Halo\n\nIsi **tebal**");
    assert_eq!(fenced.lang, "id");
    assert!(fenced.show);

    // Prose before/after the JSON object, plus braces inside a string.
    let prose = parse_final_answer(
        "Berikut jawabannya:\n{\"speech\":\"Ada {kurung} di sini.\",\"display\":\"Isi {x} dan **y**.\",\"lang\":\"id\"}\nSemoga membantu.",
    );
    assert_eq!(prose.speech, "Ada {kurung} di sini.");
    assert_eq!(prose.display, "Isi {x} dan **y**.");
    assert_eq!(prose.lang, "id");
    assert!(!prose.show);

    // Empty display is filled from speech.
    let filled_display = parse_final_answer("{\"speech\":\"Halo dari suara\",\"display\":\"\"}");
    assert_eq!(filled_display.speech, "Halo dari suara");
    assert_eq!(filled_display.display, "Halo dari suara");
    assert!(!filled_display.show);

    // Empty speech is filled from the sanitized display.
    let filled_speech = parse_final_answer(
        "{\"speech\":\"\",\"display\":\"## Halo\\n\\nIni **penting**.\",\"lang\":\"id\"}",
    );
    assert_eq!(filled_speech.display, "## Halo\n\nIni **penting**.");
    assert!(!filled_speech.speech.is_empty());
    assert_eq!(
        filled_speech.speech,
        crate::voice::sanitize_for_tts("## Halo\n\nIni **penting**.")
    );

    // String "true" for show is accepted.
    let show_str = parse_final_answer("{\"speech\":\"A\",\"display\":\"B\",\"show\":\"true\"}");
    assert!(show_str.show);

    // Invalid JSON falls back to raw text.
    let broken = parse_final_answer("{rusak sekali");
    assert_eq!(broken.display, "{rusak sekali");
    assert_eq!(
        broken.speech,
        crate::voice::sanitize_for_tts("{rusak sekali")
    );
    assert_eq!(broken.lang, "");
    assert!(!broken.show);

    // Foreign JSON (not a final-answer object) must not be swallowed.
    let foreign = parse_final_answer("{\"foo\":\"bar\"}");
    assert_eq!(foreign.display, "{\"foo\":\"bar\"}");

    // Artifact window title: first heading, else first line, capped at 40 chars.
    assert_eq!(
        artifact_title("# Laporan Mingguan\n\nIsi"),
        "Laporan Mingguan"
    );
    assert_eq!(
        artifact_title("```mermaid\ngraph TD\n```\n# Judul"),
        "Judul"
    );
    let long = "x".repeat(80);
    assert_eq!(artifact_title(&long).chars().count(), 40);
}

#[test]
fn history_trimming_respects_context_window() {
    use crate::backend::llm::OutgoingMessage;
    use crate::backend::worker::trim_history_msgs;

    let make_history = || -> Vec<OutgoingMessage> {
        (0..5)
            .map(|i| OutgoingMessage::user(format!("{}{}", i, "a".repeat(79))))
            .collect()
    };
    let history = make_history();
    let system = "s".repeat(40); // estimate: 40/4 + 4 = 14
    let user = "u".repeat(40); // 14
    let output_tokens = 50usize;

    // Unknown context window: history is untouched.
    let all = trim_history_msgs(&history, &system, &user, &[], output_tokens, 0);
    assert_eq!(all.len(), 5);

    // 150 - 50 (output) - 14 (system) - 14 (current user) = 72 → three 24-token messages.
    let trimmed = trim_history_msgs(&history, &system, &user, &[], output_tokens, 150);
    assert_eq!(trimmed.len(), 3, "harus menyisakan 3 pesan terbaru");
    assert_eq!(trimmed[0].content, history[2].content.clone());
    assert_eq!(trimmed[2].content, history[4].content.clone());

    // Tool/assistant turn messages count against the budget too:
    // 150 - 50 - 14 - 14 - 24 = 48 → two messages.
    let turn = vec![OutgoingMessage::assistant("t".repeat(80), None)];
    let trimmed_turn = trim_history_msgs(&history, &system, &user, &turn, output_tokens, 150);
    assert_eq!(trimmed_turn.len(), 2);
    assert_eq!(trimmed_turn[0].content, history[3].content.clone());
    assert_eq!(trimmed_turn[1].content, history[4].content.clone());

    // Window smaller than the fixed part: history is dropped, never system/user/output.
    let none = trim_history_msgs(&history, &system, &user, &[], output_tokens, 50);
    assert!(none.is_empty());
}

#[test]
fn worker_structured_answer_artifacts_thinking_and_tampilkan() {
    let server = MockServer::start(|req| {
        if has_tool_result(req) {
            let tr = tool_results(req).join("\n");
            if tr.contains("Ditampilkan di jendela: Diagram") {
                return mock_final(
                    "{\"speech\":\"Diagramnya sudah kubuka ya.\",\"display\":\"### Diagram\\n\\nSudah ditampilkan.\",\"lang\":\"id\",\"show\":false}",
                );
            }
            return mock_final("(hasil tampilkan tidak sesuai)");
        }
        let text = last_user_text(req);
        if text.contains("diagram") {
            return mock_tool(
                "t1",
                "tampilkan",
                &json!({
                    "title": "Diagram",
                    "content": "graph TD\n  A[Start] --> B[Selesai]",
                    "format": "mermaid"
                }),
            );
        }
        mock_final_with_reasoning(
            "{\"speech\":\"Halo dari Xyrion.\",\"display\":\"# Halo\\n\\nIni **jawaban** lengkap.\",\"lang\":\"id\",\"show\":true}",
            "Mikir sebentar lalu menjawab.",
        )
    });
    let (paths, root) = temp_paths("structured");
    let cfg = test_config(server.port);
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );

    // Turn 1: tampilkan tool opens an artifact window (mermaid wrapped in fence).
    assert!(
        send_and_wait(&shared, &tx, "tolong buat diagram", 2),
        "turn tampilkan gagal"
    );
    let (conv, artifacts) = with_shared(&shared, |s| (s.conversation.clone(), s.artifacts.clone()));
    assert_eq!(
        conv.last().unwrap().text,
        "### Diagram\n\nSudah ditampilkan."
    );
    assert_eq!(conv.last().unwrap().steps, vec!["tampilkan".to_string()]);
    assert_eq!(artifacts.len(), 1, "artifact dari tampilkan tidak ada");
    assert_eq!(artifacts[0].title, "Diagram");
    assert!(
        artifacts[0].content.starts_with("```mermaid\ngraph TD"),
        "format mermaid harus dibungkus fence: {}",
        artifacts[0].content
    );
    assert!(artifacts[0].content.trim_end().ends_with("```"));

    // Turn 2: structured JSON final + reasoning + show=true auto artifact.
    assert!(
        send_and_wait(&shared, &tx, "jawab dengan json", 4),
        "turn structured gagal"
    );
    let (conv, artifacts, thinking) = with_shared(&shared, |s| {
        (
            s.conversation.clone(),
            s.artifacts.clone(),
            s.thinking.clone(),
        )
    });
    let last = conv.last().unwrap();
    assert_eq!(last.text, "# Halo\n\nIni **jawaban** lengkap.");
    assert_eq!(
        last.thinking.as_deref(),
        Some("Mikir sebentar lalu menjawab.")
    );
    assert!(!thinking.active, "thinking.active harus false setelah turn");
    assert_eq!(artifacts.len(), 2, "show=true harus menambah artifact");
    assert_eq!(artifacts[1].title, "Halo");
    assert_eq!(artifacts[1].content, "# Halo\n\nIni **jawaban** lengkap.");
    shutdown(&tx, &root);
}

// ── assistant-requested user input / questions ─────────────────────────────

#[test]
fn input_tool_parsing_validation_and_redaction() {
    use crate::backend::tools::input::{
        chat_summary, parse_minta_input, parse_tanya_user, redact_for_log,
    };
    use crate::i18n::Lang;
    use crate::state::{FormValue, InputAnswers, InputFieldKind, InputKind};
    use std::collections::BTreeMap;

    // Valid multi-field form.
    let args = json!({
        "title": "Login akun",
        "description": "Butuh kredensial untuk masuk.",
        "fields": [
            {"id": "username", "label": "Username", "type": "text", "required": true},
            {"id": "password", "label": "Password", "type": "password", "required": true, "help": "Disamarkan"},
            {"id": "ingat", "label": "Ingat saya", "type": "checkbox", "default": "true"},
            {"id": "paket", "label": "Paket", "type": "select", "options": ["Gratis", "Pro"], "default": "Pro"},
            {"id": "catatan", "label": "Catatan", "type": "textarea", "required": false}
        ]
    });
    let req = parse_minta_input(&args).expect("form valid");
    assert_eq!(req.title, "Login akun");
    let InputKind::Form { fields } = &req.kind else {
        panic!("bukan form")
    };
    assert_eq!(fields.len(), 5);
    assert_eq!(fields[1].kind, InputFieldKind::Password);
    assert!(fields[1].is_secret());
    assert_eq!(fields[3].options, vec!["Gratis", "Pro"]);
    assert_eq!(fields[3].default, "Pro");

    // Validation errors are actionable (model can fix the arguments).
    let dup = json!({"title": "X", "fields": [
        {"id": "a", "label": "A"}, {"id": "a", "label": "B"}
    ]});
    assert!(parse_minta_input(&dup).unwrap_err().contains("duplikat"));
    let bad_select = json!({"title": "X", "fields": [
        {"id": "a", "label": "A", "type": "select"}
    ]});
    assert!(parse_minta_input(&bad_select)
        .unwrap_err()
        .contains("options"));
    let bad_type = json!({"title": "X", "fields": [
        {"id": "a", "label": "A", "type": "file"}
    ]});
    assert!(parse_minta_input(&bad_type)
        .unwrap_err()
        .contains("tidak dikenal"));
    let no_fields = json!({"title": "X", "fields": []});
    assert!(parse_minta_input(&no_fields).is_err());
    assert!(parse_minta_input(&json!({"fields": [{"id": "a", "label": "A"}]})).is_err());

    // Redaction of password values for Activity/logs.
    let secret = "s3cret!pw";
    let content = json!({
        "status": "submitted",
        "title": "Login akun",
        "kind": "form",
        "values": {"username": "budi", "password": secret, "ingat": true, "paket": "Pro", "catatan": ""}
    })
    .to_string();
    let safe = redact_for_log("minta_input", &args, &content);
    assert!(safe.contains("••••••"), "safe={safe}");
    assert!(safe.contains("budi"), "safe={safe}");
    assert!(!safe.contains(secret), "password bocor ke redaksi: {safe}");
    // Other tools are untouched.
    assert_eq!(
        redact_for_log("tanya_user", &args, content.as_str()),
        content
    );

    let mut values = BTreeMap::new();
    values.insert("username".into(), FormValue::Text("budi".into()));
    values.insert("password".into(), FormValue::Text(secret.into()));
    values.insert("ingat".into(), FormValue::Bool(true));
    values.insert("paket".into(), FormValue::Text("Pro".into()));
    values.insert("catatan".into(), FormValue::Text(String::new()));
    let answers = InputAnswers {
        values,
        answers: BTreeMap::new(),
    };
    let summary = chat_summary(&req, &answers, Lang::Id);
    assert!(summary.contains("Username=budi"), "summary={summary}");
    assert!(summary.contains("Password=••••••"), "summary={summary}");
    assert!(!summary.contains(secret), "summary bocor: {summary}");

    // Question schema: recommended, multi-select, custom "Lainnya".
    let qargs = json!({
        "title": "Pilihan",
        "questions": [
            {
                "header": "Framework",
                "question": "Framework mana?",
                "options": [
                    {"label": "Rust", "description": "Cepat", "recommended": true},
                    {"label": "Go", "description": "Sederhana"}
                ]
            },
            {
                "id": "fitur",
                "question": "Fitur apa saja?",
                "multi_select": true,
                "options": [{"label": "TTS"}, {"label": "Input"}]
            }
        ]
    });
    let qreq = parse_tanya_user(&qargs).expect("questions valid");
    let InputKind::Questions { questions } = &qreq.kind else {
        panic!("bukan pertanyaan")
    };
    assert_eq!(questions.len(), 2);
    assert_eq!(questions[0].id, "q1");
    assert!(questions[0].options[0].recommended);
    assert!(questions[1].multi_select);
    assert_eq!(questions[1].id, "fitur");
    let bad_q =
        json!({"questions": [{"question": "Q?", "options": [{"label": "A"}, {"label": "A"}]}]});
    assert!(parse_tanya_user(&bad_q).unwrap_err().contains("duplikat"));
    let no_answer =
        json!({"questions": [{"question": "Q?", "options": [], "allow_custom": false}]});
    assert!(parse_tanya_user(&no_answer).is_err());
}

#[test]
fn worker_minta_input_multi_field_redacts_password_in_ui_and_logs() {
    use crate::state::{FormValue, InputAnswers, InputKind, InputResponse};
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen2 = seen.clone();
    let server = MockServer::start(move |req| {
        if has_tool_result(req) {
            let tr = tool_results(req).join("\n");
            seen2.lock().unwrap().push(tr);
            return mock_final("Berhasil masuk sebagai budi.");
        }
        mock_tool(
            "call_login",
            "minta_input",
            &json!({
                "title": "Login akun",
                "description": "Aku butuh username dan password.",
                "fields": [
                    {"id": "username", "label": "Username", "type": "text", "required": true},
                    {"id": "password", "label": "Password", "type": "password", "required": true},
                    {"id": "paket", "label": "Paket", "type": "select", "options": ["Gratis", "Pro"], "default": "Pro"},
                    {"id": "ingat", "label": "Ingat saya", "type": "checkbox", "default": "true"}
                ]
            }),
        )
    });
    let (paths, root) = temp_paths("minta-input");
    let mut cfg = test_config(server.port);
    cfg.ui.language = "id".into();
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );

    let secret = "s3cret!pw";
    let shared_ui = shared.clone();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_clone = stop_flag.clone();
    let responder = thread::spawn(move || {
        while !stop_clone.load(Ordering::SeqCst) {
            let req = with_shared(&shared_ui, |s| s.input_request.clone());
            if let Some(r) = req {
                let InputKind::Form { fields } = &r.kind else {
                    panic!("request bukan form");
                };
                assert_eq!(fields.len(), 4);
                let mut values = BTreeMap::new();
                values.insert("username".into(), FormValue::Text("budi".into()));
                values.insert("password".into(), FormValue::Text(secret.into()));
                values.insert("paket".into(), FormValue::Text("Pro".into()));
                values.insert("ingat".into(), FormValue::Bool(true));
                let delivered = crate::state::resolve_input(
                    &shared_ui,
                    r.id,
                    InputResponse::Submitted(InputAnswers {
                        values,
                        answers: BTreeMap::new(),
                    }),
                );
                assert!(delivered, "resolve_input gagal");
            }
            thread::sleep(Duration::from_millis(8));
        }
    });

    assert!(
        send_and_wait(&shared, &tx, "tolong login ke akunku", 3),
        "tidak ada balasan setelah input"
    );
    stop_flag.store(true, Ordering::SeqCst);
    let _ = responder.join();

    // The LLM receives the real values in its tool result.
    let tool_msgs = seen.lock().unwrap().clone();
    assert_eq!(tool_msgs.len(), 1, "tool result tidak terkirim ke LLM");
    let tool_json: Value = serde_json::from_str(&tool_msgs[0]).expect("tool result JSON");
    assert_eq!(tool_json["status"], "submitted");
    assert_eq!(tool_json["values"]["username"], "budi");
    assert_eq!(tool_json["values"]["password"], secret);
    assert_eq!(tool_json["values"]["paket"], "Pro");
    assert_eq!(tool_json["values"]["ingat"], true);

    // Chat: system summary with masked password + final assistant reply.
    let (conv, activity, pending) = with_shared(&shared, |s| {
        (
            s.conversation.clone(),
            s.activity.clone(),
            s.input_request.clone(),
        )
    });
    assert!(pending.is_none(), "input_request tidak dibersihkan");
    assert_eq!(conv.last().unwrap().text, "Berhasil masuk sebagai budi.");
    let summary = conv
        .iter()
        .find(|m| m.role == ChatRole::System)
        .expect("ringkasan input tidak ada di chat");
    assert!(
        summary.text.contains("Input \"Login akun\""),
        "{}",
        summary.text
    );
    assert!(summary.text.contains("Username=budi"), "{}", summary.text);
    assert!(summary.text.contains("Password=••••••"), "{}", summary.text);
    assert!(
        !summary.text.contains(secret),
        "password bocor ke chat: {}",
        summary.text
    );

    // Activity detail + tool-errors.log must be redacted too.
    let act = activity
        .iter()
        .find(|a| a.title == "minta_input")
        .expect("activity minta_input tidak ada");
    assert!(act.ok, "activity minta_input harus ok");
    assert!(
        act.summary.ends_with("minta_input: 4 field diterima"),
        "summary={}",
        act.summary
    );
    let detail = act.detail.clone().unwrap_or_default();
    assert!(detail.contains("••••••"), "detail={detail}");
    assert!(
        !detail.contains(secret),
        "password bocor ke Activity: {detail}"
    );
    let log_path = paths.data_dir.join("logs").join("tool-errors.log");
    if log_path.is_file() {
        let log = fs::read_to_string(&log_path).unwrap_or_default();
        assert!(!log.contains(secret), "password bocor ke tool-errors.log");
    }
    // Chat message history in DB never contains the password.
    let db_path = paths.db_file();
    let db = Database::open(&db_path).expect("db");
    let hist = db.recent_messages(&with_shared(&shared, |s| s.active_session.clone()), 50);
    if let Ok(hist) = hist {
        for (_, text) in hist {
            assert!(!text.contains(secret), "password bocor ke DB: {text}");
        }
    }

    shutdown(&tx, &root);
}

#[test]
fn worker_tanya_user_answers_and_cancel() {
    use crate::state::{InputAnswers, InputKind, InputResponse, QuestionAnswer};
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    let calls = Arc::new(AtomicUsize::new(0));
    let calls2 = calls.clone();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen2 = seen.clone();
    let server = MockServer::start(move |req| {
        if has_tool_result(req) {
            let tr = tool_results(req).join("\n");
            seen2.lock().unwrap().push(tr.clone());
            if tr.contains("\"cancelled\"") {
                return mock_final("Baik, tidak jadi.");
            }
            return mock_final("Oke, pakai Rust.");
        }
        if calls2.fetch_add(1, Ordering::SeqCst) == 0 {
            mock_tool(
                "call_ask",
                "tanya_user",
                &json!({
                    "title": "Pilihan",
                    "questions": [
                        {
                            "header": "Framework",
                            "question": "Framework mana yang mau dipakai?",
                            "options": [
                                {"label": "Rust", "description": "Cepat & aman", "recommended": true},
                                {"label": "Go", "description": "Sederhana"}
                            ]
                        },
                        {
                            "id": "fitur",
                            "header": "Fitur",
                            "question": "Fitur apa saja yang dipilih?",
                            "multi_select": true,
                            "options": [{"label": "TTS"}, {"label": "Input"}]
                        }
                    ]
                }),
            )
        } else {
            mock_tool(
                "call_ask2",
                "tanya_user",
                &json!({
                    "title": "Konfirmasi",
                    "questions": [{
                        "question": "Lanjut?",
                        "options": [{"label": "Ya"}, {"label": "Tidak"}]
                    }]
                }),
            )
        }
    });
    let (paths, root) = temp_paths("tanya-user");
    let mut cfg = test_config(server.port);
    cfg.ui.language = "id".into();
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );

    // First request: answer both questions (multi-select + custom "Lainnya").
    let shared_ui = shared.clone();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_clone = stop_flag.clone();
    let responder = thread::spawn(move || {
        while !stop_clone.load(Ordering::SeqCst) {
            let req = with_shared(&shared_ui, |s| s.input_request.clone());
            if let Some(r) = req {
                if r.title == "Pilihan" {
                    let InputKind::Questions { questions } = &r.kind else {
                        panic!("bukan pertanyaan");
                    };
                    assert_eq!(questions.len(), 2);
                    assert_eq!(questions[0].options[0].label, "Rust");
                    assert!(questions[0].options[0].recommended);
                    assert!(questions[1].multi_select);
                    let mut answers = BTreeMap::new();
                    answers.insert(
                        "q1".into(),
                        QuestionAnswer {
                            selected: vec!["Rust".into()],
                            custom: String::new(),
                        },
                    );
                    answers.insert(
                        "fitur".into(),
                        QuestionAnswer {
                            selected: vec!["TTS".into()],
                            custom: "Zig".into(),
                        },
                    );
                    let _ = crate::state::resolve_input(
                        &shared_ui,
                        r.id,
                        InputResponse::Submitted(InputAnswers {
                            values: BTreeMap::new(),
                            answers,
                        }),
                    );
                } else {
                    // Second request: user cancels via Batal/Esc.
                    let _ = crate::state::resolve_input(&shared_ui, r.id, InputResponse::Cancelled);
                }
            }
            thread::sleep(Duration::from_millis(8));
        }
    });

    assert!(
        send_and_wait(&shared, &tx, "bantu pilih framework", 3),
        "tidak ada balasan setelah pertanyaan"
    );
    let conv = with_shared(&shared, |s| s.conversation.clone());
    assert_eq!(conv.last().unwrap().text, "Oke, pakai Rust.");
    let summary = conv
        .iter()
        .find(|m| m.role == ChatRole::System)
        .expect("ringkasan tanya-jawab tidak ada di chat");
    assert!(
        summary.text.contains("Tanya \"Pilihan\""),
        "{}",
        summary.text
    );
    assert!(summary.text.contains("Rust"), "{}", summary.text);
    assert!(summary.text.contains("Lainnya: Zig"), "{}", summary.text);

    // Second turn: cancellation is reported to the LLM and no summary is added.
    let before_system = conv.iter().filter(|m| m.role == ChatRole::System).count();
    // user2 + assistant2 => 5 total (cancelled request adds no chat summary).
    assert!(
        send_and_wait(&shared, &tx, "tanya lagi", 5),
        "tidak ada balasan setelah cancel"
    );
    let (conv2, activity) = with_shared(&shared, |s| (s.conversation.clone(), s.activity.clone()));
    assert_eq!(conv2.last().unwrap().text, "Baik, tidak jadi.");
    let after_system = conv2.iter().filter(|m| m.role == ChatRole::System).count();
    assert_eq!(
        after_system, before_system,
        "cancel tidak boleh menambah ringkasan"
    );
    let cancel_act = activity
        .iter()
        .rev()
        .find(|a| a.title == "tanya_user")
        .expect("activity tanya_user tidak ada");
    assert!(!cancel_act.ok);
    assert!(
        cancel_act.summary.ends_with("dibatalkan user"),
        "summary={}",
        cancel_act.summary
    );
    let msgs = seen.lock().unwrap().clone();
    assert!(
        msgs.iter().any(|m| m.contains("\"cancelled\"")),
        "LLM tidak menerima status cancelled"
    );

    stop_flag.store(true, Ordering::SeqCst);
    let _ = responder.join();
    shutdown(&tx, &root);
}

// ── tampilkan & OpenMedia: media preview, gallery, Markdown & errors ───────

#[test]
fn worker_tampilkan_auto_detects_media_artifact() {
    use crate::media::MediaKind;
    use std::sync::Mutex;

    let (paths, root) = temp_paths("tampilkan-media");
    // WebP bytes in a file named .jpg: auto-detection must look at content.
    let img = root.join("wallpaper.jpg");
    fs::write(&img, b"RIFF\x24\x00\x00\x00WEBPVP8 \x00\x00\x00\x00").expect("tulis fixture gambar");
    let img_path = img.to_string_lossy().to_string();

    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen2 = seen.clone();
    let server = MockServer::start(move |req| {
        if has_tool_result(req) {
            let tr = tool_results(req).join("\n");
            seen2.lock().unwrap().push(tr);
            return mock_final("Wallpaper sudah dibuka di jendela media.");
        }
        mock_tool(
            "call_wallpaper",
            "tampilkan",
            &json!({ "title": "Wallpaper", "content": img_path }),
        )
    });
    let cfg = test_config(server.port);
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );

    assert!(
        send_and_wait(&shared, &tx, "tampilkan wallpaper", 2),
        "turn tampilkan media gagal"
    );
    let (conv, artifacts, activity) = with_shared(&shared, |s| {
        (
            s.conversation.clone(),
            s.artifacts.clone(),
            s.activity.clone(),
        )
    });
    assert_eq!(
        conv.last().unwrap().text,
        "Wallpaper sudah dibuka di jendela media."
    );
    assert_eq!(conv.last().unwrap().steps, vec!["tampilkan".to_string()]);
    assert_eq!(artifacts.len(), 1, "artifact media tidak dibuat");
    let art = &artifacts[0];
    assert_eq!(art.title, "Wallpaper");
    assert!(
        art.content.is_empty(),
        "artifact media harus ber-content kosong, dapat: {:?}",
        art.content
    );
    let spec = art.media.as_ref().expect("artifact harus punya MediaSpec");
    assert_eq!(spec.len(), 1, "harus satu item media");
    assert_eq!(
        spec.items[0].kind,
        MediaKind::Image,
        "WebP bernama .jpg harus terdeteksi Image"
    );
    assert_eq!(
        spec.items[0].source,
        fs::canonicalize(&img).unwrap().to_string_lossy()
    );

    // The LLM sees the classic success message...
    let tool_msgs = seen.lock().unwrap().clone();
    assert_eq!(tool_msgs.len(), 1, "tool result tidak terkirim ke LLM");
    assert!(
        tool_msgs[0].contains("Ditampilkan di jendela: Wallpaper"),
        "tool result={}",
        tool_msgs[0]
    );
    // ...and Activity records the media summary with item count + kinds.
    let act = activity
        .iter()
        .rev()
        .find(|a| a.title == "tampilkan")
        .expect("activity tampilkan tidak ada");
    assert!(act.ok, "activity tampilkan harus ok: {}", act.summary);
    assert!(
        act.summary
            .contains("jendela media: Wallpaper (1 item, image)"),
        "summary={}",
        act.summary
    );
    shutdown(&tx, &root);
}

#[test]
fn worker_tampilkan_gallery_text_markdown_and_errors() {
    use crate::media::MediaKind;
    use std::sync::Mutex;

    let (paths, root) = temp_paths("tampilkan-galeri");
    let img1 = root.join("foto-1.png");
    let img2 = root.join("foto-2.png");
    fs::write(&img1, b"\x89PNG\r\n\x1a\nfirst").expect("tulis png 1");
    fs::write(&img2, b"\x89PNG\r\n\x1a\nsecond").expect("tulis png 2");
    let csv = root.join("data.csv");
    fs::write(&csv, "nama,nilai\nBudi,90\nSiti,85\n").expect("tulis csv");
    let txt = root.join("catatan.log");
    fs::write(&txt, "baris satu\nbaris dua\n").expect("tulis log");
    let missing = root.join("tidak-ada.png");

    let p1 = img1.to_string_lossy().to_string();
    let p2 = img2.to_string_lossy().to_string();
    let csv_path = csv.to_string_lossy().to_string();
    let txt_path = txt.to_string_lossy().to_string();
    let missing_path = missing.to_string_lossy().to_string();

    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen2 = seen.clone();
    let server = MockServer::start(move |req| {
        if has_tool_result(req) {
            let tr = tool_results(req).join("\n");
            seen2.lock().unwrap().push(tr);
            return mock_final("Selesai.");
        }
        let text = last_user_text(req);
        let args = if text.contains("galeri") {
            // No `content` and no `title`: gallery via `paths` only.
            json!({ "format": "gallery", "paths": [p1.clone(), p2.clone()] })
        } else if text.contains("csv") {
            json!({ "title": "Data", "content": csv_path.clone() })
        } else if text.contains("log") {
            json!({ "title": "Catatan", "content": txt_path.clone() })
        } else if text.contains("markdown") {
            json!({
                "title": "Laporan",
                "content": "# Laporan\n\nIni **Markdown** literal.",
                "format": "markdown"
            })
        } else if text.contains("hilang") {
            // `files` is accepted as an alias for `paths`.
            json!({ "title": "Hilang", "files": [missing_path.clone()] })
        } else if text.contains("sensitif") {
            json!({ "title": "Rahasia", "paths": ["~/.ssh/id_rsa"] })
        } else {
            json!({ "title": "Tak dikenal", "content": "x" })
        };
        mock_tool("call_t", "tampilkan", &args)
    });
    let cfg = test_config(server.port);
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );

    // Each turn = user + assistant = 2 conversation messages.
    let turns = [
        "tampilkan galeri",
        "tampilkan csv",
        "tampilkan log",
        "tampilkan markdown",
        "tampilkan file hilang",
        "tampilkan file sensitif",
    ];
    for (i, text) in turns.iter().enumerate() {
        assert!(
            send_and_wait(&shared, &tx, text, (i + 1) * 2),
            "turn '{text}' gagal"
        );
    }

    let (conv, artifacts, activity) = with_shared(&shared, |s| {
        (
            s.conversation.clone(),
            s.artifacts.clone(),
            s.activity.clone(),
        )
    });
    assert_eq!(conv.len(), 12, "6 turn × 2 pesan");
    assert_eq!(
        artifacts.len(),
        4,
        "artifact harus: galeri, csv, log, markdown (error tidak menambah)"
    );

    // 1) Gallery via `paths` (content omitted): 2 items, auto title from first file.
    let gal = &artifacts[0];
    assert_eq!(gal.title, "foto-1", "title otomatis dari nama file pertama");
    assert!(gal.content.is_empty());
    let gal_spec = gal.media.as_ref().expect("galeri harus punya MediaSpec");
    assert_eq!(gal_spec.len(), 2, "galeri harus 2 item");
    assert_eq!(gal_spec.items[0].kind, MediaKind::Image);
    assert_eq!(gal_spec.items[1].kind, MediaKind::Image);
    assert_eq!(
        gal_spec.items[0].source,
        fs::canonicalize(&img1).unwrap().to_string_lossy()
    );
    assert_eq!(
        gal_spec.items[1].source,
        fs::canonicalize(&img2).unwrap().to_string_lossy()
    );

    // 2) CSV file via auto detection → Media artifact kind Csv.
    let csv_art = &artifacts[1];
    assert_eq!(csv_art.title, "Data");
    assert!(csv_art.content.is_empty());
    let csv_spec = csv_art.media.as_ref().expect("csv harus Media");
    assert_eq!(csv_spec.len(), 1);
    assert_eq!(csv_spec.items[0].kind, MediaKind::Csv);
    assert_eq!(
        csv_spec.items[0].source,
        fs::canonicalize(&csv).unwrap().to_string_lossy()
    );

    // 3) Text/log file via auto detection → Media artifact kind Text.
    let txt_art = &artifacts[2];
    assert_eq!(txt_art.title, "Catatan");
    assert!(txt_art.content.is_empty());
    let txt_spec = txt_art.media.as_ref().expect("log harus Media");
    assert_eq!(txt_spec.len(), 1);
    assert_eq!(txt_spec.items[0].kind, MediaKind::Text);
    assert_eq!(
        txt_spec.items[0].source,
        fs::canonicalize(&txt).unwrap().to_string_lossy()
    );

    // 4) Markdown literal stays a text artifact with content preserved.
    let md_art = &artifacts[3];
    assert_eq!(md_art.title, "Laporan");
    assert!(md_art.media.is_none(), "Markdown literal bukan media");
    assert_eq!(md_art.content, "# Laporan\n\nIni **Markdown** literal.");

    // Tool results to the LLM.
    let tool_msgs = seen.lock().unwrap().clone();
    assert_eq!(tool_msgs.len(), 6, "harus ada 6 tool result");
    assert!(
        tool_msgs[0].contains("Ditampilkan di jendela: foto-1"),
        "{}",
        tool_msgs[0]
    );
    assert!(
        tool_msgs[1].contains("Ditampilkan di jendela: Data"),
        "{}",
        tool_msgs[1]
    );
    assert!(
        tool_msgs[2].contains("Ditampilkan di jendela: Catatan"),
        "{}",
        tool_msgs[2]
    );
    assert!(
        tool_msgs[3].contains("Ditampilkan di jendela: Laporan"),
        "{}",
        tool_msgs[3]
    );
    // 5) Missing file via `files` alias → error surfaced to the LLM, no artifact.
    assert!(
        tool_msgs[4].contains("Tampilkan gagal:") && tool_msgs[4].contains("File not found:"),
        "missing result={}",
        tool_msgs[4]
    );
    // 6) Sensitive path → blocked error surfaced to the LLM, no artifact.
    assert!(
        tool_msgs[5].contains("Tampilkan gagal:") && tool_msgs[5].contains("Preview blocked"),
        "sensitive result={}",
        tool_msgs[5]
    );

    // Activity: 4 ok + 2 error, with media summaries (item count + kinds).
    let acts: Vec<_> = activity.iter().filter(|a| a.title == "tampilkan").collect();
    assert_eq!(acts.len(), 6, "activity tampilkan: {}", acts.len());
    let oks: Vec<bool> = acts.iter().map(|a| a.ok).collect();
    assert_eq!(oks, vec![true, true, true, true, false, false]);
    assert!(
        acts[0]
            .summary
            .contains("jendela media: foto-1 (2 item, image)"),
        "summary={}",
        acts[0].summary
    );
    assert!(
        acts[1]
            .summary
            .contains("jendela media: Data (1 item, csv)"),
        "summary={}",
        acts[1].summary
    );
    assert!(
        acts[2]
            .summary
            .contains("jendela media: Catatan (1 item, text)"),
        "summary={}",
        acts[2].summary
    );
    assert!(
        acts[3].summary.contains("jendela: Laporan") && acts[3].summary.contains("markdown"),
        "summary={}",
        acts[3].summary
    );
    assert!(
        acts[4].summary.contains("Tampilkan gagal") && acts[4].summary.contains("File not found"),
        "summary={}",
        acts[4].summary
    );
    assert!(
        acts[5].summary.contains("Preview blocked"),
        "summary={}",
        acts[5].summary
    );

    // Failed calls are also appended to tool-errors.log for diagnostics.
    let log_path = paths.data_dir.join("logs").join("tool-errors.log");
    let log = fs::read_to_string(&log_path).expect("tool-errors.log harus dibuat");
    assert!(log.contains("tampilkan"), "log={log}");
    assert!(log.contains("File not found"), "log={log}");
    assert!(log.contains("Preview blocked"), "log={log}");

    shutdown(&tx, &root);
}

#[test]
fn worker_open_media_creates_media_artifact_and_rejects_bad_sources() {
    use crate::media::MediaKind;

    // UI drag/drop (or inline-image click) sends `BackendMsg::OpenMedia` directly.
    // No LLM turn is expected; the mock only exists so config/spawn stays offline.
    let server = MockServer::start(|_req| mock_final("(tidak terduga: OpenMedia memicu LLM)"));
    let (paths, root) = temp_paths("open-media");
    let img = root.join("drop.png");
    fs::write(&img, b"\x89PNG\r\n\x1a\ndrop-fixture").expect("tulis fixture drop");
    let missing = root.join("hilang.png");

    let cfg = test_config(server.port);
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );

    tx.send(BackendMsg::OpenMedia {
        title: Some("Drop".into()),
        sources: vec![img.to_string_lossy().to_string()],
    })
    .expect("kirim OpenMedia");
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| {
            s.artifacts.iter().any(|a| a.media.is_some())
        }),
        "artifact media drag/drop tidak muncul"
    );
    let (artifacts, conv, toasts) = with_shared(&shared, |s| {
        (
            s.artifacts.clone(),
            s.conversation.clone(),
            s.toasts.clone(),
        )
    });
    assert_eq!(artifacts.len(), 1, "harus satu artifact media");
    assert!(conv.is_empty(), "OpenMedia tidak boleh memicu turn LLM");
    let art = &artifacts[0];
    assert_eq!(art.title, "Drop");
    assert!(art.content.is_empty(), "content harus kosong untuk media");
    let spec = art.media.as_ref().expect("artifact harus punya MediaSpec");
    assert_eq!(spec.len(), 1);
    assert_eq!(spec.items[0].kind, MediaKind::Image);
    assert_eq!(
        spec.items[0].source,
        fs::canonicalize(&img).unwrap().to_string_lossy()
    );
    assert!(
        toasts
            .iter()
            .any(|t| !t.error && t.text.contains("Jendela media: Drop")),
        "toast sukses tidak ada: {toasts:?}"
    );

    // Missing file → error toast, no new artifact.
    tx.send(BackendMsg::OpenMedia {
        title: Some("Hilang".into()),
        sources: vec![missing.to_string_lossy().to_string()],
    })
    .expect("kirim OpenMedia missing");
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| {
            s.toasts
                .iter()
                .any(|t| t.error && t.text.contains("File not found"))
        }),
        "toast error missing tidak muncul"
    );
    assert_eq!(
        with_shared(&shared, |s| s.artifacts.len()),
        1,
        "sumber missing tidak boleh menambah artifact"
    );

    // Sensitive path (nonexistent under ~/.ssh) is blocked lexically → error
    // toast, no new artifact.
    tx.send(BackendMsg::OpenMedia {
        title: Some("Rahasia".into()),
        sources: vec!["~/.ssh/id_rsa".into()],
    })
    .expect("kirim OpenMedia sensitif");
    assert!(
        wait_until(&shared, Duration::from_secs(10), |s| {
            s.toasts
                .iter()
                .any(|t| t.error && t.text.contains("Preview blocked"))
        }),
        "toast error sensitive tidak muncul"
    );
    let (artifacts2, conv2, toasts2) = with_shared(&shared, |s| {
        (
            s.artifacts.clone(),
            s.conversation.clone(),
            s.toasts.clone(),
        )
    });
    assert_eq!(
        artifacts2.len(),
        1,
        "sumber sensitif tidak boleh menambah artifact"
    );
    assert!(
        conv2.is_empty(),
        "OpenMedia error tidak boleh memicu turn LLM"
    );
    assert!(
        toasts2
            .iter()
            .any(|t| t.error && t.text.contains("Media gagal dibuka")),
        "toast error media tidak ada: {toasts2:?}"
    );

    shutdown(&tx, &root);
}

#[test]
fn worker_tool_iteration_limit_above_32_is_honored() {
    // The mock keeps requesting a cheap tool round until 35 tool results have
    // been returned, then answers. Before the fix the worker silently clamped
    // `max_tool_iterations` to 32, so this turn failed with
    // "Batas iterasi tool (32)" even though the user configured 40 (or 999).
    const ROUNDS: usize = 35;
    let server = MockServer::start(move |req| {
        if is_memory_extraction(req) {
            return mock_final("[]");
        }
        let done = req_messages(req)
            .iter()
            .filter(|m| msg_role(m) == "tool")
            .count();
        if done < ROUNDS {
            return mock_tool(
                &format!("call_{done}"),
                "tampilkan",
                &json!({
                    "title": format!("Langkah {done}"),
                    "content": format!("langkah {done}"),
                    "format": "markdown"
                }),
            );
        }
        mock_final(
            "{\"speech\":\"Selesai 35 langkah.\",\"display\":\"Selesai 35 langkah.\",\"lang\":\"id\",\"show\":false}",
        )
    });
    let (paths, root) = temp_paths("high-iters");
    let mut cfg = test_config(server.port);
    cfg.llm.max_tool_iterations = 40;
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );

    let _ = tx.send(BackendMsg::UserText {
        text: "kerjakan 35 langkah".into(),
        speak: false,
    });
    assert!(
        wait_until(&shared, Duration::from_secs(40), |s| {
            s.conversation.len() >= 2 && s.state == AssistantState::Idle
        }),
        "turn 35 langkah tidak selesai"
    );
    let (conv, artifacts, llm_activity, tool_activity) = with_shared(&shared, |s| {
        (
            s.conversation.clone(),
            s.artifacts.len(),
            s.activity
                .iter()
                .filter(|a| a.kind == ActivityKind::Llm)
                .count(),
            s.activity
                .iter()
                .filter(|a| a.title.contains("tampilkan"))
                .count(),
        )
    });
    let last = conv.last().expect("assistant reply");
    assert_eq!(last.role, ChatRole::Assistant);
    assert_eq!(last.text, "Selesai 35 langkah.");
    assert!(!last.error, "turn tidak boleh gagal: {}", last.text);
    assert!(
        !last.text.contains("Batas iterasi"),
        "limit lama (32) masih aktif: {}",
        last.text
    );
    assert_eq!(artifacts, ROUNDS, "setiap putaran harus menjalankan tool");
    // The stored/displayed step summary is intentionally trimmed to 24 names,
    // but the loop itself ran all 35 rounds.
    assert_eq!(last.steps.len(), 24);
    assert!(llm_activity >= ROUNDS + 1, "llm calls: {llm_activity}");
    assert!(tool_activity >= ROUNDS, "tool activities: {tool_activity}");

    // A small configured limit is still enforced and the error names the
    // configured value plus the new Settings hint.
    with_shared(&shared, |s| s.config.llm.max_tool_iterations = 3);
    let _ = tx.send(BackendMsg::UserText {
        text: "limit kecil".into(),
        speak: false,
    });
    assert!(
        wait_until(&shared, Duration::from_secs(20), |s| {
            s.conversation.len() >= 4 && s.state == AssistantState::Idle
        }),
        "turn limit kecil tidak selesai"
    );
    let conv = with_shared(&shared, |s| s.conversation.clone());
    let last = conv.last().expect("error reply");
    assert!(last.error, "harus error: {}", last.text);
    assert!(
        last.text.contains("Batas iterasi tool (3)"),
        "error tidak menyebut limit terkonfigurasi: {}",
        last.text
    );
    assert!(
        last.text.contains("Max tool iterations"),
        "error harus menyarankan Settings: {}",
        last.text
    );
    assert!(
        last.text.contains("10000"),
        "error harus menyebut batas: {}",
        last.text
    );

    shutdown(&tx, &root);
}

// ── baca_file: multi-file ingestion + vision image attachments ──────────────

fn has_image_part(req: &Value) -> bool {
    req_messages(req).iter().any(|m| {
        m.get("content")
            .and_then(|c| c.as_array())
            .map(|parts| {
                parts.iter().any(|p| {
                    p.get("type").and_then(|t| t.as_str()) == Some("image_url")
                        && p.pointer("/image_url/url")
                            .and_then(|u| u.as_str())
                            .map(|u| u.starts_with("data:image/"))
                            .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    })
}

fn has_attachment_label(req: &Value, needle: &str) -> bool {
    req_messages(req).iter().any(|m| {
        m.get("content")
            .and_then(|c| c.as_array())
            .map(|parts| {
                parts.iter().any(|p| {
                    p.get("text")
                        .and_then(|t| t.as_str())
                        .map(|t| {
                            t.contains("Lampiran gambar dari tool baca_file") && t.contains(needle)
                        })
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    })
}

#[test]
fn worker_baca_file_multi_paths_and_vision_image_attachment() {
    let (paths, root) = temp_paths("bacafile");
    let img_path = root.join("foto_uji.png");
    image::RgbImage::from_pixel(640, 480, image::Rgb([20, 120, 220]))
        .save(&img_path)
        .expect("simpan gambar uji");
    let txt_path = root.join("catatan.txt");
    fs::write(&txt_path, "Catatan uji: rilis Xyrion v0.7.\nBaris kedua.\n").unwrap();
    let img_s = img_path.to_string_lossy().to_string();
    let txt_s = txt_path.to_string_lossy().to_string();
    let (img_c, txt_c) = (img_s.clone(), txt_s.clone());
    let saw_image = Arc::new(AtomicBool::new(false));
    let saw_image_c = saw_image.clone();
    let saw_label = Arc::new(AtomicBool::new(false));
    let saw_label_c = saw_label.clone();
    let server = MockServer::start(move |req| {
        if is_memory_extraction(req) {
            return mock_final("[]");
        }
        if has_tool_result(req) {
            let img = has_image_part(req);
            let lbl = has_attachment_label(req, "Gambar: foto_uji.png");
            let tr = tool_results(req).join("\n");
            if img
                && lbl
                && tr.contains("Catatan uji: rilis Xyrion v0.7.")
                && tr.contains("Lampiran gambar (1)")
            {
                saw_image_c.store(true, Ordering::SeqCst);
                saw_label_c.store(true, Ordering::SeqCst);
                return mock_final("Catatan dan gambar sudah dibaca.");
            }
            return mock_final(&format!(
                "(hasil tidak sesuai) img={img} label={lbl} tr={}",
                tr.chars().take(300).collect::<String>()
            ));
        }
        if last_user_text(req).contains("baca catatan dan gambar") {
            return mock_tool(
                "call_bf",
                "baca_file",
                &json!({"paths": [txt_c.clone(), img_c.clone()]}),
            );
        }
        mock_final("?")
    });
    let mut cfg = test_config(server.port);
    cfg.llm.profiles[0].vision = true;
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );
    assert!(
        send_and_wait(&shared, &tx, "baca catatan dan gambar ini", 2),
        "turn baca_file gagal"
    );
    let (conv, activity) = with_shared(&shared, |s| (s.conversation.clone(), s.activity.clone()));
    let last = conv.last().expect("balasan");
    assert_eq!(last.text, "Catatan dan gambar sudah dibaca.");
    assert_eq!(last.steps, vec!["baca_file".to_string()]);
    assert!(
        saw_image.load(Ordering::SeqCst),
        "permintaan vision tanpa image_url"
    );
    assert!(
        saw_label.load(Ordering::SeqCst),
        "label lampiran tidak dikirim"
    );
    let act = activity
        .iter()
        .find(|a| a.kind == ActivityKind::File && a.title == "baca_file")
        .expect("activity baca_file tidak ada");
    assert!(act.ok, "baca_file harus ok: {:?}", act);
    let detail = act.detail.clone().unwrap_or_default();
    assert!(
        detail.contains("Catatan uji: rilis Xyrion v0.7."),
        "detail: {detail}"
    );
    assert!(detail.contains("Lampiran gambar (1)"), "detail: {detail}");
    assert!(detail.contains("foto_uji.png"), "detail: {detail}");
    shutdown(&tx, &root);
}

#[test]
fn worker_baca_file_image_without_vision_returns_metadata_only() {
    let (paths, root) = temp_paths("bacafile-novision");
    let img_path = root.join("foto_tanpa_visi.png");
    image::RgbImage::from_pixel(320, 200, image::Rgb([200, 60, 60]))
        .save(&img_path)
        .expect("simpan gambar uji");
    let img_s = img_path.to_string_lossy().to_string();
    let saw_no_image = Arc::new(AtomicBool::new(false));
    let saw_no_image_c = saw_no_image.clone();
    let server = MockServer::start(move |req| {
        if is_memory_extraction(req) {
            return mock_final("[]");
        }
        if has_tool_result(req) {
            let img = has_image_part(req);
            let tr = tool_results(req).join("\n");
            let lower = tr.to_lowercase();
            if !img
                && tr.contains("foto_tanpa_visi.png")
                && (lower.contains("vision") || lower.contains("visi"))
            {
                saw_no_image_c.store(true, Ordering::SeqCst);
                return mock_final("Gambar tidak dilampirkan karena profil tanpa vision.");
            }
            return mock_final(&format!(
                "(hasil tidak sesuai) img={img} tr={}",
                tr.chars().take(300).collect::<String>()
            ));
        }
        if last_user_text(req).contains("baca gambar") {
            return mock_tool("call_bf", "baca_file", &json!({"path": img_s.clone()}));
        }
        mock_final("?")
    });
    let cfg = test_config(server.port); // vision=false
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );
    assert!(
        send_and_wait(&shared, &tx, "baca gambar ini", 2),
        "turn baca_file gagal"
    );
    let (conv, activity) = with_shared(&shared, |s| (s.conversation.clone(), s.activity.clone()));
    assert_eq!(
        conv.last().expect("balasan").text,
        "Gambar tidak dilampirkan karena profil tanpa vision."
    );
    assert!(
        saw_no_image.load(Ordering::SeqCst),
        "gambar tetap dilampirkan meski vision=false"
    );
    let act = activity
        .iter()
        .find(|a| a.kind == ActivityKind::File && a.title == "baca_file")
        .expect("activity baca_file tidak ada");
    assert!(act.ok, "baca_file harus ok: {:?}", act);
    let detail = act.detail.clone().unwrap_or_default();
    assert!(detail.contains("foto_tanpa_visi.png"), "detail: {detail}");
    assert!(
        detail.to_lowercase().contains("vision"),
        "detail harus menjelaskan vision=false: {detail}"
    );
    shutdown(&tx, &root);
}

// ── v0.11: thinking-off, screen context, prompt discipline ──────────────────

#[test]
fn worker_reasoning_off_suppresses_reasoning_and_sends_enable_thinking_false() {
    use std::sync::Mutex;

    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    let server = MockServer::start(move |req| {
        seen2.lock().unwrap().push(req.clone());
        mock_final_with_reasoning(
            "{\"speech\":\"Halo.\",\"display\":\"Halo.\",\"lang\":\"id\",\"show\":false}",
            "RAHASIA-REASONING-YANG-TIDAK-BOLEH-TAMPIL",
        )
    });
    let (paths, root) = temp_paths("reasoning-off");
    let mut cfg = test_config(server.port);
    cfg.llm.profiles[0].reasoning_effort = "none".into();
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );

    assert!(
        send_and_wait(&shared, &tx, "halo", 2),
        "turn reasoning-off gagal"
    );
    let (conv, thinking) = with_shared(&shared, |s| (s.conversation.clone(), s.thinking.clone()));
    let last = conv.last().expect("assistant message");
    assert_eq!(last.role, ChatRole::Assistant);
    assert!(
        last.thinking.is_none(),
        "reasoning tidak boleh masuk history saat off: {:?}",
        last.thinking
    );
    assert!(
        thinking.text.trim().is_empty(),
        "live thinking harus kosong saat off: {:?}",
        thinking.text
    );
    assert!(!thinking.active, "thinking.active harus false setelah turn");

    let reqs = seen.lock().unwrap();
    assert!(!reqs.is_empty(), "tidak ada request LLM");
    for req in reqs.iter() {
        assert_eq!(
            req.get("enable_thinking").and_then(|v| v.as_bool()),
            Some(false),
            "setiap request (termasuk tool round) wajib enable_thinking=false"
        );
        assert!(
            req.get("reasoning_effort").is_none(),
            "effort none tidak boleh mengirim reasoning_effort"
        );
    }
    // Turn diagnostic log records the off flag and no reasoning tokens.
    let log = fs::read_to_string(paths.data_dir.join("logs/turn.jsonl")).unwrap_or_default();
    let event: Value = serde_json::from_str(log.lines().last().expect("turn log line")).unwrap();
    assert_eq!(event["thinking_off"], true);
    assert_eq!(event["reasoning_tokens"], 0);
    assert_eq!(event["tool_calls"], 0);
    assert_eq!(event["kind"], "user");
    shutdown(&tx, &root);
}

#[test]
fn worker_reasoning_on_still_keeps_thinking() {
    let server = MockServer::start(|_| {
        mock_final_with_reasoning(
            "{\"speech\":\"Halo.\",\"display\":\"Halo.\",\"lang\":\"id\"}",
            "Mikir sebentar.",
        )
    });
    let (paths, root) = temp_paths("reasoning-on");
    let cfg = test_config(server.port);
    let shared = new_shared(cfg.clone());
    let tx = crate::backend::spawn(shared.clone(), paths.clone());
    assert!(
        wait_until(&shared, Duration::from_secs(15), |s| {
            s.state == AssistantState::Idle && !s.skills.is_empty()
        }),
        "worker tidak siap"
    );
    assert!(send_and_wait(&shared, &tx, "halo", 2), "turn gagal");
    let conv = with_shared(&shared, |s| s.conversation.clone());
    assert_eq!(
        conv.last().and_then(|m| m.thinking.as_deref()),
        Some("Mikir sebentar.")
    );
    shutdown(&tx, &root);
}

#[test]
fn screen_context_user_message_attaches_image_on_first_request_only() {
    use crate::backend::screen_context::ScreenContext;
    use crate::backend::Worker;

    let ctx = ScreenContext {
        image_data_url: Some("data:image/jpeg;base64,AAAA".into()),
        text_context: "Window aktif: WhatsApp (app: whatsapp)".into(),
        used_ocr: false,
        capture_ms: 42,
        error: None,
        ..Default::default()
    };
    let first = Worker::build_turn_user_message("buka chat Hafiz Simpati", Some(&ctx), true);
    let text_part = first
        .content
        .as_array()
        .and_then(|a| a.first())
        .and_then(|p| p.get("text"))
        .and_then(|t| t.as_str())
        .unwrap_or("");
    assert!(text_part.starts_with("buka chat Hafiz Simpati"));
    assert!(text_part.contains("Konteks layar otomatis"));
    assert!(text_part.contains("Window aktif: WhatsApp"));
    assert!(
        text_part.contains("Jangan membaca/meringkas isi layar"),
        "prompt prefix harus memuat aturan disiplin"
    );
    let image = first
        .content
        .as_array()
        .and_then(|a| a.get(1))
        .and_then(|p| p.get("image_url"))
        .and_then(|i| i.get("url"))
        .and_then(|u| u.as_str());
    assert_eq!(image, Some("data:image/jpeg;base64,AAAA"));

    // Later tool rounds keep the text context but must not resend the image.
    let later = Worker::build_turn_user_message("buka chat Hafiz Simpati", Some(&ctx), false);
    assert!(
        later.content.is_string(),
        "round lanjutan tidak boleh bawa gambar"
    );
    assert!(later
        .content
        .as_str()
        .unwrap_or("")
        .contains("Konteks layar otomatis"));

    // No screen context → plain user message, no prefix.
    let plain = Worker::build_turn_user_message("halo", None, true);
    assert_eq!(plain.content, json!("halo"));
}

#[test]
fn prompt_contains_thinking_budget_directive() {
    let cfg = Config::default();
    let p = crate::backend::prompt::build_system_prompt(&cfg, &[], &[], &[], false, None);
    assert!(
        p.contains("Minimize thinking tokens."),
        "arahan efisiensi berpikir hilang dari system prompt"
    );
    assert!(
        p.contains("Do not loop, re-evaluate correct ideas"),
        "larangan overthinking hilang"
    );
    assert!(
        p.contains("Prefer action and verification over endless deliberation"),
        "preferensi aksi hilang"
    );
}

#[test]
fn prompt_contains_v011_action_discipline_and_screen_rule() {
    let cfg = Config::default();
    let p = crate::backend::prompt::build_system_prompt(&cfg, &[], &[], &[], false, None);
    assert!(p.contains("DISIPLIN AKSI"), "section disiplin hilang");
    assert!(
        p.contains("Jangan menambah aksi"),
        "aturan aksi sekalian hilang"
    );
    assert!(
        p.contains("DILARANG tanpa diminta eksplisit"),
        "larangan scroll/baca hilang"
    );
    assert!(p.contains("Overlay-family"), "aturan overlay-family hilang");
    assert!(
        p.contains("tidak wajib") && p.contains("Screenshot verifikasi"),
        "verifikasi screenshot opsional hilang"
    );
    assert!(
        p.contains("tidak ada batas jumlah tool"),
        "penegasan tanpa cap tool hilang"
    );
    assert!(
        p.contains("Konteks layar otomatis"),
        "aturan konteks layar hilang"
    );
    assert!(p.contains("tanya user"), "fallback target tidak ada hilang");
}

#[test]
fn screen_config_defaults_and_clamps_roundtrip() {
    let cfg = Config::default();
    assert!(cfg.screen.auto_context);
    assert_eq!(cfg.screen.max_width, 1280);
    assert_eq!(cfg.screen.jpeg_quality, 80);
    assert_eq!(cfg.screen.hide_overlay_ms, 400);
    assert!(cfg.screen.include_pointer);
    assert!(cfg.screen.ocr_fallback);
    // Serde default keeps old configs working (no [screen] table).
    let parsed: Config = toml::from_str("[ui]\nwindow_mode = \"orb\"\n").expect("parse");
    assert!(parsed.screen.auto_context);
    assert_eq!(parsed.screen.max_width, 1280);
}

// ── v0.15: Gemini Live brain ────────────────────────────────────────────────
//
// Guard offline untuk otak Live: deklarasi tool yang aman bagi server, prompt
// voice-first, normalisasi `[llm.live]`, migrasi TTS, dan keputusan fallback.
// Semua test di bawah offline (tanpa socket/API key). Perilaku jaringan
// (handshake, resumption, audio, barge-in) diuji lewat `examples/live_smoke.rs`.

use crate::config::{LiveConfig, TtsProvider};
use crate::live::speaker;

/// Kirim `f` dengan GEMINI_API_KEY/GOOGLE_API_KEY dilepas, lalu pulihkan.
/// Mutasi env bersifat process-global: serialkan lewat mutex supaya test Live
/// lain tidak melihat keadaan setengah jadi.
fn live_without_gemini_env<T>(f: impl FnOnce() -> T) -> T {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let saved: Vec<(&'static str, Option<String>)> = ["GEMINI_API_KEY", "GOOGLE_API_KEY"]
        .iter()
        .map(|name| (*name, std::env::var(name).ok()))
        .collect();
    for (name, _) in &saved {
        std::env::remove_var(name);
    }
    let out = f();
    for (name, value) in saved {
        match value {
            Some(v) => std::env::set_var(name, v),
            None => std::env::remove_var(name),
        }
    }
    out
}

/// Bangun `Worker` langsung (tanpa thread backend) untuk menguji method yang
/// butuh `&mut Worker` seperti `live_fallback`.
fn live_worker(cfg: Config, tag: &str) -> (crate::backend::Worker, Shared, PathBuf) {
    let (paths, root) = temp_paths(tag);
    let shared = new_shared(cfg);
    let (_tx, rx) = std::sync::mpsc::channel::<BackendMsg>();
    let worker = crate::backend::Worker::new(shared.clone(), paths, rx)
        .unwrap_or_else(|| panic!("Worker::new gagal untuk {tag}"));
    (worker, shared, root)
}

/// Kunci yang ditolak Gemini di mana pun dalam schema.
const LIVE_FORBIDDEN_KEYS: &[&str] = &[
    "additionalProperties",
    "$ref",
    "$defs",
    "const",
    "examples",
    "patternProperties",
    "unevaluatedProperties",
];

/// Kunci yang boleh ada di root `parameters` (lihat `live::tools::ALLOWED_ROOT_KEYS`).
const LIVE_ALLOWED_ROOT_KEYS: &[&str] = &[
    "type",
    "properties",
    "required",
    "description",
    "items",
    "enum",
    "format",
    "default",
    "nullable",
    "anyOf",
    "oneOf",
    "title",
];

fn live_walk(value: &Value, name: &str, path: &str) {
    match value {
        Value::Object(map) => {
            for (key, nested) in map {
                assert!(
                    !LIVE_FORBIDDEN_KEYS.contains(&key.as_str()),
                    "tool {name}: key terlarang '{key}' muncul di {path}"
                );
                live_walk(nested, name, &format!("{path}.{key}"));
            }
            // `type: "array"` tanpa `items` ditolak server.
            if map.get("type").and_then(|t| t.as_str()) == Some("array") {
                assert!(
                    map.contains_key("items"),
                    "tool {name}: array tanpa items di {path}"
                );
            }
        }
        Value::Array(list) => {
            for (i, item) in list.iter().enumerate() {
                live_walk(item, name, &format!("{path}[{i}]"));
            }
        }
        _ => {}
    }
}

fn live_decls(cfg: &LiveConfig) -> Vec<Value> {
    crate::live::tools::declarations(&crate::backend::tools::builtin_tool_defs(), cfg)
}

fn live_names(decls: &[Value]) -> Vec<String> {
    decls
        .iter()
        .map(|d| d["name"].as_str().unwrap_or("").to_string())
        .collect()
}

#[test]
fn live_declarations_for_all_builtins_are_server_safe() {
    let decls = live_decls(&LiveConfig::default());
    assert!(decls.len() >= 20, "hanya {} deklarasi", decls.len());
    let mut names: Vec<String> = Vec::new();
    for decl in &decls {
        let obj = decl.as_object().expect("deklarasi harus object");
        let name = obj.get("name").and_then(|n| n.as_str()).unwrap_or("");
        assert!(!name.is_empty(), "nama tool kosong");
        assert!(
            name.chars().count() <= 64,
            "nama tool > 64 karakter: {name}"
        );
        assert!(!names.contains(&name.to_string()), "nama ganda: {name}");
        names.push(name.to_string());
        let Some(params) = obj.get("parameters") else {
            continue;
        };
        let params_obj = params.as_object().expect("parameters harus object");
        for key in params_obj.keys() {
            assert!(
                LIVE_ALLOWED_ROOT_KEYS.contains(&key.as_str()),
                "tool {name}: key root ilegal '{key}'"
            );
        }
        live_walk(params, name, "parameters");
    }

    // Regresi v0.15: `target` dulu berada di samping `properties`, sehingga
    // server menutup socket 1007.
    let tampilkan = decls
        .iter()
        .find(|d| d["name"] == "tampilkan")
        .expect("deklarasi tampilkan hilang");
    let params = tampilkan.get("parameters").expect("tampilkan.parameters");
    assert!(
        params["properties"].get("target").is_some(),
        "target harus menjadi properti"
    );
    assert!(
        params.get("target").is_none(),
        "target tidak boleh jadi key root"
    );

    // Guard terhadap pembengkakan schema (batas kasar; nyata ~24 KB).
    let bytes = serde_json::to_string(&decls)
        .expect("serialize decls")
        .len();
    assert!(bytes < 60 * 1024, "deklarasi terlalu besar: {bytes} byte");
}

#[test]
fn live_core_mode_exposes_fewer_tools() {
    let all = live_decls(&LiveConfig::default());
    let core = live_decls(&LiveConfig {
        tools: "core".into(),
        ..LiveConfig::default()
    });
    assert!(!all.is_empty(), "mode all tidak boleh kosong");
    assert!(!core.is_empty(), "mode core tidak boleh kosong");
    assert!(
        core.len() < all.len(),
        "core ({}) harus lebih sedikit dari all ({})",
        core.len(),
        all.len()
    );
    for name in live_names(&core) {
        assert!(
            crate::live::tools::CORE_TOOLS.contains(&name.as_str()),
            "core membocorkan tool non-core: {name}"
        );
    }
}

#[test]
fn live_fingerprint_changes_with_toolset() {
    use crate::live::tools::fingerprint;

    let all = live_decls(&LiveConfig::default());
    let all_again = live_decls(&LiveConfig::default());
    let core = live_decls(&LiveConfig {
        tools: "core".into(),
        ..LiveConfig::default()
    });
    // Stabil antar-build yang identik (dipakai untuk menghindari reconnect).
    assert_eq!(fingerprint(&all), fingerprint(&all_again));
    // Berubah saat toolset berubah (memicu sesi Live baru).
    assert_ne!(fingerprint(&all), fingerprint(&core));
}

#[test]
fn live_prompt_has_no_json_contract_and_fits_voice() {
    use crate::live::prompt::{build_context_update, build_live_prompt};

    let cfg = test_config(18080);
    let prompt = build_live_prompt(&cfg, &[], &[], &[]);
    let len = prompt.chars().count();
    assert!(len >= 800, "prompt terlalu pendek: {len} karakter");
    assert!(len <= 3_600, "prompt terlalu panjang: {len} karakter");

    // Kontrak JSON jawaban final milik jalur HTTP tidak boleh ikut: model akan
    // membacakan JSON-nya dengan suara.
    assert!(
        prompt.contains("x_norm"),
        "panduan koordinat ternormalisasi hilang"
    );
    assert!(
        prompt.contains("TIDAK PERNAH mengulang"),
        "aturan narasi progresif hilang"
    );
    assert!(!prompt.contains("{speech"), "kontrak {{speech}} bocor");
    assert!(!prompt.contains("\"display\""), "field display bocor");
    assert!(!prompt.contains("FORMAT JAWABAN"), "kontrak HTTP bocor");

    assert!(prompt.contains("Xyrion"), "persona hilang");
    assert!(prompt.contains("WAJIB"), "penanda disiplin aksi hilang");
    assert!(prompt.contains("tampilkan"), "aturan konten kaya hilang");

    // contextUpdate dikirim berkali-kali: harus jauh lebih ringkas.
    let update = build_context_update(&cfg, &[], &[], None);
    assert!(
        update.len() * 3 < prompt.len(),
        "context update tidak ringkas (upd={}, full={})",
        update.len(),
        prompt.len()
    );
}

#[test]
fn live_brain_disabled_without_key_or_when_brain_api() {
    // (a) Live dimatikan lewat config.
    let mut cfg = test_config(18081);
    cfg.llm.live.enabled = false;
    let (worker, _shared, root) = live_worker(cfg, "live-off");
    assert!(!worker.live_brain_enabled(), "enabled=false harus false");
    drop(worker);
    let _ = fs::remove_dir_all(root);

    // (b) Brain diarahkan ke HTTP profile.
    let mut cfg = test_config(18082);
    cfg.llm.live.brain = "api".into();
    cfg.llm.live.api_key = "test-key".into();
    let (worker, _shared, root) = live_worker(cfg, "live-brain-api");
    assert!(!worker.live_brain_enabled(), "brain=api harus false");
    drop(worker);
    let _ = fs::remove_dir_all(root);

    // (c) brain=auto tanpa key di config maupun env.
    let cfg = test_config(18083);
    let (worker, _shared, root) = live_worker(cfg, "live-nokey");
    let enabled = live_without_gemini_env(|| worker.live_brain_enabled());
    assert!(!enabled, "tanpa key Live harus dinonaktifkan diam-diam");
    drop(worker);
    let _ = fs::remove_dir_all(root);

    // (d) Key eksplisit di [llm.live] mengaktifkan Live (brain=auto).
    let mut cfg = test_config(18084);
    cfg.llm.live.api_key = "test-key".into();
    let (worker, _shared, root) = live_worker(cfg, "live-key");
    assert!(
        worker.live_brain_enabled(),
        "api_key eksplisit harus mengaktifkan Live"
    );
    drop(worker);
    let _ = fs::remove_dir_all(root);

    // (e) brain=live (Live-saja) juga memakai key yang sama.
    let mut cfg = test_config(18085);
    cfg.llm.live.brain = "live".into();
    cfg.llm.live.api_key = "test-key".into();
    let (worker, _shared, root) = live_worker(cfg, "live-only");
    assert!(worker.live_brain_enabled(), "brain=live harus aktif");
    drop(worker);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn live_fallback_same_turn_respects_heard_audio() {
    use crate::backend::live_glue::LiveFailure;

    let failure = |heard_audio: bool| LiveFailure::Transport {
        message: "close 1011".into(),
        heard_audio,
    };

    // User sudah mendengar sebagian jawaban: jangan ulang turn yang sama.
    let mut cfg = test_config(18086);
    cfg.llm.live.brain = "auto".into();
    cfg.llm.live.fallback_same_turn = true;
    let (mut worker, shared, root) = live_worker(cfg, "live-fallback-heard");
    assert!(
        !worker.live_fallback(&failure(true), "halo"),
        "heard_audio=true tidak boleh fallback same-turn"
    );
    let conv = with_shared(&shared, |s| s.conversation.clone());
    assert!(
        !conv.iter().any(|m| m.role == ChatRole::Assistant),
        "fallback tidak boleh menambah balasan asisten: {conv:?}"
    );
    // State kembali Idle supaya orb tidak tersangkut Thinking.
    assert_eq!(with_shared(&shared, |s| s.state), AssistantState::Idle);
    drop(worker);
    let _ = fs::remove_dir_all(root);

    // Tidak ada audio yang terdengar: jawab turn yang sama lewat HTTP.
    let mut cfg = test_config(18087);
    cfg.llm.live.brain = "auto".into();
    cfg.llm.live.fallback_same_turn = true;
    let (mut worker, _shared, root) = live_worker(cfg, "live-fallback-silent");
    assert!(
        worker.live_fallback(&failure(false), "halo"),
        "heard_audio=false harus fallback same-turn"
    );
    drop(worker);
    let _ = fs::remove_dir_all(root);

    // fallback_same_turn=false mematikan fallback meski tak ada audio.
    let mut cfg = test_config(18088);
    cfg.llm.live.brain = "auto".into();
    cfg.llm.live.fallback_same_turn = false;
    let (mut worker, _shared, root) = live_worker(cfg, "live-fallback-off");
    assert!(
        !worker.live_fallback(&failure(false), "halo"),
        "fallback_same_turn=false harus menolak fallback"
    );
    drop(worker);
    let _ = fs::remove_dir_all(root);

    // brain=live: kegagalan dilaporkan ke chat, bukan dialihkan ke HTTP.
    let mut cfg = test_config(18089);
    cfg.llm.live.brain = "live".into();
    cfg.llm.live.api_key = "test-key".into();
    let (mut worker, shared, root) = live_worker(cfg, "live-fallback-live-only");
    assert!(
        !worker.live_fallback(&failure(false), "halo"),
        "brain=live tidak boleh fallback"
    );
    let conv = with_shared(&shared, |s| s.conversation.clone());
    assert!(
        conv.iter()
            .any(|m| m.role == ChatRole::System && m.text.contains("Live tidak tersedia")),
        "brain=live harus melaporkan kegagalan: {conv:?}"
    );
    drop(worker);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn live_config_normalization_guards() {
    // Default sudah valid: tidak ada peringatan.
    let mut live = LiveConfig::default();
    assert!(
        live.normalized().is_empty(),
        "default LiveConfig tidak boleh memunculkan warning"
    );

    // LOW/MEDIUM/HIGH mematikan tool calling: ditolak + warning.
    let mut live = LiveConfig {
        thinking_level: "low".into(),
        ..LiveConfig::default()
    };
    let warnings = live.normalized();
    assert_eq!(live.thinking_level, "", "thinking_level low harus direset");
    assert!(
        warnings.iter().any(|w| w.contains("thinking_level")),
        "warning thinking_level hilang: {warnings:?}"
    );

    // idle_close_s dibatasi di bawah timeout idle server (120 s).
    let mut live = LiveConfig {
        idle_close_s: 500,
        ..LiveConfig::default()
    };
    let warnings = live.normalized();
    assert_eq!(live.idle_close_s, 110, "idle_close_s harus dijepit ke 110");
    assert!(
        warnings.iter().any(|w| w.contains("idle_close_s")),
        "warning idle_close_s hilang: {warnings:?}"
    );

    // Nilai enum tak dikenal jatuh ke default yang aman.
    let mut live = LiveConfig {
        brain: "bogus".into(),
        tools: "bogus".into(),
        ..LiveConfig::default()
    };
    live.normalized();
    assert_eq!(live.brain, "auto");
    assert_eq!(live.tools, "all");

    // Deskripsi tool dibatasi LIVE_TOOL_DESC_MAX_CHARS; context window minimal 8000 token.
    let mut live = LiveConfig {
        tool_desc_chars: 9_999,
        context_tokens: 1,
        ..LiveConfig::default()
    };
    live.normalized();
    assert_eq!(
        live.tool_desc_chars,
        crate::config::LIVE_TOOL_DESC_MAX_CHARS
    );
    assert_eq!(live.context_tokens, 8_000);

    // Batas atas context tetap dipertahankan bila sudah valid.
    let mut live = LiveConfig {
        context_tokens: 24_000,
        ..LiveConfig::default()
    };
    assert!(live.normalized().is_empty());
    assert_eq!(live.context_tokens, 24_000);
}

#[test]
fn live_tts_order_migration() {
    // Default v0.14+: edge -> google -> piper.
    assert_eq!(
        Config::default().voice.tts_order.as_deref(),
        Some("edge,google,piper")
    );

    // TOML tanpa `tts_order` (config pre-v0.14) harus menghasilkan `None` supaya
    // migrasi tahu ini config lama. `VoiceConfig` punya `#[serde(default)]` di
    // level container, jadi ini hanya benar karena `tts_order` membawa
    // `#[serde(default)]` sendiri (tanpa itu field terisi dari
    // `VoiceConfig::default()` dan cabang "Piper saja" tak pernah tercapai).
    let parsed: Config =
        toml::from_str("[voice]\ndefault_voice = \"google:auto\"\n").expect("parse config");
    assert_eq!(
        parsed.voice.tts_order, None,
        "config lama tanpa key tts_order harus None, bukan default"
    );

    // Marker pre-v0.14 (`None`) + voice Piper yang dipin user: migrasi harus
    // menghormati pilihan lokal (piper saja, tanpa panggilan jaringan) dan
    // menuliskannya ke disk.
    let (paths, root) = temp_paths("tts-migrate-piper");
    let mut cfg = Config::default();
    cfg.voice.tts_order = None;
    cfg.voice.default_voice = "piper:id_ID-news_tts-medium.onnx".into();
    cfg.migrate(&paths);
    assert_eq!(cfg.voice.tts_order.as_deref(), Some("piper"));
    assert_eq!(
        cfg.voice.effective_tts_order(),
        vec![TtsProvider::Piper],
        "rantai efektif harus Piper saja"
    );
    let on_disk = fs::read_to_string(paths.config_file()).expect("config.toml tertulis");
    assert!(
        on_disk.contains("tts_order"),
        "migrasi harus menulis tts_order ke disk"
    );
    // Idempoten: migrasi kedua tidak mengubah apa pun.
    cfg.migrate(&paths);
    assert_eq!(cfg.voice.tts_order.as_deref(), Some("piper"));
    let _ = fs::remove_dir_all(root);

    // Marker pre-v0.14 tanpa voice Piper yang dipin: pakai default 3 provider.
    let (paths, root) = temp_paths("tts-migrate-online");
    let mut cfg = Config::default();
    cfg.voice.tts_order = None;
    cfg.voice.default_voice = "google:auto".into();
    cfg.migrate(&paths);
    assert_eq!(cfg.voice.tts_order.as_deref(), Some("edge,google,piper"));
    let _ = fs::remove_dir_all(root);

    // File pre-v0.14 asli (tanpa key `tts_order`) dengan voice Piper yang dipin:
    // `Config::ensure` harus mempertahankan pilihan lokal (piper saja).
    let (paths, root) = temp_paths("tts-ensure-legacy");
    paths.ensure_dirs().expect("ensure dirs");
    fs::write(
        paths.config_file(),
        "[voice]\ndefault_voice = \"piper:id_ID-news_tts-medium.onnx\"\n",
    )
    .expect("tulis config lama");
    let ensured = Config::ensure(&paths).expect("Config::ensure");
    assert_eq!(
        ensured.voice.tts_order.as_deref(),
        Some("piper"),
        "config lama dengan Piper yang dipin tidak boleh dipaksa online"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn live_audio_conversion_and_chunking() {
    use crate::live::{INPUT_CHUNK_SAMPLES, INPUT_SAMPLE_RATE};

    // Konversi s16le -> f32 mengabaikan byte ganjil di ekor buffer.
    let odd = [0x00, 0x00, 0xFF, 0x7F, 0x00, 0x80, 0x7F];
    let samples = speaker::pcm_s16le_to_f32(&odd);
    assert_eq!(samples.len(), 3, "byte ganjil harus diabaikan");
    assert_eq!(samples[0], 0.0);
    assert!((samples[1] - 32767.0 / 32768.0).abs() < 1e-6);
    assert!((samples[2] + 1.0).abs() < 1e-6);
    assert!(speaker::pcm_s16le_to_f32(&[]).is_empty());
    assert!(speaker::pcm_s16le_to_f32(&[0x7F]).is_empty());

    // Chunk 100 ms: 16 kHz mono -> 1600 sampel per potongan.
    assert_eq!(INPUT_CHUNK_SAMPLES, (INPUT_SAMPLE_RATE as usize) / 10);
    let pcm_250ms = vec![0.0f32; INPUT_CHUNK_SAMPLES * 5 / 2];
    let sizes: Vec<usize> = pcm_250ms
        .chunks(INPUT_CHUNK_SAMPLES)
        .map(|c| c.len())
        .collect();
    assert_eq!(sizes, vec![1_600, 1_600, 800], "potongan 250 ms salah");

    // Chunk nol di awal jawaban bukan suara: dipakai untuk memisahkan
    // "hanya chunk nol pembuka" dari audio sungguhan.
    let leading = vec![0.0f32; INPUT_CHUNK_SAMPLES];
    assert!(
        speaker::is_silent(&leading),
        "chunk nol harus terdeteksi senyap"
    );
    assert!(speaker::is_silent(&[]));
    let mut audible = leading.clone();
    audible[INPUT_CHUNK_SAMPLES / 2] = 0.25;
    assert!(!speaker::is_silent(&audible), "sampel 0.25 bukan senyap");
}

// ── v0.15: voice path through the worker ────────────────────────────────────
//
// The microphone itself cannot run in tests, but everything between the
// recording tee and the saved reply can: `begin_live_voice_turn` opens the
// session, chunks go through the engine's command channel exactly like
// `LiveRecording` forwards them, and `run_live_voice_turn` sends audioStreamEnd
// and returns the transcript. A mock WebSocket stands in for Gemini.

type VoiceMockWs = tungstenite::WebSocket<std::net::TcpStream>;

fn voice_mock_read(ws: &mut VoiceMockWs) -> Value {
    loop {
        match ws.read() {
            Ok(tungstenite::Message::Text(text)) => {
                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                    return v;
                }
            }
            Ok(tungstenite::Message::Binary(bytes)) => {
                if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                    return v;
                }
            }
            Ok(_) => {}
            Err(e) => panic!("mock voice read failed: {e}"),
        }
    }
}

fn live_voice_cfg() -> Config {
    let mut cfg = Config::default();
    cfg.llm.live.enabled = true;
    cfg.llm.live.brain = "auto".into();
    cfg.llm.live.api_key = "test-key".into();
    cfg
}

#[test]
fn live_voice_turn_streams_audio_and_returns_the_transcript() {
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let _guard = crate::live::engine::LIVE_WS_ENV_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let port = listener.local_addr().expect("addr").port();
    let audio_chunks = Arc::new(AtomicUsize::new(0));
    let seen = audio_chunks.clone();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        let mut ws = tungstenite::accept(stream).expect("handshake");
        let setup = voice_mock_read(&mut ws);
        assert!(setup.get("setup").is_some());
        ws.send(tungstenite::Message::Text(r#"{"setupComplete":{}}"#.into()))
            .expect("setupComplete");
        let mut ended = false;
        let mut chunks = 0usize;
        while !ended {
            let frame = voice_mock_read(&mut ws);
            if let Some(ri) = frame.get("realtimeInput") {
                if ri.get("audio").is_some() {
                    chunks += 1;
                }
                if ri.get("audioStreamEnd").is_some() {
                    ended = true;
                }
            }
        }
        seen.store(chunks, Ordering::SeqCst);
        ws.send(tungstenite::Message::Text(
            r#"{"serverContent":{"outputTranscription":{"text":"Halo dari suara."}}}"#.into(),
        ))
        .expect("transcript");
        ws.send(tungstenite::Message::Text(
            r#"{"serverContent":{"turnComplete":true}}"#.into(),
        ))
        .expect("turnComplete");
        for _ in 0..100 {
            if ws.read().is_err() {
                break;
            }
        }
    });

    let (mut worker, _shared, root) = live_worker(live_voice_cfg(), "live-voice");
    std::env::set_var("XYRION_LIVE_WS_URL", format!("ws://127.0.0.1:{port}"));
    let began = worker.begin_live_voice_turn();
    let cmd = worker.live.as_ref().map(|h| h.command_sender());
    std::env::remove_var("XYRION_LIVE_WS_URL");
    began.expect("begin_live_voice_turn");
    let cmd = cmd.expect("live handle ada");

    // Same shape as `LiveRecording`'s forwarder: 100 ms chunks pushed into the
    // engine before the recording ends.
    for _ in 0..3 {
        cmd.send(crate::live::LiveCmd::Audio(vec![0.1f32; 1600]))
            .expect("kirim chunk");
    }
    let result = worker.run_live_voice_turn(4800).expect("voice turn");
    assert_eq!(result.text, "Halo dari suara.");
    assert_eq!(
        audio_chunks.load(Ordering::SeqCst),
        3,
        "semua chunk audio harus sampai sebelum audioStreamEnd"
    );
    drop(worker);
    let _ = server.join();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn live_tool_cancellation_does_not_abort_the_turn() {
    use std::net::TcpListener;

    let _guard = crate::live::engine::LIVE_WS_ENV_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let port = listener.local_addr().expect("addr").port();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        let mut ws = tungstenite::accept(stream).expect("handshake");
        let setup = voice_mock_read(&mut ws);
        assert!(setup.get("setup").is_some());
        ws.send(tungstenite::Message::Text(r#"{"setupComplete":{}}"#.into()))
            .expect("setupComplete");
        // v0.24: the worker sends a contextUpdate (fresh clock + elapsed)
        // before the typed turn; skip it and wait for clientContent.
        let mut saw_context = false;
        let frame = loop {
            let frame = voice_mock_read(&mut ws);
            if frame.get("clientContent").is_some() {
                break frame;
            }
            let upd = frame.get("contextUpdate").cloned();
            assert!(
                upd.is_some(),
                "unexpected frame before clientContent: {frame}"
            );
            let text = upd
                .and_then(|u| {
                    u.get("systemInstruction")
                        .and_then(|si| si.get("parts"))
                        .and_then(|p| p.get(0))
                        .and_then(|p| p.get("text"))
                        .and_then(|t| t.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_default();
            assert!(text.contains("Waktu lokal"), "context update time: {text}");
            assert!(
                text.contains("Waktu berlalu sejak prompt terakhir"),
                "context update elapsed: {text}"
            );
            saw_context = true;
        };
        assert!(saw_context, "Live turn harus mengirim contextUpdate waktu");
        assert!(
            frame.get("clientContent").is_some(),
            "typed turn frame: {frame}"
        );
        // Server cancels a pending tool call, then still answers the turn.
        ws.send(tungstenite::Message::Text(
            r#"{"toolCallCancellation":{"ids":["c1"]}}"#.into(),
        ))
        .expect("toolCallCancellation");
        ws.send(tungstenite::Message::Text(
            r#"{"serverContent":{"outputTranscription":{"text":"Baik, lanjut."}}}"#.into(),
        ))
        .expect("transcript");
        ws.send(tungstenite::Message::Text(
            r#"{"serverContent":{"turnComplete":true}}"#.into(),
        ))
        .expect("turnComplete");
        for _ in 0..100 {
            if ws.read().is_err() {
                break;
            }
        }
    });

    let mut cfg = live_voice_cfg();
    cfg.screen.auto_context = false;
    let (mut worker, _shared, root) = live_worker(cfg, "live-tool-cancel");
    std::env::set_var("XYRION_LIVE_WS_URL", format!("ws://127.0.0.1:{port}"));
    let result = worker.run_live_turn(&[], Some("buka chrome"), None);
    std::env::remove_var("XYRION_LIVE_WS_URL");
    let result = result.expect("toolCallCancellation tidak boleh membatalkan turn");
    assert_eq!(result.text, "Baik, lanjut.");
    drop(worker);
    let _ = server.join();
    let _ = fs::remove_dir_all(root);
}

// ── v0.18: session history handlers ─────────────────────────────────────────
//
// Offline: the session handlers only touch SQLite + shared state (no HTTP,
// no tools). Export is pointed at the temp dir via HOME so the user's real
// ~/Downloads is never touched.

#[test]
fn v018_session_handlers_open_resume_rename_pin_export_delete() {
    let saved_home = std::env::var("HOME").ok();
    let (mut worker, shared, root) = live_worker(test_config(0), "v018-sessions");
    let s1 = worker.db.create_session("Percakapan").unwrap();
    let _ = worker
        .db
        .insert_message(&s1, "user", "Halo dari sesi satu")
        .unwrap();
    let _ = worker
        .db
        .insert_message(&s1, "assistant", "Hai juga")
        .unwrap();
    let s2 = worker.db.create_session("Percakapan baru").unwrap();
    let _ = worker
        .db
        .insert_message(&s2, "user", "Topik kedua tentang kopi")
        .unwrap();
    worker.session_id = s1.clone();
    with_shared(&shared, |s| s.active_session = s1.clone());
    worker.refresh_sessions();

    // Open = read-only preview: transcript shown, active session unchanged.
    worker.handle_open_session(&s2);
    with_shared(&shared, |s| {
        assert_eq!(s.viewing_session.as_deref(), Some(s2.as_str()));
        assert_eq!(s.active_session, s1);
        assert_eq!(s.conversation.len(), 1);
        assert!(s.conversation[0].text.contains("kopi"));
        assert!(s.conversation[0].db_id.is_some());
    });
    assert_eq!(worker.session_id, s1);

    // Continue = session becomes active, preview flag cleared.
    worker.handle_resume_session(&s2);
    assert_eq!(worker.session_id, s2);
    with_shared(&shared, |s| {
        assert!(s.viewing_session.is_none());
        assert_eq!(s.active_session, s2);
    });

    // Rename + pin reflected in the shared list (pinned sorts first).
    worker.handle_rename_session(&s2, "Kopi");
    worker.handle_pin_session(&s2, true);
    with_shared(&shared, |s| {
        assert_eq!(s.sessions[0].id, s2);
        assert_eq!(s.sessions[0].title, "Kopi");
        assert!(s.sessions[0].pinned);
    });

    // Search by message content filters the shared list; empty restores it.
    worker.handle_search_sessions("sesi satu");
    with_shared(&shared, |s| {
        assert_eq!(s.sessions.len(), 1);
        assert_eq!(s.sessions[0].id, s1);
    });
    worker.handle_search_sessions("");
    with_shared(&shared, |s| assert_eq!(s.sessions.len(), 2));

    // Export writes a Markdown file under data_dir/exports (HOME has no Downloads).
    std::env::set_var("HOME", &root);
    worker.handle_export_session(Some(&s1));
    let exp_dir = root.join("data").join("exports");
    let files: Vec<_> = std::fs::read_dir(&exp_dir)
        .expect("exports dir")
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(files.len(), 1, "satu file export");
    let md = std::fs::read_to_string(files[0].path()).unwrap();
    assert!(md.contains("# Percakapan"), "judul: {md}");
    assert!(md.contains("Halo dari sesi satu"));
    assert!(md.contains("Hai juga"));
    assert!(md.contains("## Kamu") && md.contains("## Xyrion"));

    // Deleting the active session creates a fresh one and clears the chat.
    worker.handle_delete_session(&s2);
    assert_ne!(worker.session_id, s2);
    assert!(worker.db.session_title(&s2).unwrap().is_none());
    with_shared(&shared, |s| assert!(s.conversation.is_empty()));

    match saved_home {
        Some(v) => std::env::set_var("HOME", v),
        None => std::env::remove_var("HOME"),
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// v0.18: startup restore must set `active_session` (session pill / sidebar
/// highlight) and pick the most recently ACTIVE session, not a pinned older one.
#[test]
fn v018_restore_sets_active_session_and_picks_newest_active() {
    let (paths, root) = temp_paths("restore-active");
    let db = Database::open(&paths.db_file()).expect("db");
    let old = db.create_session("Lama").unwrap();
    let _ = db.insert_message(&old, "user", "pesan lama").unwrap();
    let new = db.create_session("Baru").unwrap();
    let _ = db.insert_message(&new, "user", "pesan baru").unwrap();
    db.set_session_pinned(&old, true).unwrap();
    let conn = rusqlite::Connection::open(paths.db_file()).expect("conn");
    conn.execute(
        "UPDATE messages SET created_at = '2026-12-27 18:00:00' WHERE session_id = ?1",
        [&new],
    )
    .unwrap();
    conn.execute(
        "UPDATE messages SET created_at = '2026-12-20 10:00:00' WHERE session_id = ?1",
        [&old],
    )
    .unwrap();
    drop(conn);
    drop(db);

    let shared = new_shared(test_config(0));
    let (_tx, rx) = std::sync::mpsc::channel::<BackendMsg>();
    let mut worker = crate::backend::Worker::new(shared.clone(), paths, rx).expect("worker");
    worker.restore_or_create_session().expect("restore");
    assert_eq!(
        worker.session_id, new,
        "restore harus memilih sesi aktif terbaru, bukan yang dipin"
    );
    with_shared(&shared, |s| {
        assert_eq!(
            s.active_session, new,
            "active_session harus terisi saat restore"
        );
        assert_eq!(s.conversation.len(), 1);
        assert_eq!(s.conversation[0].text, "pesan baru");
    });
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn v019_new_session_drops_live_state_and_clears_interim() {
    let (paths, root) = temp_paths("new-session-live");
    let shared = new_shared(Config::default());
    let (_tx, rx) = std::sync::mpsc::channel();
    let mut worker = crate::backend::Worker::new(shared.clone(), paths, rx).expect("worker");
    worker.session_id = "old-session".into();
    worker.live_turn_tools.push("tool lama".into());
    with_shared(&shared, |s| {
        s.active_session = "old-session".into();
        s.add_chat(ChatRole::User, "percakapan lama", Vec::new());
        s.voice_interim = "interim lama".into();
        s.assistant_interim = "jawaban lama".into();
    });

    worker.handle_new_session();

    assert!(worker.live.is_none(), "sesi Live hangat harus dibuang");
    assert!(
        worker.live_turn_tools.is_empty(),
        "tool turn lama harus dibersihkan"
    );
    let (sid, active, conv, voice, assistant) = with_shared(&shared, |s| {
        (
            worker.session_id.clone(),
            s.active_session.clone(),
            s.conversation.len(),
            s.voice_interim.clone(),
            s.assistant_interim.clone(),
        )
    });
    assert_ne!(sid, "old-session");
    assert_eq!(active, sid);
    assert_eq!(conv, 0);
    assert!(voice.is_empty());
    assert!(assistant.is_empty());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn v019_wake_screenshot_prefetch_only_consumed_by_wake_turn() {
    let (paths, root) = temp_paths("wake-shot-guard");
    let shared = new_shared(Config::default());
    let (_tx, rx) = std::sync::mpsc::channel();
    let mut worker = crate::backend::Worker::new(shared.clone(), paths, rx).expect("worker");
    let (shot_tx, shot_rx) = std::sync::mpsc::channel();
    shot_tx
        .send(crate::backend::screen_context::ScreenContext::default())
        .unwrap();
    worker.wake_screenshot = Some(shot_rx);
    worker.turn_kind = "user";
    assert!(
        worker.take_wake_screenshot().is_none(),
        "prefetch wake tidak boleh dipakai turn user biasa"
    );
    assert!(worker.wake_screenshot.is_none(), "prefetch basi dibuang");

    let (shot_tx, shot_rx) = std::sync::mpsc::channel();
    shot_tx
        .send(crate::backend::screen_context::ScreenContext::default())
        .unwrap();
    worker.wake_screenshot = Some(shot_rx);
    worker.turn_kind = "wake";
    assert!(
        worker.take_wake_screenshot().is_some(),
        "turn wake harus memakai prefetch"
    );
    let _ = fs::remove_dir_all(&root);
}
