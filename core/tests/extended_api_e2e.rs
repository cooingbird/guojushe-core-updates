use lvguo_core::config::{CoreInitConfig, UpdateChannelMode};
use lvguo_core::http_server;
use lvguo_core::runtime::{init_core, shutdown_core};
use reqwest::Client;
use serde_json::{json, Value};
use std::time::Instant;
use uuid::Uuid;

struct CaseResult {
    name: String,
    layer: &'static str,
    ok: bool,
    ms: u128,
    detail: String,
}

fn summarize_val(v: &Value) -> String {
    if let Some(obj) = v.as_object() {
        let mut parts = Vec::new();
        for key in [
            "total",
            "count",
            "hasMore",
            "shortUrl",
            "uniqueShareId",
            "inBookshelf",
            "text",
            "bookId",
            "name",
            "userName",
            "userId",
            "listType",
            "updatedAt",
        ] {
            if let Some(val) = obj.get(key) {
                if !val.is_null() {
                    let s = match val {
                        Value::String(st) => {
                            let short: String = st.chars().take(48).collect();
                            format!("{}=\"{}\"", key, short)
                        }
                        _ => format!("{}={}", key, val),
                    };
                    parts.push(s);
                }
            }
        }
        for arr_key in ["items", "books", "groups", "chapters", "tags", "users", "list", "comments"] {
            if let Some(arr) = obj.get(arr_key).and_then(Value::as_array) {
                parts.push(format!("{}.len={}", arr_key, arr.len()));
            }
        }
        if parts.is_empty() {
            let keys: Vec<&str> = obj.keys().take(8).map(|k| k.as_str()).collect();
            format!("keys=[{}]", keys.join(","))
        } else {
            parts.join(", ")
        }
    } else {
        let s = v.to_string();
        s.chars().take(80).collect()
    }
}

async fn http_get_json(client: &Client, base: &str, path: &str) -> Result<(u16, Value), String> {
    let url = format!("{}{}", base, path);
    let resp = client.get(&url).send().await.map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    let val: Value = serde_json::from_str(&text)
        .unwrap_or_else(|_| json!({ "_raw": text.chars().take(160).collect::<String>() }));
    Ok((status, val))
}

async fn http_post_json(
    client: &Client,
    base: &str,
    path: &str,
    body: Value,
) -> Result<(u16, Value), String> {
    let url = format!("{}{}", base, path);
    let resp = client
        .post(&url)
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    let val: Value = serde_json::from_str(&text)
        .unwrap_or_else(|_| json!({ "_raw": text.chars().take(160).collect::<String>() }));
    Ok((status, val))
}

#[test]
#[ignore = "requires live upstream network"]
fn extended_rpc_and_http_live_e2e() {
    let tmp_dir = std::env::temp_dir().join(format!("lvguo-ext-e2e-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).expect("create temp dir");

    let cfg = CoreInitConfig {
        data_dir: tmp_dir.to_string_lossy().to_string(),
        host_kind: "web".to_string(),
        update_mode: Some(UpdateChannelMode::Disabled),
        ..Default::default()
    };

    let core = init_core(cfg).expect("init_core");
    let (bind_addr, stop_tx) =
        http_server::start(core.clone(), "127.0.0.1:0").expect("start http_server");
    let base_url = if bind_addr.starts_with("http://") || bind_addr.starts_with("https://") {
        bind_addr
    } else {
        format!("http://{}", bind_addr)
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio rt");
    let (passed, total, failed) = rt.block_on(async {
    let http = Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .expect("reqwest client");

    let mut results: Vec<CaseResult> = Vec::new();

    // 0. CoreOptions hot-update check
    {
        let t0 = Instant::now();
        let set_res = core
            .dispatch(
                "core.set_options",
                json!({
                    "discoveryCacheTtlSecs": 180,
                    "celebrityCacheTtlSecs": 300,
                    "bookDirectoryCacheTtlSecs": 300,
                    "searchBookstoreTab": 2,
                    "searchHotLimit": 15,
                    "celebrityPageSize": 10,
                    "msgPageSize": 10,
                    "shareBaseUrl": "https://novelquickapp.com"
                }),
            )
            .await;
        let get_res = core.dispatch("core.info", json!({})).await;
        let ok = set_res.is_ok()
            && get_res
                .as_ref()
                .map(|v| {
                    v.pointer("/options/discoveryCacheTtlSecs")
                        .and_then(Value::as_u64)
                        == Some(180)
                })
                .unwrap_or(false);
        let detail = match (&set_res, &get_res) {
            (Ok(s), Ok(g)) => format!(
                "liveChanged={:?}, ttl={:?}",
                s.get("appliedLive"),
                g.pointer("/options/discoveryCacheTtlSecs")
            ),
            (Err(e), _) => format!("set err: {}", e),
            (_, Err(e)) => format!("info err: {}", e),
        };
        results.push(CaseResult {
            name: "core.set_options / core.info (8 extended opts)".into(),
            layer: "RPC",
            ok,
            ms: t0.elapsed().as_millis(),
            detail,
        });
    }

    let series_id = "7703820735365532734";
    let orig_book_id = "7644187755781573656";

    // Helper closure-like macro for RPC read calls
    macro_rules! check_rpc {
        ($name:expr, $action:expr, $params:expr) => {{
            let t0 = Instant::now();
            let res = core.dispatch($action, $params).await;
            let ms = t0.elapsed().as_millis();
            match &res {
                Ok(v) => results.push(CaseResult {
                    name: $name.to_string(),
                    layer: "RPC",
                    ok: true,
                    ms,
                    detail: summarize_val(v),
                }),
                Err(e) => results.push(CaseResult {
                    name: $name.to_string(),
                    layer: "RPC",
                    ok: false,
                    ms,
                    detail: format!("ERR: {}", e),
                }),
            }
            res
        }};
    }

    macro_rules! check_http_get {
        ($name:expr, $path:expr) => {{
            let t0 = Instant::now();
            let res = http_get_json(&http, &base_url, $path).await;
            let ms = t0.elapsed().as_millis();
            match &res {
                Ok((status, v)) if *status == 200 => results.push(CaseResult {
                    name: $name.to_string(),
                    layer: "HTTP",
                    ok: true,
                    ms,
                    detail: format!("200 {}", summarize_val(v)),
                }),
                Ok((status, v)) => results.push(CaseResult {
                    name: $name.to_string(),
                    layer: "HTTP",
                    ok: false,
                    ms,
                    detail: format!("HTTP {} {}", status, summarize_val(v)),
                }),
                Err(e) => results.push(CaseResult {
                    name: $name.to_string(),
                    layer: "HTTP",
                    ok: false,
                    ms,
                    detail: format!("NET ERR: {}", e),
                }),
            }
            res
        }};
    }

    // 1. Search discovery (5)
    let _ = check_rpc!("search.hot", "search.hot", json!({"limit": 10, "fresh": true}));
    let _ = check_http_get!("GET /api/search/hot (cache)", "/api/search/hot?limit=10");
    let _ = check_rpc!("search.hot_tags", "search.hot_tags", json!({"limit": 10, "fresh": true}));
    let _ = check_http_get!("GET /api/search/hot-tags", "/api/search/hot-tags?limit=10");
    let _ = check_rpc!("search.cue", "search.cue", json!({"limit": 5, "fresh": true}));
    let _ = check_http_get!("GET /api/search/cue", "/api/search/cue?limit=5");
    let _ = check_rpc!("search.rank_list", "search.rank_list", json!({"fresh": true}));
    let _ = check_http_get!("GET /api/search/rank-list", "/api/search/rank-list");
    let users_res = check_rpc!("search.users", "search.users", json!({"q": "柯淳", "page": 0, "count": 5}));
    let _ = check_http_get!("GET /api/search/users", "/api/search/users?q=%E6%9F%AF%E6%B7%B3&count=5");

    // Extract a real user_id / actor_id for user.* live testing
    let mut sample_uid = String::new();
    if let Ok(ref u) = users_res {
        if let Some(items) = u.get("items").and_then(Value::as_array) {
            for item in items {
                for k in ["userId", "id", "actorId"] {
                    if let Some(s) = item.get(k).and_then(Value::as_str) {
                        if !s.trim().is_empty() && s != "0" {
                            sample_uid = s.to_string();
                            break;
                        }
                    }
                }
                if !sample_uid.is_empty() {
                    break;
                }
            }
        }
    }

    // 2. Celebrity & creators (1 action, 3 modes)
    let celebs_hot = check_rpc!("celebrity.list (hot)", "celebrity.list", json!({"listType": "hot", "count": 5, "fresh": true}));
    let _ = check_http_get!("GET /api/celebrity/list?listType=hot", "/api/celebrity/list?listType=hot&count=5");
    let _ = check_rpc!("celebrity.list (all)", "celebrity.list", json!({"listType": "all", "count": 5, "fresh": true}));
    let _ = check_http_get!("GET /api/celebrity/list?listType=all", "/api/celebrity/list?listType=all&count=5");
    let _ = check_rpc!("celebrity.list (creators)", "celebrity.list", json!({"listType": "creators", "seriesId": series_id, "count": 10, "fresh": true}));
    let _ = check_http_get!("GET /api/celebrity/list?listType=creators", &format!("/api/celebrity/list?listType=creators&seriesId={}&count=10", series_id));

    if sample_uid.is_empty() {
        if let Ok(ref c) = celebs_hot {
            if let Some(items) = c.get("items").and_then(Value::as_array) {
                for item in items {
                    for k in ["userId", "actorId", "id"] {
                        if let Some(s) = item.get(k).and_then(Value::as_str) {
                            if !s.trim().is_empty() && s != "0" {
                                sample_uid = s.to_string();
                                break;
                            }
                        }
                    }
                    if !sample_uid.is_empty() {
                        break;
                    }
                }
            }
        }
    }
    println!(">>> Resolved sample_uid for user.* live tests: {:?}", sample_uid);

    // 3. Detail extension & recommendations (6)
    let _ = check_rpc!("detail.rank", "detail.rank", json!({"bookId": series_id, "fresh": true}));
    let _ = check_http_get!("GET /api/detail/rank", &format!("/api/detail/rank?bookId={}", series_id));
    let _ = check_rpc!("video.recommend_books", "video.recommend_books", json!({"seriesId": series_id, "fresh": true}));
    let _ = check_http_get!("GET /api/video/recommend-books", &format!("/api/video/recommend-books?seriesId={}", series_id));
    let _ = check_rpc!("category.daily_rank", "category.daily_rank", json!({"categoryIds": "1013", "fresh": true}));
    let _ = check_http_get!("GET /api/category/daily-rank", "/api/category/daily-rank?categoryIds=1013");
    let _ = check_rpc!("book.multi_detail (array)", "book.multi_detail", json!({"ids": [series_id, orig_book_id], "fresh": true}));
    let _ = check_http_get!("GET /api/book/multi-detail (csv)", &format!("/api/book/multi-detail?ids={},{}", series_id, orig_book_id));
    let _ = check_rpc!("book.extra", "book.extra", json!({"bookId": series_id, "fresh": true}));
    let _ = check_http_get!("GET /api/book/extra", &format!("/api/book/extra?bookId={}", series_id));
    let _ = check_rpc!("book.directory", "book.directory", json!({"bookId": orig_book_id, "fresh": true}));
    let _ = check_http_get!("GET /api/book/directory", &format!("/api/book/directory?bookId={}", orig_book_id));

    // 4. Share short url & info (2)
    let _ = check_rpc!("share.short_url (seriesId)", "share.short_url", json!({"seriesId": series_id}));
    let _ = check_http_get!("GET /api/share/short-url", &format!("/api/share/short-url?seriesId={}", series_id));
    let _ = check_rpc!("share.info", "share.info", json!({"seriesId": series_id}));
    let _ = check_http_get!("GET /api/share/info", &format!("/api/share/info?seriesId={}", series_id));

    // 5. User read APIs (6 read APIs)
    if !sample_uid.is_empty() {
        let _ = check_rpc!("user.profile", "user.profile", json!({"userId": sample_uid, "fresh": true}));
        let _ = check_http_get!("GET /api/user/profile", &format!("/api/user/profile?userId={}", sample_uid));
        let _ = check_rpc!("user.basic_info", "user.basic_info", json!({"userId": sample_uid, "fresh": true}));
        let _ = check_http_get!("GET /api/user/basic-info", &format!("/api/user/basic-info?userId={}", sample_uid));
        let _ = check_rpc!("user.comments", "user.comments", json!({"userId": sample_uid, "offset": 0, "count": 5}));
        let _ = check_http_get!("GET /api/user/comments", &format!("/api/user/comments?userId={}&count=5", sample_uid));
        let _ = check_rpc!("user.relations", "user.relations", json!({"userId": sample_uid, "offset": 0, "count": 5}));
        let _ = check_http_get!("GET /api/user/relations", &format!("/api/user/relations?userId={}&count=5", sample_uid));
    }
    let _ = check_rpc!("user.read_stat", "user.read_stat", json!({"bookId": series_id}));
    let _ = check_http_get!("GET /api/user/read-stat", &format!("/api/user/read-stat?bookId={}", series_id));
    let _ = check_rpc!("user.preferences", "user.preferences", json!({"fresh": true}));
    let _ = check_http_get!("GET /api/user/preferences", "/api/user/preferences");

    // 6. UGC emoticons + Bookshelf + Messages (6)
    let _ = check_rpc!("ugc.emoticons", "ugc.emoticons", json!({"keyword": "", "offset": 0, "count": 10}));
    let _ = check_http_get!("GET /api/ugc/emoticons", "/api/ugc/emoticons?count=10");
    let _ = check_rpc!("bookshelf.check", "bookshelf.check", json!({"bookId": series_id}));
    let _ = check_http_get!("GET /api/bookshelf/check", &format!("/api/bookshelf/check?bookId={}", series_id));
    let _ = check_rpc!("bookshelf.topping", "bookshelf.topping", json!({}));
    let _ = check_http_get!("GET /api/bookshelf/topping", "/api/bookshelf/topping");
    let _ = check_rpc!("msg.unread", "msg.unread", json!({}));
    let _ = check_http_get!("GET /api/msg/unread", "/api/msg/unread");
    let _ = check_rpc!("msg.notifications", "msg.notifications", json!({}));
    let _ = check_http_get!("GET /api/msg/notifications", "/api/msg/notifications");
    let _ = check_rpc!("msg.interactions", "msg.interactions", json!({"offset": 0, "count": 10}));
    let _ = check_http_get!("GET /api/msg/interactions", "/api/msg/interactions?count=10");

    // 7. Write/auth-gated APIs (4): verify param validation & unauthenticated guard (expect clean Err / 4xx, NOT panic/500)
    let write_cases = vec![
        ("user.follow (no-login)", "user.follow", "/api/user/follow", json!({"userId": sample_uid, "follow": true})),
        ("reviews.send (empty-text)", "reviews.send", "/api/reviews/send", json!({"bookId": series_id, "text": ""})),
        ("reviews.send (no-login)", "reviews.send", "/api/reviews/send", json!({"bookId": series_id, "text": "test"})),
        ("reviews.like (no-login)", "reviews.like", "/api/reviews/like", json!({"bookId": series_id, "commentId": "12345", "like": true})),
        ("reviews.delete (no-login)", "reviews.delete", "/api/reviews/delete", json!({"commentId": "12345"})),
    ];
    for (label, action, path, body) in write_cases {
        let t0 = Instant::now();
        let rpc_res = core.dispatch(action, body.clone()).await;
        let rpc_ms = t0.elapsed().as_millis();
        // Expect Err cleanly when unauthenticated or invalid param
        let rpc_ok = rpc_res.is_err();
        results.push(CaseResult {
            name: label.to_string(),
            layer: "RPC-GUARD",
            ok: rpc_ok,
            ms: rpc_ms,
            detail: match rpc_res {
                Err(e) => format!("rejected as expected: {}", e),
                Ok(v) => format!("UNEXPECTED OK: {}", summarize_val(&v)),
            },
        });

        let t1 = Instant::now();
        let http_res = http_post_json(&http, &base_url, path, body).await;
        let http_ms = t1.elapsed().as_millis();
        match http_res {
            Ok((status, v)) => {
                let guarded = (400..500).contains(&status);
                results.push(CaseResult {
                    name: format!("POST {} ({})", path, label),
                    layer: "HTTP-GUARD",
                    ok: guarded,
                    ms: http_ms,
                    detail: format!("HTTP {} {}", status, summarize_val(&v)),
                });
            }
            Err(e) => results.push(CaseResult {
                name: format!("POST {} ({})", path, label),
                layer: "HTTP-GUARD",
                ok: false,
                ms: http_ms,
                detail: format!("NET ERR: {}", e),
            }),
        }
    }

    let _ = stop_tx.send(true);

    let total = results.len();
    let passed = results.iter().filter(|r| r.ok).count();
    let failed = total - passed;

    println!("\n================ EXTENDED API E2E REPORT ================");
    for r in &results {
        println!(
            "[{}] {:10} {:45} {:>5}ms | {}",
            if r.ok { "PASS" } else { "FAIL" },
            r.layer,
            r.name,
            r.ms,
            r.detail
        );
    }
    println!("=========================================================");
    println!("SUMMARY: {}/{} passed, {} failed", passed, total, failed);
    (passed, total, failed)
    });

    drop(rt);
    shutdown_core();
    let _ = std::fs::remove_dir_all(&tmp_dir);
    assert_eq!(failed, 0, "{} extended API checks failed ({}/{} passed)", failed, passed, total);
}

#[test]
#[ignore = "requires live upstream network"]
fn inspect_extended_edge_payloads() {
    use std::sync::Arc;
    use lvguo_core::config::default_playback_config;
    use lvguo_core::upstream::account::Account;
    use lvguo_core::upstream::content::Content;
    use lvguo_core::upstream::device::{build_http_client, DeviceStore, UserJar};

    let tmp_dir = std::env::temp_dir().join(format!("lvguo-ext-inspect-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).expect("create temp dir");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("rt");

    rt.block_on(async {
        let http = build_http_client(15);
        let config = default_playback_config();
        let devices = Arc::new(DeviceStore::new_with_profile(
            &tmp_dir,
            http.clone(),
            config.device_profile.clone(),
        ));
        let user = Arc::new(UserJar::new(&tmp_dir));
        let acct = Account::new(&tmp_dir, http.clone(), devices.clone(), user);
        let content = Content::new_with_config(http, devices, config);

        // 1. Inspect raw upstream response for celebrity/list?list_type=1
        let raw_all = acct
            .signed(
                "https://api5-normal-sinfonlineb.fqnovel.com",
                "/reading/user/celebrity/list/v1/",
                &[
                    ("list_type".into(), "1".into()),
                    ("offset".into(), "0".into()),
                    ("count".into(), "5".into()),
                ],
                None,
            )
            .await;
        match raw_all {
            Ok(m) => {
                let dkeys: Vec<String> = m["data"]
                    .as_object()
                    .map(|o| o.keys().cloned().collect())
                    .unwrap_or_default();
                let preview: String = m["data"].to_string().chars().take(400).collect();
                println!("RAW celebrity list_type=1 code={} data_keys={:?} preview={}", m["code"], dkeys, preview);
            }
            Err(e) => println!("RAW celebrity list_type=1 ERR: {}", e),
        }

        // 2. Inspect user.profile, user.basic_info, user.comments, ugc.emoticons
        let uid = "7437059854415451416";
        for (label, res) in [
            ("user.profile", content.user_profile(&acct, uid, true).await),
            ("user.basic_info", content.user_basic_info(&acct, uid, true).await),
            ("user.comments", content.user_comments(&acct, uid, 0, Some(5)).await),
            ("user.relations(type=1)", content.user_relations(&acct, uid, 1, 0, Some(5)).await),
            ("user.relations(type=2)", content.user_relations(&acct, uid, 2, 0, Some(5)).await),
            ("ugc.emoticons", content.ugc_emoticons(&acct, "", 0, Some(5)).await),
            ("search.rank_list", content.search_rank_list(&acct, true).await),
        ] {
            match res {
                Ok(v) => {
                    let s: String = v.to_string().chars().take(300).collect();
                    println!("INSPECT {} => OK: {}", label, s);
                }
                Err(e) => println!("INSPECT {} => ERR: {}", label, e),
            }
        }
    });

    drop(rt);
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
