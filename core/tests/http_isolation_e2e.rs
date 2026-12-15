//! 多用户 Web 隔离模式下的真实 HTTP/TCP 行为集成测试。
//!
//! 启动真实 `AppCore(host_kind="web")` + `http_server::start("127.0.0.1:0")`，
//! 通过真实 TCP 发出 HTTP/1.1 请求，验证：
//! 1. 受保护的宿主机/配置/下载/更新/DNS 路由与 `/api/call` Action 均返回 `403 Forbidden`；
//! 2. `core.info`、`/api/core/update`、`/api/diagnostics` 均已完整脱敏，不泄露宿主机路径、代理或上游配置。

use lvguo_core::config::{CoreInitConfig, CoreOptions, UpdateChannelMode};
use lvguo_core::http_server;
use lvguo_core::runtime::{init_core, shutdown_core};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn send_http(addr: &str, method: &str, path: &str, body: Option<&str>) -> (u16, String, Value) {
    let mut stream = TcpStream::connect(addr).expect("connect http server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    let raw_req = match body {
        Some(b) => format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
            b.len()
        ),
        None => format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        ),
    };
    stream.write_all(raw_req.as_bytes()).expect("write request");

    let mut resp = String::new();
    stream.read_to_string(&mut resp).expect("read response");
    let (head, raw_body) = resp
        .split_once("\r\n\r\n")
        .unwrap_or((resp.as_str(), ""));
    let status_line = head.lines().next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let parsed: Value = serde_json::from_str(raw_body).unwrap_or_else(|_| json!({ "raw": raw_body }));
    (status, status_line.to_string(), parsed)
}

#[test]
fn web_session_isolation_blocks_host_routes_and_redacts_metadata() {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("lvguo_http_iso_test_{ts}"));
    std::fs::create_dir_all(&dir).unwrap();

    let opts = CoreOptions {
        proxy_url: Some("http://127.0.0.1:7890".to_string()),
        download_dir: Some("/secret/host/downloads".to_string()),
        update_base_url: Some("https://internal.example.com".to_string()),
        ..Default::default()
    };

    let cfg = CoreInitConfig {
        data_dir: dir.to_string_lossy().to_string(),
        host_kind: "web".to_string(),
        update_mode: Some(UpdateChannelMode::Custom),
        custom_update_url: "https://internal.example.com/core/check".to_string(),
        options: opts,
        ..Default::default()
    };

    let core = init_core(cfg).expect("init web core");
    assert!(core.session_isolation(), "web host must enable session_isolation");
    let (addr, stop_tx) = http_server::start(core, "127.0.0.1:0").expect("start http server");

    // 1. /api/call 受保护 Action 必须返回 403 Forbidden
    for action in ["core.set_options", "download.open", "dns.probe", "core.update.channel"] {
        let payload = json!({ "action": action, "params": {} }).to_string();
        let (status, line, _) = send_http(&addr, "POST", "/api/call", Some(&payload));
        assert_eq!(status, 403, "action {action} should be 403, got {line}");
        assert!(line.contains("403 Forbidden"), "status line should say 403 Forbidden: {line}");
    }

    // 2. REST 宿主机路由必须返回 403 Forbidden
    for (method, path, body) in [
        ("GET", "/api/dns/probe?host=127.0.0.1", None),
        ("GET", "/api/download/list", None),
        ("POST", "/api/dns/config", Some("{}")),
        ("POST", "/api/core/update/check", Some("{}")),
        ("GET", "/api/app/update/check", None),
        ("POST", "/api/app/update/download", Some("{}")),
    ] {
        let (status, line, _) = send_http(&addr, method, path, body);
        assert_eq!(status, 403, "{method} {path} should be 403, got {line}");
    }

    // 3. core.info 脱敏校验
    let info_req = json!({ "action": "core.info", "params": {} }).to_string();
    let (status, _, info_body) = send_http(&addr, "POST", "/api/call", Some(&info_req));
    assert_eq!(status, 200, "core.info should succeed: {info_body}");
    let info_data = &info_body["data"];
    assert_eq!(info_data["dataDir"].as_str(), Some(""));
    assert!(info_data["options"]["proxyUrl"].is_null(), "proxyUrl leaked: {info_data}");
    assert!(info_data["options"]["downloadDir"].is_null(), "downloadDir leaked: {info_data}");
    assert!(info_data["options"]["updateBaseUrl"].is_null(), "updateBaseUrl leaked: {info_data}");

    // 4. GET /api/core/update 脱敏校验
    let (status, _, upd_body) = send_http(&addr, "GET", "/api/core/update", None);
    assert_eq!(status, 200, "/api/core/update should succeed: {upd_body}");
    assert_eq!(upd_body["hotPath"].as_str(), Some(""));
    assert_eq!(upd_body["customUrl"].as_str(), Some(""));
    assert_eq!(upd_body["effectiveUrl"].as_str(), Some(""));

    // 5. GET /api/diagnostics?probe=1 脱敏且禁止探测
    let (status, _, diag_body) = send_http(&addr, "GET", "/api/diagnostics?probe=1", None);
    assert_eq!(status, 200, "/api/diagnostics should succeed: {diag_body}");
    assert_eq!(diag_body["network"]["probed"].as_bool(), Some(false));
    assert_eq!(diag_body["downloads"]["total"].as_u64(), Some(0));

    let _ = stop_tx.send(true);
    shutdown_core();
    let _ = std::fs::remove_dir_all(&dir);
}
