// SPDX-License-Identifier: MIT
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::PathBuf,
    sync::{atomic::{AtomicUsize, Ordering}, Arc, Mutex},
    time::Duration,
};
use tb520fu_assistant::{
    capture_mic_utterance, decode_base64, encode_base64, load_file_config, parse_pem_certificates,
    run_conversation, AssistantConfig, GeminiProvider, McpClient, OpenAiCompatProvider,
    PngAttachment, ProviderKind, SecretApiKey,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, UnixListener},
};
static TEST_SEQ: AtomicUsize = AtomicUsize::new(1);
const TINY_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xae,
    0x42, 0x60, 0x82,
];
fn temp_dir(tag: &str) -> PathBuf {
    let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("tb520fu_asst_{tag}_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
    d
}
async fn spawn_mock_mcp_duplex(allow_write: bool, initial_brightness: u8) -> McpClient {
    let (c2s_rd, c2s_wr) = tokio::io::duplex(32 * 1024);
    let (s2c_rd, mut s2c_wr) = tokio::io::duplex(32 * 1024);
    let bright = Arc::new(Mutex::new(initial_brightness));
    tokio::spawn(async move {
        let mut reader = BufReader::new(c2s_rd);
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let req: Value = serde_json::from_str(line.trim()).unwrap();
            line.clear();
            let Some(id) = req.get("id").cloned() else { continue };
            let method = req["method"].as_str().unwrap_or("");
            let resp = match method {
                "initialize" => json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": { "protocolVersion": "2025-03-26", "capabilities": { "tools": {} }, "serverInfo": { "name": "mock-mcp", "version": "0.1.0" } }
                }),
                "tools/list" => {
                    let mut names = vec![
                        "power_status", "display_status", "audio_status", "network_status",
                        "suspend_log", "system_info", "power_telemetry", "link_and_container_status",
                    ];
                    if allow_write {
                        names.extend(["set_brightness", "set_volume", "set_power_profile", "set_high_refresh", "set_dnd"]);
                    }
                    let tools: Vec<Value> = names.into_iter().map(|n| json!({
                        "name": n, "description": n,
                        "inputSchema": { "$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object", "properties": {}, "additionalProperties": false }
                    })).collect();
                    json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": tools } })
                }
                "tools/call" => {
                    let tname = req["params"]["name"].as_str().unwrap_or("");
                    match tname {
                        "power_status" => {
                            let sc = json!({ "battery_percent": 86, "status": "Charging", "is_charging": true });
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": sc.to_string() }], "structuredContent": sc, "isError": false } })
                        }
                        "display_status" => {
                            let b = *bright.lock().unwrap();
                            let sc = json!({ "brightness_percent": b, "refresh_hz": 120.0 });
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": sc.to_string() }], "structuredContent": sc, "isError": false } })
                        }
                        "set_brightness" if allow_write => {
                            let pct = req["params"]["arguments"]["percent"].as_u64().unwrap_or(50) as u8;
                            let prev = {
                                let mut g = bright.lock().unwrap();
                                let old = *g;
                                *g = pct;
                                old
                            };
                            let sc = json!({ "previous_percent": prev, "applied_percent": pct });
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": sc.to_string() }], "structuredContent": sc, "isError": false } })
                        }
                        _ => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32001, "message": "write tool disabled without --allow-write" } }),
                    }
                }
                _ => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "method not found" } }),
            };
            let mut out = serde_json::to_vec(&resp).unwrap();
            out.push(b'\n');
            if s2c_wr.write_all(&out).await.is_err() { break; }
        }
    });
    McpClient::connect_stream(BufReader::new(s2c_rd), c2s_wr, Duration::from_secs(3)).await.unwrap()
}
async fn read_one_http_request(listener: &TcpListener) -> (String, String, Value, tokio::net::TcpStream) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(&mut stream);
    let mut req_line = String::new();
    reader.read_line(&mut req_line).await.unwrap();
    let (mut headers, mut content_len) = (String::new(), 0usize);
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        if line == "\r\n" || line == "\n" || line.is_empty() { break; }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") { content_len = v.trim().parse().unwrap(); }
        }
        headers.push_str(&line);
    }
    let mut body = vec![0u8; content_len];
    reader.read_exact(&mut body).await.unwrap();
    (req_line, headers, serde_json::from_slice(&body).unwrap(), stream)
}
async fn write_http_json(mut stream: tokio::net::TcpStream, status: u16, body: &Value) {
    let bytes = serde_json::to_vec(body).unwrap();
    let head = format!("HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len());
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(&bytes).await.unwrap();
    stream.shutdown().await.unwrap();
}
#[tokio::test]
async fn e2e_voice_asr_to_openai_to_mcp_readonly_and_final_chinese_reply() {
    let dir = temp_dir("voice_oai");
    let asr_sock = dir.join("tb520fu-asr.sock");
    let asr_listener = UnixListener::bind(&asr_sock).unwrap();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<String>();
    tokio::spawn(async move {
        let (stream, _) = asr_listener.accept().await.unwrap();
        let (rd, mut wr) = stream.into_split();
        let mut reader = BufReader::new(rd);
        let mut start_line = String::new();
        reader.read_line(&mut start_line).await.unwrap();
        assert_eq!(start_line.trim(), r#"{"cmd":"start","source":"mic"}"#);
        wr.write_all(b"{\"type\":\"state\",\"running\":true,\"source\":\"mic\"}\n").await.unwrap();
        wr.write_all("{\"type\":\"partial\",\"text\":\"现在电量\",\"seq\":1}\n".as_bytes()).await.unwrap();
        wr.write_all("{\"type\":\"final\",\"text\":\"现在平板电量和屏幕亮度是多少？\",\"seq\":2}\n".as_bytes()).await.unwrap();
        let mut stop_line = String::new();
        let _ = reader.read_line(&mut stop_line).await;
        let _ = stop_tx.send(stop_line);
    });
    let spoken = capture_mic_utterance(&asr_sock, Duration::from_secs(3)).await.unwrap();
    assert_eq!(spoken, "现在平板电量和屏幕亮度是多少？");
    assert_eq!(stop_rx.await.unwrap().trim(), r#"{"cmd":"stop"}"#);
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = http_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (req_line, hdrs, body1, s1) = read_one_http_request(&http_listener).await;
        assert!(req_line.starts_with("POST /v1/chat/completions HTTP/1.1"));
        assert!(hdrs.to_ascii_lowercase().contains("authorization: bearer test-token-alpha"));
        let tools = body1["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 8);
        assert!(tools.iter().all(|t| t["function"]["name"] != "set_brightness"));
        write_http_json(s1, 200, &json!({
            "choices": [{ "message": { "role": "assistant", "content": null, "tool_calls": [
                { "id": "tc_1", "type": "function", "function": { "name": "power_status", "arguments": "{}" } },
                { "id": "tc_2", "type": "function", "function": { "name": "display_status", "arguments": "{}" } }
            ]}}]
        })).await;
        let (_, _, body2, s2) = read_one_http_request(&http_listener).await;
        let msgs = body2["messages"].as_array().unwrap();
        assert!(msgs[3]["content"].as_str().unwrap().contains("\"battery_percent\":86"));
        assert!(msgs[4]["content"].as_str().unwrap().contains("\"brightness_percent\":55"));
        write_http_json(s2, 200, &json!({
            "choices": [{ "message": { "role": "assistant", "content": "当前平板电量为 86%（充电中），屏幕亮度为 55%（120 Hz）。" } }]
        })).await;
    });
    let mut mcp = spawn_mock_mcp_duplex(false, 55).await;
    let provider = OpenAiCompatProvider::new(format!("http://127.0.0.1:{port}"), "gpt-4o-mini", SecretApiKey::new("test-token-alpha"));
    let res = run_conversation(&provider, &mut mcp, spoken, None, 5).await.unwrap();
    assert_eq!(res.tool_turns, 1);
    assert_eq!(res.executed_tools, vec!["power_status", "display_status"]);
    assert_eq!(res.answer, "当前平板电量为 86%（充电中），屏幕亮度为 55%（120 Hz）。");
    let _ = fs::remove_dir_all(&dir);
}
#[tokio::test]
async fn e2e_multimodal_png_gemini_allow_write_and_turn_limit() {
    let png = PngAttachment::from_png_bytes(TINY_PNG).unwrap();
    let gemini_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gport = gemini_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (req_line, hdrs, b1, s1) = read_one_http_request(&gemini_listener).await;
        assert!(req_line.starts_with("POST /v1beta/models/gemini-2.5-flash:generateContent HTTP/1.1"));
        assert!(!req_line.contains("gem-secret-99"));
        assert!(hdrs.to_ascii_lowercase().contains("x-goog-api-key: gem-secret-99"));
        let user_parts = b1["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(user_parts[1]["inlineData"]["mimeType"], "image/png");
        let decls = b1["tools"][0]["functionDeclarations"].as_array().unwrap();
        assert_eq!(decls.len(), 13);
        assert!(!decls[0]["parameters"].as_object().unwrap().contains_key("$schema"));
        write_http_json(s1, 200, &json!({
            "candidates": [{ "content": { "role": "model", "parts": [{ "functionCall": { "name": "set_brightness", "args": { "percent": 75 } } }] } }]
        })).await;
        let (_, _, b2, s2) = read_one_http_request(&gemini_listener).await;
        assert_eq!(b2["contents"][2]["parts"][0]["functionResponse"]["response"]["applied_percent"], 75);
        write_http_json(s2, 200, &json!({
            "candidates": [{ "content": { "role": "model", "parts": [{ "text": "已结合截图分析并将屏幕亮度从 30% 调整至 75%。" }] } }]
        })).await;
    });
    let mut mcp_rw = spawn_mock_mcp_duplex(true, 30).await;
    let gem = GeminiProvider::new(format!("http://127.0.0.1:{gport}"), "gemini-2.5-flash", SecretApiKey::new("gem-secret-99"));
    let res = run_conversation(&gem, &mut mcp_rw, "请看圈屏截图并把亮度调到 75%".into(), Some(png), 5).await.unwrap();
    assert_eq!(res.executed_tools, vec!["set_brightness"]);
    assert_eq!(res.answer, "已结合截图分析并将屏幕亮度从 30% 调整至 75%。");
    let loop_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lport = loop_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        for _ in 0..3 {
            let (_, _, _, s) = read_one_http_request(&loop_listener).await;
            write_http_json(s, 200, &json!({
                "candidates": [{ "content": { "role": "model", "parts": [{ "functionCall": { "name": "power_status", "args": {} } }] } }]
            })).await;
        }
    });
    let mut mcp_ro = spawn_mock_mcp_duplex(false, 30).await;
    let gem_loop = GeminiProvider::new(format!("http://127.0.0.1:{lport}"), "gemini-2.5-flash", SecretApiKey::new("k"));
    let err = run_conversation(&gem_loop, &mut mcp_ro, "循环测试".into(), None, 2).await.unwrap_err();
    assert!(err.to_string().contains("exceeded max tool-call turns (2)"));
}
#[tokio::test]
async fn security_config_0600_secret_redaction_and_mcp_16k_cap() {
    let b64 = encode_base64(b"tb520fu-png");
    assert_eq!(decode_base64(&b64).as_deref(), Some(b"tb520fu-png".as_slice()));
    let pem = format!("-----BEGIN CERTIFICATE-----\n{b64}\n-----END CERTIFICATE-----\n");
    assert_eq!(parse_pem_certificates(&pem), vec![b"tb520fu-png".to_vec()]);
    let dir = temp_dir("sec");
    let cfg_p = dir.join("assistant.toml");
    fs::write(&cfg_p, "provider = 'openai'\nendpoint = 'http://127.0.0.1:9'\nmodel = 'm'\napi_key = 'super-secret-value-42'\n").unwrap();
    fs::set_permissions(&cfg_p, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(load_file_config(&cfg_p).is_err());
    fs::set_permissions(&cfg_p, fs::Permissions::from_mode(0o600)).unwrap();
    let sym_p = dir.join("link.toml");
    symlink(&cfg_p, &sym_p).unwrap();
    assert!(load_file_config(&sym_p).is_err());
    let cfg = AssistantConfig::from_file_and_env(load_file_config(&cfg_p).unwrap()).unwrap();
    assert!(!cfg.allow_write);
    assert_eq!(cfg.provider, ProviderKind::OpenAi);
    let dbg_str = format!("{cfg:?} {}", cfg.api_key);
    assert!(!dbg_str.contains("super-secret-value-42") && dbg_str.contains("[REDACTED]"));
    let bad_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bport = bad_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (_, _, _, mut s) = read_one_http_request(&bad_listener).await;
        let body = b"{\"error\":\"invalid key super-secret-value-42\"}";
        s.write_all(format!("HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes()).await.unwrap();
        s.write_all(body).await.unwrap();
    });
    let mut mcp = spawn_mock_mcp_duplex(false, 50).await;
    let prov = OpenAiCompatProvider::new(format!("http://127.0.0.1:{bport}"), "m", SecretApiKey::new("super-secret-value-42"));
    let http_err = run_conversation(&prov, &mut mcp, "hi".into(), None, 2).await.unwrap_err().to_string();
    assert!(!http_err.contains("super-secret-value-42") && http_err.contains("[REDACTED]"));
    let (c2s_rd, c2s_wr) = tokio::io::duplex(32 * 1024);
    let (s2c_rd, mut s2c_wr) = tokio::io::duplex(32 * 1024);
    tokio::spawn(async move {
        let mut r = BufReader::new(c2s_rd);
        let mut l = String::new();
        let _ = r.read_line(&mut l).await;
        let huge = format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"pad\":\"{}\"}}}}\n", "x".repeat(17 * 1024));
        let _ = s2c_wr.write_all(huge.as_bytes()).await;
    });
    let over_err = match McpClient::connect_stream(BufReader::new(s2c_rd), c2s_wr, Duration::from_secs(2)).await {
        Ok(_) => panic!("expected 16 KiB limit rejection"),
        Err(e) => e,
    };
    assert!(over_err.to_string().contains("16 KiB"));
    let _ = fs::remove_dir_all(&dir);
}
#[tokio::test]
async fn e2e_real_spawned_mcp_subprocess_and_readonly_denial() {
    let exe = std::env::current_exe().unwrap();
    let mcp_bin = exe.ancestors().find_map(|d| {
        let p = d.join("tb520fu-mcp");
        p.is_file().then_some(p)
    }).expect("tb520fu-mcp binary must exist in target profile dir");
    let mut ro = McpClient::spawn(&mcp_bin, false, Duration::from_secs(3)).await.unwrap();
    assert_eq!(ro.list_tools().await.unwrap().len(), 8);
    let sys_out = ro.call_tool("system_info", json!({})).await.unwrap();
    assert!(!sys_out.content_text.is_empty());
    let denied = ro.call_tool("set_brightness", json!({ "percent": 60 })).await.unwrap();
    assert!(denied.is_error);
    let mut rw = McpClient::spawn(&mcp_bin, true, Duration::from_secs(3)).await.unwrap();
    assert_eq!(rw.list_tools().await.unwrap().len(), 13);
}
