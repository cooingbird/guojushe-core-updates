//! 内嵌轻量级异步 HTTP/1.1 服务（零重型 Web 框架依赖）。
//!
//! 为统一 Web UI（`web-ui/`）与任意外部 HTTP 宿主提供同一套接口：
//! - `/api/*`：完整兼容 `web-ui` 的浏览、播放、登录、历史、下载与核心更新接口；
//! - `/api/capabilities`：下发宿主能力开关（Web 模式简洁、PC 模式解锁下载/超分/原生播放器）；
//! - `/api/call`：通用 RPC 入口，任意语言可通过 HTTP 直接调用全部 Core Action；
//! - `/media/:vid.mp4`：优先流式分块读取已下载的本地 MP4，其次自动拉流解密并提供 Range 拖动；
//! - `/*`：优先从宿主内置静态资产读取，支持 SPA 路由回退至 `/pc/index.html`。

use crate::config::{UpdateChannelMode, CORE_ABI_VERSION, CORE_VERSION, DEFAULT_CORE_UPDATE_URL};
use crate::media_server::parse_byte_range;
use crate::runtime::AppCore;
use crate::upstream::content::{pick_gear, Gear};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::SeekFrom;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;
use tokio::sync::watch;
use url::form_urlencoded;

static STARTED_AT: OnceLock<Instant> = OnceLock::new();

fn uptime_secs() -> u64 {
    STARTED_AT.get_or_init(Instant::now).elapsed().as_secs()
}

/// 启动内嵌 HTTP 服务，返回真实绑定地址（`ip:port`）与停止信号发送端。
pub fn start(core: Arc<AppCore>, bind_addr: &str) -> Result<(String, watch::Sender<bool>), String> {
    let _ = STARTED_AT.get_or_init(Instant::now);
    let std_listener = std::net::TcpListener::bind(bind_addr)
        .map_err(|e| format!("HTTP 服务绑定 {bind_addr} 失败: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("HTTP 服务设置非阻塞失败: {e}"))?;
    let local_addr = std_listener
        .local_addr()
        .map_err(|e| format!("获取 HTTP 监听地址失败: {e}"))?;
    let listener = core
        .rt
        .block_on(async move { TcpListener::from_std(std_listener) })
        .map_err(|e| format!("初始化异步 HTTP 监听失败: {e}"))?;

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let rt_handle = core.rt.handle().clone();
    rt_handle.spawn(async move {
        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _)) => {
                            let _ = stream.set_nodelay(true);
                            let c = core.clone();
                            tokio::spawn(async move {
                                let _ = serve_conn(stream, c).await;
                            });
                        }
                        Err(_) => {
                            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                        }
                    }
                }
            }
        }
    });

    Ok((local_addr.to_string(), stop_tx))
}

#[derive(Debug)]
struct HttpRequest {
    method: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn read_line_capped<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    cap: usize,
) -> Result<Option<String>, String> {
    let mut out: Vec<u8> = Vec::new();
    loop {
        let buf = reader.fill_buf().await.map_err(|e| e.to_string())?;
        if buf.is_empty() {
            if out.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            if out.len() + pos > cap {
                return Err("请求行或头部过长".into());
            }
            out.extend_from_slice(&buf[..pos]);
            reader.consume(pos + 1);
            break;
        }
        let l = buf.len();
        if out.len() + l > cap {
            return Err("请求行或头部过长".into());
        }
        out.extend_from_slice(buf);
        reader.consume(l);
    }
    if out.last() == Some(&b'\r') {
        out.pop();
    }
    Ok(Some(String::from_utf8_lossy(&out).into_owned()))
}

async fn read_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>, String> {
    tokio::time::timeout(std::time::Duration::from_secs(30), async move {
        let mut reader = BufReader::new(stream);
        let req_line = match read_line_capped(&mut reader, 4096).await? {
            Some(l) => l,
            None => return Ok(None),
        };
        let parts: Vec<&str> = req_line.split_whitespace().collect();
        if parts.len() < 2 {
            return Err("请求行无效".into());
        }
        let method = parts[0].to_ascii_uppercase();
        let raw_target = parts[1];
        let (path, query) = raw_target.split_once('?').unwrap_or((raw_target, ""));

        let mut headers = HashMap::new();
        let mut content_len: usize = 0;
        loop {
            let line = match read_line_capped(&mut reader, 8192).await? {
                Some(l) => l,
                None => break,
            };
            if line.is_empty() {
                break;
            }
            if headers.len() >= 128 {
                return Err("请求头过多".into());
            }
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().to_string();
                if key == "content-length" {
                    content_len = val.parse::<usize>().unwrap_or(0).min(12 * 1024 * 1024);
                }
                headers.insert(key, val);
            }
        }

        // 按需增量读取请求体，避免伪造超大 Content-Length 导致一次性预分配 12 MiB
        let mut body = Vec::with_capacity(content_len.min(64 * 1024));
        if content_len > 0 {
            let mut limited = reader.take(content_len as u64);
            limited
                .read_to_end(&mut body)
                .await
                .map_err(|e| e.to_string())?;
            if body.len() < content_len {
                return Err("请求体读取不完整".into());
            }
        }

        Ok(Some(HttpRequest {
            method,
            path: path.to_string(),
            query: query.to_string(),
            headers,
            body,
        }))
    })
    .await
    .map_err(|_| "读取请求超时".to_string())?
}


fn cookie_from_headers(headers: &HashMap<String, String>, name: &str) -> Option<String> {
    let raw = headers.get("cookie")?;
    for part in raw.split(';') {
        if let Some((k, v)) = part.trim().split_once('=') {
            if k.trim() == name {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

fn valid_sid(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Web 宿主按浏览器 Cookie 隔离会话；首次访问下发 lvguo_sid，之后同一个浏览器复用。
fn session_for(req: &HttpRequest, core: &AppCore) -> (String, String) {
    if !core.session_isolation() {
        return (String::new(), String::new());
    }
    // cookie 里是加密且带 MAC 的令牌：解密出 sid 才信，伪造/篡改一律当新会话。
    if let Some(tok) = cookie_from_headers(&req.headers, "lvguo_sid") {
        if let Some(bytes) = crate::secret::open_token(&core.data_dir, &tok) {
            if let Ok(sid) = String::from_utf8(bytes) {
                if valid_sid(&sid) {
                    return (sid, String::new());
                }
            }
        }
    }
    let sid = Uuid::new_v4().simple().to_string();
    let tok = crate::secret::seal_token(&core.data_dir, sid.as_bytes());
    // 生产在 https 反代后：加 Secure，避免 cookie 走明文回传。
    let secure = req
        .headers
        .get("x-forwarded-proto")
        .map(|v| v.eq_ignore_ascii_case("https"))
        .unwrap_or(false);
    let sec = if secure { "; Secure" } else { "" };
    let hdr = format!("Set-Cookie: lvguo_sid={tok}; Path=/; Max-Age=31536000; HttpOnly; SameSite=Lax{sec}\r\n");
    (sid, hdr)
}

async fn serve_conn(mut stream: TcpStream, core: Arc<AppCore>) -> Result<(), String> {
    let req = match read_request(&mut stream).await {
        Ok(Some(r)) => r,
        Ok(None) => return Ok(()),
        Err(e) => {
            write_json(&mut stream, 400, &json!({ "error": e }), "").await;
            return Ok(());
        }
    };

    if is_immutable_cdn_asset(&req.path) {
        handle_immutable_asset(&mut stream, &req, &core).await;
        return Ok(());
    }

    let (sid, cookie_hdr) = session_for(&req, &core);

    if req.method == "OPTIONS" {
        write_bytes(&mut stream, 204, "text/plain; charset=utf-8", b"", false, &cookie_hdr).await;
        return Ok(());
    }

    if req.path == "/img" {
        handle_image(&mut stream, &req, &core).await;
        return Ok(());
    }

    // 媒体流通道优先：支持本地磁盘分块 Range 直出，零整片内存拷贝
    if req.path.starts_with("/media/") {
        handle_media(&mut stream, &req, &core).await;
        return Ok(());
    }

    if req.path == "/healthz" {
        write_json(
            &mut stream,
            200,
            &json!({
                "ok": true,
                "version": CORE_VERSION,
                "abiVersion": CORE_ABI_VERSION,
                "target": crate::config::current_target_id(),
            }),
            &cookie_hdr,
        )
        .await;
        return Ok(());
    }

    if req.path == "/api/capabilities" {
        write_json(&mut stream, 200, &serde_json::to_value(core.capabilities()).unwrap(), &cookie_hdr).await;
        return Ok(());
    }

    if req.path.starts_with("/api/") {
        match handle_api(&req, &core, &sid).await {
            Ok((status, val)) => write_json(&mut stream, status, &val, &cookie_hdr).await,
            Err((status, msg)) => write_json(&mut stream, status, &json!({ "error": msg }), &cookie_hdr).await,
        }
        return Ok(());
    }

    // 静态页面与 SPA 路由托管
    let asset_path = match req.path.as_str() {
        "/" => "/pc/index.html",
        "/play" | "/pc/play" => "/pc/play.html",
        p => p,
    };
    if let Some((mime, bytes)) = core.load_static_asset(asset_path) {
        write_bytes(&mut stream, 200, mime, &bytes, req.method == "HEAD", &cookie_hdr).await;
        return Ok(());
    }
    if is_spa_route(&req.path) {
        if let Some((mime, bytes)) = core.load_static_asset("/pc/index.html") {
            write_bytes(&mut stream, 200, mime, &bytes, req.method == "HEAD", &cookie_hdr).await;
            return Ok(());
        }
    }
    write_json(&mut stream, 404, &json!({ "error": "Not Found" }), &cookie_hdr).await;
    Ok(())
}

fn is_spa_route(p: &str) -> bool {
    p == "/"
        || p == "/home"
        || p == "/feed"
        || p == "/rank"
        || p == "/category"
        || p == "/mine"
        || p.starts_with("/mine/")
        || p.starts_with("/detail/")
        || p.starts_with("/related/")
        || p == "/creator"
        || p.starts_with("/creator/")
        || p == "/play"
        || p == "/settings"
        || p == "/search"
        || p == "/downloads"
}

fn parse_query_map(raw: &str) -> (HashMap<String, String>, Vec<(String, String)>) {
    let mut single = HashMap::new();
    let mut all = Vec::new();
    for (k, v) in form_urlencoded::parse(raw.as_bytes()) {
        let ks = k.into_owned();
        let vs = v.into_owned();
        single.insert(ks.clone(), vs.clone());
        all.push((ks, vs));
    }
    (single, all)
}

fn body_json(req: &HttpRequest) -> Value {
    if req.body.is_empty() {
        return json!({});
    }
    serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}))
}

async fn handle_api(req: &HttpRequest, core: &Arc<AppCore>, sid: &str) -> Result<(u16, Value), (u16, String)> {
    let (q, q_all) = parse_query_map(&req.query);
    let qstr = |k: &str| q.get(k).cloned().unwrap_or_default();
    let qint = |k: &str| qstr(k).parse::<i64>().unwrap_or(0);

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/ping") => Ok((200, json!({ "ok": true, "version": CORE_VERSION }))),

        ("POST", "/api/call") => {
            let body = body_json(req);
            let action = body["action"].as_str().unwrap_or("").trim().to_string();
            if action.is_empty() {
                return Err((400, "缺少 action".into()));
            }
            if core.session_isolation()
                && matches!(
                    action.as_str(),
                    "core.set_options"
                        | "core.options.set"
                        | "core.update.channel"
                        | "core.update.check"
                        | "core.update.rollback"
                        | "app.update.check"
                        | "app.update.download"
                        | "download.list"
                        | "download.summary"
                        | "download.add"
                        | "download.add_batch"
                        | "download.delete_batch"
                        | "download.action"
                        | "download.settings.get"
                        | "download.settings.set"
                        | "download.local"
                        | "download.open"
                        | "download.merge"
                        | "downloads.merge"
                        | "download.merge.status"
                        | "downloads.merge.status"
                        | "dns.probe"
                        | "dns.config"
                )
            {
                return Err((403, "多用户模式下禁止远程修改全局配置或访问宿主机资源".into()));
            }
            let params = body.get("params").cloned().unwrap_or_else(|| json!({}));
            let data = core.dispatch_session(sid, &action, params).await.map_err(map_err)?;
            Ok((200, json!({ "ok": true, "data": data })))
        }

        // ---------------- 账号与登录（可选，无强制门禁，支持多账号切换） ----------------
        ("GET", "/api/me") => Ok((200, core.dispatch_session(sid, "me", json!({})).await.map_err(map_err)?)),
        ("GET", "/api/accounts") => Ok((200, core.dispatch_session(sid, "accounts.list", json!({})).await.map_err(map_err)?)),
        ("POST", "/api/accounts/switch") => Ok((
            200,
            core.dispatch_session(sid, "accounts.switch", body_json(req)).await.map_err(map_err)?,
        )),
        ("POST", "/api/accounts/remove") => Ok((
            200,
            core.dispatch_session(sid, "accounts.remove", body_json(req)).await.map_err(map_err)?,
        )),
        ("POST", "/api/login/start") => {
            Ok((200, core.dispatch_session(sid, "login.qr.start", json!({})).await.map_err(map_err)?))
        }
        ("GET", "/api/login/poll") => {
            let add_flag = qstr("addAccount") == "1" || qstr("addAccount") == "true";
            let data = core
                .dispatch_session(
                    sid,
                    "login.qr.poll",
                    json!({ "token": qstr("token"), "addAccount": add_flag }),
                )
                .await
                .map_err(map_err)?;
            Ok((200, data))
        }
        ("POST", "/api/login/phone/send") => Ok((
            200,
            core.dispatch_session(sid, "login.phone.send", body_json(req)).await.map_err(map_err)?,
        )),
        ("POST", "/api/login/phone/login") => Ok((
            200,
            core.dispatch_session(sid, "login.phone.login", body_json(req)).await.map_err(map_err)?,
        )),
        ("POST", "/api/login/phone/verify") => Ok((
            200,
            core.dispatch_session(sid, "login.phone.verify", body_json(req)).await.map_err(map_err)?,
        )),
        ("POST", "/api/logout") => Ok((200, core.dispatch_session(sid, "logout", json!({})).await.map_err(map_err)?)),

        // ---------------- 浏览与推荐 ----------------
        ("GET", "/api/home") => Ok((
            200,
            core.dispatch_session(
                sid,
                "home",
                json!({
                    "filterIds": qstr("filterIds"),
                    "videoTypePreferences": qstr("videoTypePreferences"),
                }),
            )
            .await
            .map_err(map_err)?,
        )),
        ("GET", "/api/foryou") => Ok((
            200,
            core.dispatch_session(sid, 
                "foryou",
                json!({
                    "channel": qstr("channel"),
                    "offset": qint("offset"),
                    "cell": qstr("cell"),
                    "session": qstr("session"),
                    "filterIds": qstr("filterIds"),
                    "videoTypePreferences": qstr("videoTypePreferences"),
                }),
            )
            .await
            .map_err(map_err)?,
        )),
        ("GET", "/api/rank") => Ok((
            200,
            core.dispatch_session(sid, 
                "rank",
                json!({
                    "board": qstr("board"),
                    "offset": qint("offset"),
                    "session": qstr("session"),
                }),
            )
            .await
            .map_err(map_err)?,
        )),
        ("POST", "/api/feed/page") => Ok((
            200,
            core.dispatch_session(sid, "feed.page", body_json(req))
                .await
                .map_err(map_err)?,
        )),
        ("GET", "/api/category/options") => Ok((
            200,
            core.dispatch_session(sid, "category.options", json!({ "type": qstr("type") }))
                .await
                .map_err(map_err)?,
        )),
        ("GET", "/api/category") => {
            let mut selected = serde_json::Map::new();
            for (k, v) in q_all {
                if k == "sel" {
                    if let Some((grp, opt)) = v.split_once(':') {
                        selected.insert(grp.to_string(), Value::String(opt.to_string()));
                    }
                }
            }
            let mut payload = json!({
                "type": qstr("type"),
                "board": qstr("board"),
                "offset": qint("offset"),
                "session": qstr("session"),
                "selected": selected,
            });
            let mr = qint("maxRounds");
            if mr > 0 {
                payload["maxRounds"] = json!(mr);
            }
            Ok((
                200,
                core.dispatch_session(sid, "category.list", payload)
                    .await
                    .map_err(map_err)?,
            ))
        }
        ("GET", "/api/landpage/options") => Ok((
            200,
            core.dispatch_session(sid, "landpage.options", json!({ "genre": qstr("genre") }))
                .await
                .map_err(map_err)?,
        )),
        ("GET", "/api/landpage") => {
            let mut selected = serde_json::Map::new();
            for (k, v) in &q_all {
                if k == "sel" {
                    if let Some((grp, opt)) = v.split_once(':') {
                        let entry = selected
                            .entry(grp.to_string())
                            .or_insert_with(|| Value::Array(Vec::new()));
                        if let Value::Array(arr) = entry {
                            arr.push(Value::String(opt.to_string()));
                        }
                    }
                }
            }
            let payload = json!({
                "genre": qstr("genre"),
                "offset": qint("offset"),
                "limit": qint("limit"),
                "session": qstr("session"),
                "selected": selected,
                "filterIds": qstr("filterIds"),
            });
            Ok((
                200,
                core.dispatch_session(sid, "landpage.list", payload)
                    .await
                    .map_err(map_err)?,
            ))
        }
        ("GET", "/api/search") => Ok((
            200,
            core.dispatch_session(sid, 
                "search",
                json!({ "q": qstr("q"), "page": qint("page").max(1) }),
            )
            .await
            .map_err(map_err)?,
        )),
        ("GET", "/api/suggest") => {
            let mut payload = json!({
                "q": qstr("q"),
                "mode": qstr("mode"),
                "forceRefresh": qstr("forceRefresh") == "1" || qstr("forceRefresh") == "true",
            });
            let lim = qint("limit");
            if lim > 0 {
                payload["limit"] = json!(lim);
            }
            Ok((
                200,
                core.dispatch_session(sid, "suggest", payload)
                    .await
                    .map_err(map_err)?,
            ))
        }
        ("GET", "/api/detail") => Ok((
            200,
            core.dispatch_session(sid, 
                "detail",
                json!({
                    "id": qstr("id"),
                    "lite": qstr("lite") == "1",
                    "forceRefresh": qstr("forceRefresh") == "1"
                        || qstr("forceRefresh") == "true"
                        || qstr("fresh") == "1"
                        || qstr("fresh") == "true",
                }),
            )
            .await
            .map_err(map_err)?,
        )),
        ("GET", "/api/book/info") => Ok((
            200,
            core.dispatch_session(
                sid,
                "book.info",
                json!({
                    "series": qstr("series"),
                    "id": qstr("id"),
                }),
            )
            .await
            .map_err(map_err)?,
        )),
        ("GET", "/api/related/works") => Ok((
            200,
            core.dispatch_session(
                sid,
                "related.works",
                json!({
                    "id": qstr("id"),
                }),
            )
            .await
            .map_err(map_err)?,
        )),
        ("GET", "/api/creator/works") => Ok((
            200,
            core.dispatch_session(
                sid,
                "creator.works",
                json!({
                    "id": qstr("id"),
                    "encryptedId": qstr("encryptedId"),
                    "name": qstr("name"),
                    "kind": qstr("kind"),
                    "page": qstr("page").parse::<i64>().unwrap_or(1),
                }),
            )
            .await
            .map_err(map_err)?,
        )),
        ("GET", "/api/creator/profile") => Ok((
            200,
            core.dispatch_session(
                sid,
                "creator.profile",
                json!({
                    "id": qstr("id"),
                    "encryptedId": qstr("encryptedId"),
                    "name": qstr("name"),
                    "kind": qstr("kind"),
                    "role": qstr("role"),
                    "avatar": qstr("avatar"),
                }),
            )
            .await
            .map_err(map_err)?,
        )),
        ("GET", "/api/seasons") => {
            let res = core
                .dispatch_session(
                    sid,
                    "seasons",
                    json!({
                        "id": qstr("id"),
                        "quick": qstr("quick") == "1",
                        "forceRefresh": qstr("forceRefresh") == "1"
                            || qstr("forceRefresh") == "true"
                            || qstr("fresh") == "1"
                            || qstr("fresh") == "true",
                    }),
                )
                .await
                .map_err(map_err)?;
            Ok((200, json!({ "seasons": res["items"] })))
        }
        ("GET", "/api/comments") => {
            let vid = {
                let e = qstr("ep");
                if e.is_empty() { qstr("vid") } else { e }
            };
            let mut params = json!({
                "id": qstr("id"),
                "vid": vid,
                "cursor": qstr("cursor"),
                "count": qstr("count").parse::<i64>().unwrap_or(20),
                "mode": qstr("mode"),
                "source": qstr("source"),
            });
            let off_s = qstr("offset");
            if let Ok(off) = off_s.trim().parse::<i64>() {
                params["offset"] = json!(off);
            }
            let raw = core
                .dispatch_session(sid, "comments", params)
                .await
                .map_err(map_err)?;
            Ok((200, raw))
        }
        ("POST", "/api/comments/send") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
            let raw = core
                .dispatch_session(sid, "comments.send", body)
                .await
                .map_err(map_err)?;
            Ok((200, raw))
        }
        ("POST", "/api/comments/reply") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
            let raw = core
                .dispatch_session(sid, "comments.reply", body)
                .await
                .map_err(map_err)?;
            Ok((200, raw))
        }
        ("POST", "/api/comments/upload") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
            let raw = core
                .dispatch_session(sid, "comments.upload", body)
                .await
                .map_err(map_err)?;
            Ok((200, raw))
        }
        ("GET", "/api/comments/replies") => {
            let vid = {
                let e = qstr("ep");
                if e.is_empty() { qstr("vid") } else { e }
            };
            let comment_id = {
                let c = qstr("commentId");
                if c.is_empty() { qstr("id") } else { c }
            };
            let mut params = json!({
                "seriesId": qstr("seriesId"),
                "vid": vid,
                "commentId": comment_id,
                "cursor": qstr("cursor"),
                "count": qstr("count").parse::<i64>().unwrap_or(20),
                "mode": qstr("mode"),
                "source": qstr("source"),
            });
            let off_s = qstr("offset");
            if let Ok(off) = off_s.trim().parse::<i64>() {
                params["offset"] = json!(off);
            }
            let raw = core
                .dispatch_session(sid, "comments.replies", params)
                .await
                .map_err(map_err)?;
            Ok((200, raw))
        }
        ("POST", "/api/comments/like") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
            let raw = core
                .dispatch_session(sid, "comments.like", body)
                .await
                .map_err(map_err)?;
            Ok((200, raw))
        }
        ("POST", "/api/comments/delete") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
            let raw = core
                .dispatch_session(sid, "comments.delete", body)
                .await
                .map_err(map_err)?;
            Ok((200, raw))
        }
        ("GET", "/api/danmaku") => {
            let vid = {
                let e = qstr("ep");
                if e.is_empty() { qstr("vid") } else { e }
            };
            let start_ms = {
                let s = qstr("startMs");
                if s.is_empty() { qint("start_ms") } else { s.parse::<i64>().unwrap_or(0) }
            };
            let duration_ms = {
                let d = qstr("durationMs");
                if !d.is_empty() {
                    d.parse::<i64>().unwrap_or(0)
                } else {
                    let d2 = qstr("duration_ms");
                    if !d2.is_empty() {
                        d2.parse::<i64>().unwrap_or(0)
                    } else {
                        qint("duration")
                    }
                }
            };
            let cursor = qstr("cursor");
            let all_raw = qstr("all");
            let all_flag = if all_raw.is_empty() {
                cursor.trim().is_empty()
            } else {
                !matches!(all_raw.as_str(), "0" | "false")
            };
            let raw = core
                .dispatch_session(
                    sid,
                    "danmaku",
                    json!({
                        "id": qstr("id"),
                        "vid": vid,
                        "startMs": start_ms,
                        "durationMs": duration_ms,
                        "count": qint("count"),
                        "cursor": cursor,
                        "all": all_flag,
                    }),
                )
                .await
                .map_err(map_err)?;
            Ok((200, raw))
        }
        ("POST", "/api/danmaku/send") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
            let raw = core
                .dispatch_session(sid, "danmaku.send", body)
                .await
                .map_err(map_err)?;
            Ok((200, raw))
        }
        ("POST", "/api/danmaku/like") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
            let raw = core
                .dispatch_session(sid, "danmaku.like", body)
                .await
                .map_err(map_err)?;
            Ok((200, raw))
        }
        ("GET", "/api/play") => {
            let vid = qstr("vid");
            let quality = qstr("q");
            let fresh = qstr("fresh") == "1";
            let online = qstr("online") == "1";
            if !fresh && !online && !core.session_isolation() {
                if let Some(local_path) = core.downloader.get_local_path(&vid) {
                    let def = if quality.is_empty() { "本地" } else { quality.as_str() };
                    return Ok((
                        200,
                        json!({
                            "src": format!("/media/{vid}.mp4"),
                            "definition": def,
                            "gears": [],
                            "isLocal": true,
                            "localFile": local_path,
                        }),
                    ));
                }
            }
            let gears = core.content.play(&vid, fresh).await.map_err(map_err)?;
            let picked = pick_gear(&gears, &quality, 1080)
                .ok_or((502, "没有可播放的清晰度".to_string()))?;
            let mut list: Vec<Value> = gears
                .iter()
                .filter(|g| g.short_side() > 0)
                .map(|g| {
                    json!({
                        "definition": g.definition,
                        "codec": g.codec,
                        "short": g.short_side(),
                        "size": g.size,
                        "width": g.width,
                        "height": g.height,
                    })
                })
                .collect();
            list.sort_by_key(|v| v["short"].as_i64().unwrap_or(0));
            let enc_def: String =
                form_urlencoded::byte_serialize(picked.definition.as_bytes()).collect();
            let online_suffix = if online { "&online=1" } else { "" };
            if let Some(ref ms) = core.media_server {
                ms.prefetch(vid.clone(), picked.definition.clone(), core.rt.handle());
            }
            Ok((
                200,
                json!({
                    "src": format!("/media/{vid}.mp4?q={enc_def}{online_suffix}"),
                    "definition": picked.definition,
                    "gears": list,
                    "isLocal": false,
                }),
            ))
        }

        // ---------------- 历史 / 收藏 / 预约 / 进度 ----------------
        ("GET", "/api/history") => {
            let limit = qint("limit");
            let params = if limit > 0 { json!({ "limit": limit }) } else { json!({ "limit": 120 }) };
            Ok((200, core.dispatch_session(sid, "history.list", params).await.map_err(map_err)?))
        }
        ("POST", "/api/history/delete") => {
            let b = body_json(req);
            let series = b["seriesId"]
                .as_str()
                .or_else(|| b["id"].as_str())
                .unwrap_or("")
                .to_string();
            Ok((
                200,
                core.dispatch_session(sid, "history.delete", json!({ "seriesId": series }))
                    .await
                    .map_err(map_err)?,
            ))
        }
        ("GET", "/api/favorites") => Ok((
            200,
            core.dispatch_session(sid, "favorites.list", json!({})).await.map_err(map_err)?,
        )),
        ("POST", "/api/favorite") => {
            let b = body_json(req);
            let series = b["seriesId"]
                .as_str()
                .or_else(|| b["id"].as_str())
                .unwrap_or("")
                .to_string();
            let add = b["add"].as_bool().unwrap_or(true);
            core.dispatch_session(sid, "favorite.set", json!({ "seriesId": series, "add": add }))
                .await
                .map_err(map_err)?;
            Ok((200, json!({ "ok": true, "favorite": add })))
        }
        ("GET", "/api/reservations") => {
            let (on_res, off_res) = tokio::join!(
                core.dispatch_session(sid, "reservations.list", json!({ "online": true })),
                core.dispatch_session(sid, "reservations.list", json!({ "online": false }))
            );
            let online = on_res.map(|v| v["items"].clone()).unwrap_or_else(|_| json!([]));
            let upcoming = off_res.map(|v| v["items"].clone()).unwrap_or_else(|_| json!([]));
            Ok((200, json!({ "online": online, "upcoming": upcoming })))
        }
        ("POST", "/api/reservation") => {
            let b = body_json(req);
            let series = b["seriesId"]
                .as_str()
                .or_else(|| b["id"].as_str())
                .unwrap_or("")
                .to_string();
            let add = b["add"].as_bool().unwrap_or(true);
            core.dispatch_session(sid, "reservation.set", json!({ "seriesId": series, "add": add }))
                .await
                .map_err(map_err)?;
            Ok((200, json!({ "ok": true, "reserved": add })))
        }
        ("POST", "/api/progress") => {
            let mut b = body_json(req);
            if b.get("seriesId").is_none() {
                if let Some(id) = b.get("id").cloned() {
                    b["seriesId"] = id;
                }
            }
            if b.get("positionMs").is_none() {
                if let Some(p) = b.get("pos").cloned() {
                    b["positionMs"] = p;
                }
            }
            Ok((
                200,
                core.dispatch_session(sid, "progress.report", b).await.map_err(map_err)?,
            ))
        }

        // ---------------- PC 离线下载、原生播放与单文件 Core 热更新 ----------------
        ("GET", "/api/download/list") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程访问离线下载管理".into()));
            }
            Ok((
                200,
                core.dispatch_session(sid, "download.list", json!({})).await.map_err(map_err)?,
            ))
        }
        ("GET", "/api/download/summary") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程访问离线下载管理".into()));
            }
            Ok((
                200,
                core.dispatch_session(sid, "download.summary", json!({})).await.map_err(map_err)?,
            ))
        }
        ("POST", "/api/download/add") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程访问离线下载管理".into()));
            }
            Ok((
                200,
                core.dispatch_session(sid, "download.add", body_json(req)).await.map_err(map_err)?,
            ))
        }
        ("POST", "/api/download/add-batch") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程访问离线下载管理".into()));
            }
            Ok((
                200,
                core.dispatch_session(sid, "download.add_batch", body_json(req)).await.map_err(map_err)?,
            ))
        }
        ("POST", "/api/download/delete-batch") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程访问离线下载管理".into()));
            }
            Ok((
                200,
                core.dispatch_session(sid, "download.delete_batch", body_json(req)).await.map_err(map_err)?,
            ))
        }
        ("POST", "/api/download/action") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程访问离线下载管理".into()));
            }
            Ok((
                200,
                core.dispatch_session(sid, "download.action", body_json(req)).await.map_err(map_err)?,
            ))
        }
        ("GET", "/api/download/settings") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程访问离线下载管理".into()));
            }
            Ok((
                200,
                core.dispatch_session(sid, "download.settings.get", json!({})).await.map_err(map_err)?,
            ))
        }
        ("POST", "/api/download/settings") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程修改全局配置".into()));
            }
            Ok((
                200,
                core.dispatch_session(sid, "download.settings.set", body_json(req)).await.map_err(map_err)?,
            ))
        }
        ("POST", "/api/download/open") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程访问离线下载管理".into()));
            }
            Ok((
                200,
                core.dispatch_session(sid, "download.open", body_json(req)).await.map_err(map_err)?,
            ))
        }
        ("POST", "/api/download/merge") | ("POST", "/api/downloads/merge") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程访问离线下载管理".into()));
            }
            Ok((
                200,
                core.dispatch_session(sid, "download.merge", body_json(req)).await.map_err(map_err)?,
            ))
        }
        ("GET", "/api/download/merge/status") | ("GET", "/api/downloads/merge/status") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程访问离线下载管理".into()));
            }
            let tok = {
                let t = qstr("progressToken");
                if t.is_empty() { qstr("token") } else { t }
            };
            Ok((
                200,
                core.dispatch_session(sid, "download.merge.status", json!({ "progressToken": tok }))
                    .await
                    .map_err(map_err)?,
            ))
        }
        ("GET", "/api/share/resolve") => {
            let q = {
                let raw = qstr("q");
                if raw.is_empty() { qstr("url") } else { raw }
            };
            let res = core
                .dispatch_session(sid, "share.resolve", json!({ "q": q }))
                .await
                .map_err(map_err)?;
            Ok((200, res))
        }
        ("GET", "/api/dns/probe") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程 DNS 探测".into()));
            }
            let res = core
                .dispatch_session(sid, "dns.probe", json!({ "host": qstr("host") }))
                .await
                .map_err(map_err)?;
            Ok((200, res))
        }
        ("GET", "/api/dns/config") => {
            let res = core
                .dispatch_session(sid, "dns.config", json!({}))
                .await
                .map_err(map_err)?;
            Ok((200, res))
        }
        ("POST", "/api/dns/config") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程修改全局配置".into()));
            }
            let res = core
                .dispatch_session(sid, "dns.config", body_json(req))
                .await
                .map_err(map_err)?;
            Ok((200, res))
        }
        ("GET", "/api/core/update") => Ok((
            200,
            core.dispatch_session(sid, "core.update.status", json!({})).await.map_err(map_err)?,
        )),
        ("POST", "/api/core/update/check") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程触发更新".into()));
            }
            Ok((
                200,
                core.dispatch_session(sid, "core.update.check", body_json(req)).await.map_err(map_err)?,
            ))
        }
        ("POST", "/api/core/update/channel") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程修改更新渠道".into()));
            }
            let b = body_json(req);
            let mode = match b["mode"].as_str().unwrap_or("default") {
                "custom" => UpdateChannelMode::Custom,
                "disabled" => UpdateChannelMode::Disabled,
                _ => UpdateChannelMode::Default,
            };
            let st = core
                .updater
                .set_channel(mode, b.get("customUrl").and_then(|v| v.as_str()))
                .map_err(map_err)?;
            Ok((200, serde_json::to_value(st).unwrap()))
        }
        ("POST", "/api/core/update/rollback") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程回滚核心".into()));
            }
            Ok((
                200,
                core.dispatch_session(sid, "core.update.rollback", json!({})).await.map_err(map_err)?,
            ))
        }
        ("GET", "/api/app/update/check") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程检查宿主更新".into()));
            }
            Ok((
                200,
                core.dispatch_session(sid, "app.update.check", json!({ "appVersion": qstr("version") }))
                    .await
                    .map_err(map_err)?,
            ))
        }
        ("POST", "/api/app/update/download") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程下载宿主安装包".into()));
            }
            Ok((
                200,
                core.dispatch_session(sid, "app.update.download", body_json(req))
                    .await
                    .map_err(map_err)?,
            ))
        }
        ("POST", "/api/native/play") => {
            if core.session_isolation() {
                return Err((403, "多用户模式下禁止远程拉起宿主机播放器".into()));
            }
            let res = core.invoke_native_play(body_json(req)).map_err(map_err)?;
            Ok((200, res))
        }
        ("GET", "/api/diagnostics") => {
            let probe = qstr("probe") == "1" || qstr("probe").eq_ignore_ascii_case("true");
            Ok((200, build_diagnostics(core, probe).await))
        }

        _ => match Box::pin(handle_extended_api(req, core, sid, &q)).await {
            Some(res) => res,
            None => Err((404, "未找到接口".into())),
        },
    }
}

/// 独立装箱处理红果扩展 HTTP REST 路由，避免 `handle_api` 异步状态机栈帧过大。
async fn handle_extended_api(
    req: &HttpRequest,
    core: &Arc<AppCore>,
    sid: &str,
    q: &HashMap<String, String>,
) -> Option<Result<(u16, Value), (u16, String)>> {
    let qstr = |k: &str| q.get(k).cloned().unwrap_or_default();
    let qfresh = || {
        let f = qstr("fresh");
        let fr = qstr("forceRefresh");
        f == "1"
            || f.eq_ignore_ascii_case("true")
            || fr == "1"
            || fr.eq_ignore_ascii_case("true")
    };
    let (action, params): (&str, Value) = match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/share/short-url") => (
            "share.short_url",
            json!({
                "target": qstr("target"),
                "url": qstr("url"),
                "seriesId": qstr("seriesId"),
                "id": qstr("id"),
            }),
        ),
        ("GET", "/api/share/info") => (
            "share.info",
            json!({
                "groupId": qstr("groupId"),
                "seriesId": qstr("seriesId"),
                "id": qstr("id"),
            }),
        ),
        ("GET", "/api/search/hot") => (
            "search.hot",
            json!({
                "tab": qstr("tab").parse::<i32>().ok(),
                "limit": qstr("limit").parse::<usize>().ok(),
                "fresh": qfresh(),
            }),
        ),
        ("GET", "/api/search/hot-tags") => (
            "search.hot_tags",
            json!({
                "tab": qstr("tab").parse::<i32>().ok(),
                "limit": qstr("limit").parse::<usize>().ok(),
                "fresh": qfresh(),
            }),
        ),
        ("GET", "/api/search/cue") => (
            "search.cue",
            json!({
                "tab": qstr("tab").parse::<i32>().ok(),
                "limit": qstr("limit").parse::<usize>().ok(),
                "fresh": qfresh(),
            }),
        ),
        ("GET", "/api/search/rank-list") => (
            "search.rank_list",
            json!({
                "fresh": qfresh(),
            }),
        ),
        ("GET", "/api/search/users") => (
            "search.users",
            json!({
                "q": qstr("q"),
                "query": qstr("query"),
                "page": qstr("page").parse::<usize>().unwrap_or(0),
                "count": qstr("count").parse::<usize>().ok(),
            }),
        ),
        ("GET", "/api/celebrity/list") => (
            "celebrity.list",
            json!({
                "listType": qstr("listType"),
                "type": qstr("type"),
                "seriesId": qstr("seriesId"),
                "id": qstr("id"),
                "offset": qstr("offset").parse::<usize>().unwrap_or(0),
                "count": qstr("count").parse::<usize>().ok(),
                "fresh": qfresh(),
            }),
        ),
        ("GET", "/api/detail/rank") => (
            "detail.rank",
            json!({
                "bookId": qstr("bookId"),
                "id": qstr("id"),
                "fresh": qfresh(),
            }),
        ),
        ("GET", "/api/video/recommend-books") => (
            "video.recommend_books",
            json!({
                "seriesId": qstr("seriesId"),
                "id": qstr("id"),
                "fresh": qfresh(),
            }),
        ),
        ("GET", "/api/category/daily-rank") => (
            "category.daily_rank",
            json!({
                "categoryIds": qstr("categoryIds"),
                "ids": qstr("ids"),
                "fresh": qfresh(),
            }),
        ),
        ("GET", "/api/book/multi-detail") => (
            "book.multi_detail",
            json!({
                "ids": qstr("ids"),
                "fresh": qfresh(),
            }),
        ),
        ("GET", "/api/book/extra") => (
            "book.extra",
            json!({
                "bookId": qstr("bookId"),
                "id": qstr("id"),
                "fresh": qfresh(),
            }),
        ),
        ("GET", "/api/book/directory") => (
            "book.directory",
            json!({
                "bookId": qstr("bookId"),
                "id": qstr("id"),
                "fresh": qfresh(),
            }),
        ),
        ("GET", "/api/user/profile") => (
            "user.profile",
            json!({
                "userId": qstr("userId"),
                "id": qstr("id"),
                "fresh": qfresh(),
            }),
        ),
        ("GET", "/api/user/works") => (
            "user.works",
            json!({
                "userId": qstr("userId"),
                "id": qstr("id"),
                "cursor": qstr("cursor"),
            }),
        ),
        ("GET", "/api/user/basic-info") => (
            "user.basic_info",
            json!({
                "userId": qstr("userId"),
                "id": qstr("id"),
                "fresh": qfresh(),
            }),
        ),
        ("GET", "/api/user/comments") => (
            "user.comments",
            json!({
                "userId": qstr("userId"),
                "id": qstr("id"),
                "offset": qstr("offset").parse::<usize>().unwrap_or(0),
                "count": qstr("count").parse::<usize>().ok(),
            }),
        ),
        ("GET", "/api/user/relations") => (
            "user.relations",
            json!({
                "userId": qstr("userId"),
                "id": qstr("id"),
                "relationType": qstr("relationType").parse::<i32>().unwrap_or(2),
                "offset": qstr("offset").parse::<usize>().unwrap_or(0),
                "count": qstr("count").parse::<usize>().ok(),
            }),
        ),
        ("POST", "/api/user/follow") => ("user.follow", body_json(req)),
        ("GET", "/api/user/read-stat") => (
            "user.read_stat",
            json!({
                "bookId": qstr("bookId"),
                "id": qstr("id"),
            }),
        ),
        ("GET", "/api/user/preferences") => (
            "user.preferences",
            json!({
                "fresh": qfresh(),
            }),
        ),
        ("POST", "/api/reviews/send") => ("reviews.send", body_json(req)),
        ("POST", "/api/reviews/like") => ("reviews.like", body_json(req)),
        ("POST", "/api/reviews/delete") => ("reviews.delete", body_json(req)),
        ("GET", "/api/ugc/emoticons") => (
            "ugc.emoticons",
            json!({
                "keyword": qstr("keyword"),
                "offset": qstr("offset").parse::<usize>().unwrap_or(0),
                "count": qstr("count").parse::<usize>().ok(),
            }),
        ),
        ("GET", "/api/bookshelf/check") => (
            "bookshelf.check",
            json!({
                "bookId": qstr("bookId"),
                "id": qstr("id"),
            }),
        ),
        ("GET", "/api/bookshelf/topping") => ("bookshelf.topping", json!({})),
        ("GET", "/api/msg/unread") => ("msg.unread", json!({})),
        ("GET", "/api/msg/notifications") => ("msg.notifications", json!({})),
        ("GET", "/api/msg/interactions") => (
            "msg.interactions",
            json!({
                "offset": qstr("offset").parse::<usize>().unwrap_or(0),
                "count": qstr("count").parse::<usize>().ok(),
            }),
        ),
        _ => return None,
    };
    Some(
        core.dispatch_session(sid, action, params)
            .await
            .map(|v| (200, v))
            .map_err(map_err),
    )
}

fn map_err(msg: String) -> (u16, String) {
    if msg.starts_with("SESSION_EXPIRED:") || msg.contains("请先登录") {
        (401, msg.trim_start_matches("SESSION_EXPIRED:").to_string())
    } else if msg.contains("参数无效") || msg.contains("缺少") {
        (400, msg)
    } else {
        (502, msg)
    }
}

async fn handle_image(stream: &mut TcpStream, req: &HttpRequest, core: &Arc<AppCore>) {
    if req.method != "GET" && req.method != "HEAD" {
        write_json(stream, 405, &json!({ "error": "Method Not Allowed" }), "").await;
        return;
    }
    let (q, _) = parse_query_map(&req.query);
    let url = q.get("u").cloned().unwrap_or_default();
    if url.is_empty() {
        write_json(stream, 400, &json!({ "error": "缺少图片地址" }), "").await;
        return;
    }
    match core.fetch_image(&url).await {
        Ok((ctype, bytes)) => {
            write_bytes(stream, 200, &ctype, &bytes, req.method == "HEAD", "").await;
        }
        Err(e) => {
            write_json(stream, 404, &json!({ "error": e }), "").await;
        }
    }
}

async fn handle_media(stream: &mut TcpStream, req: &HttpRequest, core: &Arc<AppCore>) {
    if req.method != "GET" && req.method != "HEAD" {
        write_json(stream, 405, &json!({ "error": "Method Not Allowed" }), "").await;
        return;
    }
    let rest = req.path.strip_prefix("/media/").unwrap_or("");
    let vid = rest.strip_suffix(".mp4").unwrap_or(rest);
    if vid.is_empty() || !vid.bytes().all(|b| b.is_ascii_digit()) {
        write_json(stream, 404, &json!({ "error": "Invalid vid" }), "").await;
        return;
    }
    let range_hdr = req.headers.get("range").map(|s| s.as_str());
    let is_head = req.method == "HEAD";
    let (q_map, _) = parse_query_map(&req.query);
    let force_online = q_map.get("online").map(|s| s == "1").unwrap_or(false);

    // 若本地已完成离线下载且未强制在线切清晰度（且非多用户隔离模式），直接按磁盘分块流式输出，避免整片加载到内存
    if !force_online && !core.session_isolation() {
        if let Some(local_path) = core.downloader.get_local_path(vid) {
            if stream_local_file(stream, &local_path, range_hdr, is_head).await.is_ok() {
                return;
            }
        }
    }

    let q_pref = q_map.get("q").map(|s| s.as_str()).unwrap_or("");
    let Some(ref ms) = core.media_server else {
        write_json(stream, 503, &json!({ "error": "本地流式媒体服务已通过配置禁用" }), "").await;
        return;
    };
    if let Err(e) = ms
        .stream_range(vid, q_pref, range_hdr, is_head, stream)
        .await
    {
        write_json(stream, 502, &json!({ "error": e }), "").await;
    }
}

async fn stream_local_file(
    stream: &mut TcpStream,
    path: &str,
    range_hdr: Option<&str>,
    is_head: bool,
) -> Result<(), String> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| e.to_string())?;
    let meta = file.metadata().await.map_err(|e| e.to_string())?;
    let total = meta.len() as usize;
    if total == 0 {
        return Err("空文件".into());
    }
    let (start, end, partial) = match range_hdr {
        Some(rng) => match parse_byte_range(rng, total) {
            Some((s, e)) => (s, e, true),
            None => {
                let hdr = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                let _ = stream.flush().await;
                return Ok(());
            }
        },
        None => (0, total - 1, false),
    };
    let len = end - start + 1;
    let hdr = if partial {
        format!(
            "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Type: video/mp4\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
        )
    } else {
        format!(
            "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Type: video/mp4\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
        )
    };
    stream
        .write_all(hdr.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    if !is_head {
        file.seek(SeekFrom::Start(start as u64))
            .await
            .map_err(|e| e.to_string())?;
        let mut remaining = len;
        let mut buf = [0u8; 64 * 1024];
        while remaining > 0 {
            let chunk = remaining.min(buf.len());
            let n = file
                .read(&mut buf[..chunk])
                .await
                .map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            stream
                .write_all(&buf[..n])
                .await
                .map_err(|e| e.to_string())?;
            remaining -= n;
        }
    }
    let _ = stream.flush().await;
    Ok(())
}

fn emoji_etag(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("\"e-{hash:016x}\"")
}

fn etag_matches(if_none_match: Option<&str>, etag: &str) -> bool {
    let Some(hdr) = if_none_match else {
        return false;
    };
    let clean_target = etag.trim_matches('"');
    hdr.split(',').any(|part| {
        let p = part.trim();
        let p = p.strip_prefix("W/").unwrap_or(p).trim();
        p == "*" || p == etag || p.trim_matches('"') == clean_target
    })
}

fn is_immutable_cdn_asset(path: &str) -> bool {
    path.starts_with("/shared/emoji/") || path.starts_with("/shared/ai/")
}

async fn handle_immutable_asset(stream: &mut TcpStream, req: &HttpRequest, core: &Arc<AppCore>) {
    if req.method != "GET" && req.method != "HEAD" {
        write_json(stream, 405, &json!({ "error": "Method Not Allowed" }), "").await;
        return;
    }
    let Some((mime, bytes)) = core.load_static_asset(&req.path) else {
        write_json(stream, 404, &json!({ "error": "Not Found" }), "").await;
        return;
    };
    let etag = emoji_etag(&bytes);
    let cache = "public, max-age=31536000, immutable";
    let extra = format!("ETag: {etag}\r\n");
    if etag_matches(req.headers.get("if-none-match").map(|s| s.as_str()), &etag) {
        write_bytes_with_cache(stream, 304, mime, &[], true, cache, &extra).await;
        return;
    }
    write_bytes_with_cache(
        stream,
        200,
        mime,
        &bytes,
        req.method == "HEAD",
        cache,
        &extra,
    )
    .await;
}

async fn write_json(stream: &mut TcpStream, status: u16, val: &Value, extra: &str) {
    let bytes = serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec());
    write_bytes(stream, status, "application/json; charset=utf-8", &bytes, false, extra).await;
}

async fn write_bytes(
    stream: &mut TcpStream,
    status: u16,
    mime: &str,
    bytes: &[u8],
    head_only: bool,
    extra: &str,
) {
    write_bytes_with_cache(stream, status, mime, bytes, head_only, "no-store", extra).await;
}

fn build_http_head(
    status: u16,
    mime: &str,
    content_len: usize,
    cache_control: &str,
    extra: &str,
) -> String {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Bad Gateway",
    };
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {mime}\r\nContent-Length: {content_len}\r\nCache-Control: {cache_control}\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n{extra}Connection: close\r\n\r\n"
    )
}

async fn write_bytes_with_cache(
    stream: &mut TcpStream,
    status: u16,
    mime: &str,
    bytes: &[u8],
    head_only: bool,
    cache_control: &str,
    extra: &str,
) {
    let hdr = build_http_head(status, mime, bytes.len(), cache_control, extra);
    let _ = stream.write_all(hdr.as_bytes()).await;
    if !head_only && !bytes.is_empty() {
        let _ = stream.write_all(bytes).await;
    }
    let _ = stream.flush().await;
}

#[allow(dead_code)]
fn _unused(_: Gear) {}

#[allow(dead_code)]
fn parse_proc_status_kb(text: &str) -> Option<(u64, u64)> {
    let mut rss_kb = None;
    let mut vm_kb = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss_kb = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok());
        } else if let Some(rest) = line.strip_prefix("VmSize:") {
            vm_kb = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok());
        }
    }
    match (rss_kb, vm_kb) {
        (Some(r), Some(v)) => Some((r, v)),
        (Some(r), None) => Some((r, r)),
        _ => None,
    }
}

fn read_process_memory() -> Value {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        if let Some((rss_kb, vm_size_kb)) = parse_proc_status_kb(&status) {
            return json!({
                "rssKb": rss_kb,
                "vmSizeKb": vm_size_kb,
            });
        }
    }
    Value::Null
}

async fn probe_url(client: &reqwest::Client, url: &str) -> (bool, Option<u64>, Option<u16>) {
    let t0 = Instant::now();
    match client.head(url).timeout(Duration::from_secs(3)).send().await {
        Ok(resp) => (
            true,
            Some(t0.elapsed().as_millis() as u64),
            Some(resp.status().as_u16()),
        ),
        Err(_) => (false, None, None),
    }
}

async fn build_diagnostics(core: &AppCore, probe: bool) -> Value {
    let caps = core.capabilities();
    let isolated = core.session_isolation();
    let downloads = if isolated {
        json!({
            "total": 0,
            "active": 0,
            "completed": 0,
            "failed": 0,
        })
    } else {
        let tasks = core.downloader.list_slim();
        let mut active = 0usize;
        let mut completed = 0usize;
        let mut failed = 0usize;
        for t in &tasks {
            match t.get("status").and_then(|v| v.as_str()).unwrap_or("") {
                "queued" | "downloading" => active += 1,
                "completed" => completed += 1,
                "failed" => failed += 1,
                _ => {}
            }
        }
        json!({
            "total": tasks.len(),
            "active": active,
            "completed": completed,
            "failed": failed,
        })
    };
    let network = if probe && !isolated {
        let (up_fut, upd_fut) = (
            probe_url(&core.http, "https://api5-normal-sinfonlinea.fqnovel.com/"),
            probe_url(&core.http, DEFAULT_CORE_UPDATE_URL),
        );
        let ((up_ok, up_ms, up_code), (upd_ok, upd_ms, upd_code)) = tokio::join!(up_fut, upd_fut);
        json!({
            "probed": true,
            "upstreamOk": up_ok,
            "upstreamMs": up_ms,
            "upstreamStatus": up_code,
            "updateOk": upd_ok,
            "updateMs": upd_ms,
            "updateStatus": upd_code,
        })
    } else {
        json!({ "probed": false })
    };

    json!({
        "core": {
            "version": CORE_VERSION,
            "abiVersion": CORE_ABI_VERSION,
            "target": crate::config::current_target_id(),
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "hostKind": if caps.desktop { "pc" } else { "web" },
            "uptimeSec": uptime_secs(),
        },
        "memory": read_process_memory(),
        "downloads": downloads,
        "network": network,
    })
}

#[cfg(test)]
mod tests {
    use super::{build_http_head, emoji_etag, etag_matches, is_immutable_cdn_asset, parse_proc_status_kb};

    #[test]
    fn immutable_cdn_matcher_covers_emoji_and_ai_assets() {
        assert!(is_immutable_cdn_asset("/shared/emoji/e1.webp"));
        assert!(is_immutable_cdn_asset("/shared/ai/websr.js"));
        assert!(is_immutable_cdn_asset("/shared/ai/cnn-m.bin"));
        assert!(!is_immutable_cdn_asset("/pc/app.js"));
    }

    #[test]
    fn proc_status_parser_extracts_rss_and_vmsize() {
        let sample = "Name:\tlvguo-web\nVmSize:\t  123456 kB\nVmRSS:\t   24680 kB\nThreads:\t8\n";
        assert_eq!(parse_proc_status_kb(sample), Some((24680, 123456)));
        assert_eq!(parse_proc_status_kb("Name:\tx\n"), None);
        #[cfg(target_os = "linux")]
        {
            let m = super::read_process_memory();
            assert!(m["rssKb"].as_u64().unwrap_or(0) > 0);
        }
    }

    #[test]
    fn emoji_etag_is_deterministic_and_distinct() {
        let a1 = emoji_etag(b"webp-emoji-1");
        let a2 = emoji_etag(b"webp-emoji-1");
        let b1 = emoji_etag(b"webp-emoji-2");
        assert_eq!(a1, a2);
        assert_ne!(a1, b1);
        assert!(a1.starts_with("\"e-") && a1.ends_with('"'));
    }

    #[test]
    fn etag_matching_handles_exact_weak_and_list() {
        let tag = emoji_etag(b"payload");
        assert!(etag_matches(Some(&tag), &tag));
        let weak = format!("W/{tag}");
        assert!(etag_matches(Some(&weak), &tag));
        let list = format!("\"other\", {tag}");
        assert!(etag_matches(Some(&list), &tag));
        assert!(!etag_matches(Some("\"other\""), &tag));
        assert!(!etag_matches(None, &tag));
    }

    #[test]
    fn emoji_cache_headers_omit_set_cookie() {
        let tag = emoji_etag(b"payload");
        let extra = format!("ETag: {tag}\r\n");
        let head = build_http_head(
            200,
            "image/webp",
            7,
            "public, max-age=31536000, immutable",
            &extra,
        );
        assert!(head.contains("Cache-Control: public, max-age=31536000, immutable"));
        assert!(head.contains(&format!("ETag: {tag}")));
        assert!(!head.contains("Set-Cookie"));
        let head304 = build_http_head(
            304,
            "image/webp",
            0,
            "public, max-age=31536000, immutable",
            &extra,
        );
        assert!(head304.starts_with("HTTP/1.1 304 Not Modified\r\n"));
        let head403 = build_http_head(403, "application/json", 2, "no-store", "");
        assert!(head403.starts_with("HTTP/1.1 403 Forbidden\r\n"));
    }

    #[test]
    fn read_request_handles_valid_and_truncated_body() {
        use tokio::io::AsyncWriteExt;
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            // 1. 正常 POST JSON 请求体
            let client = tokio::spawn(async move {
                let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
                let payload = r#"{"action":"core.info","params":{}}"#;
                let req = format!(
                    "POST /api/call HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                s.write_all(req.as_bytes()).await.unwrap();
                s.shutdown().await.unwrap();
            });
            let (mut srv, _) = listener.accept().await.unwrap();
            let parsed = super::read_request(&mut srv).await.unwrap().unwrap();
            assert_eq!(parsed.method, "POST");
            assert_eq!(parsed.path, "/api/call");
            assert_eq!(
                String::from_utf8(parsed.body).unwrap(),
                r#"{"action":"core.info","params":{}}"#
            );
            client.await.unwrap();

            // 2. 截断的请求体（声称 50 字节但仅发 5 字节即断开）
            let client2 = tokio::spawn(async move {
                let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
                let req = "POST /api/call HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 50\r\n\r\nhello";
                s.write_all(req.as_bytes()).await.unwrap();
                s.shutdown().await.unwrap();
            });
            let (mut srv2, _) = listener.accept().await.unwrap();
            let err = super::read_request(&mut srv2).await.unwrap_err();
            assert!(err.contains("请求体读取不完整"), "unexpected err: {err}");
            client2.await.unwrap();
        });
    }
}
