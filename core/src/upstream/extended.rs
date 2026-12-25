//! 从红果官方客户端协议梳理并验证通过的扩展接口集合。
//!
//! 覆盖：
//! - 搜索发现：热搜词、热搜标签、搜索框推荐热词、搜索热搜榜、演员/用户搜索
//! - 演员与主创：演员总榜/热门榜/单剧主创列表、用户主页资料、用户基础信息、用户历史评论、关注关系与关注/取关
//! - 详情扩展与推荐：详情同榜推荐、看剧推原著、分类日榜、批量详情、剧集扩展标志、原著完整章节目录
//! - 分享与书架：官方分享信息、官方短链生成、书架/收藏状态检查、收藏置顶读取与上报
//! - 剧评写操作与表情：发表整剧剧评、点赞/取消点赞整剧剧评、删除整剧剧评、评论表情包
//! - 个人统计、偏好与消息：观影/阅读统计、偏好分类标签、未读消息统计、系统通知列表、互动消息列表

use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};

use crate::upstream::account::Account;
use crate::upstream::content::{CacheVal, Content, Series};
use crate::upstream::device::{img_url, jnum, jstr, APP_HOST};

fn check_upstream_code(m: &Value, fallback_err: &str) -> Result<(), String> {
    let code = jnum(&m["code"]) as i64;
    if code == 0 {
        return Ok(());
    }
    let msg = jstr(&m["message"]);
    Err(if msg.is_empty() {
        format!("{fallback_err}（code={code}）")
    } else {
        format!("{msg}（code={code}）")
    })
}

fn require_login(acct: &Account, action_label: &str) -> Result<(), String> {
    if !acct.user.logged_in() {
        return Err(format!("请先登录红果账号后再{action_label}"));
    }
    Ok(())
}

fn viewer_scope(acct: &Account) -> String {
    if !acct.user.logged_in() {
        return "anon".to_string();
    }
    let snap = acct.user.snapshot();
    let seed = snap
        .get("uid_tt")
        .or_else(|| snap.get("uid_tt_ss"))
        .or_else(|| snap.get("sessionid"))
        .map(String::as_str)
        .unwrap_or("");
    if seed.is_empty() {
        return "anon".to_string();
    }
    // FNV-1a 64-bit 摘要，隔离不同账号缓存同时避免在缓存键里明文存 sessionid
    let mut h: u64 = 0xcbf29ce484222325;
    for b in seed.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("u:{h:016x}")
}

fn first_non_empty(vals: &[&Value]) -> String {
    for v in vals {
        let s = jstr(v);
        let t = s.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    String::new()
}

/// 红果号主页作品游标：携带账号、上游 cursor 与第一页查到的作品 tab。
fn encode_user_works_cursor(user_id: &str, next: &str, tab: i64, sub: i64) -> String {
    let payload = json!({
        "u": user_id,
        "n": next,
        "w": {"t": tab, "s": sub},
    });
    format!("w1.{}", URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes()))
}

fn decode_user_works_cursor(
    token: &str,
    user_id: &str,
) -> Result<(String, Option<(i64, i64)>), String> {
    let token = token.trim();
    if token.is_empty() {
        return Ok((String::new(), None));
    }
    let payload = token
        .strip_prefix("w1.")
        .ok_or_else(|| "作品游标无效".to_string())?;
    let raw = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| "作品游标无效".to_string())?;
    let value: Value =
        serde_json::from_slice(&raw).map_err(|_| "作品游标无效".to_string())?;
    let owner = jstr(&value["u"]);
    let next = jstr(&value["n"]);
    if owner != user_id || next.is_empty() {
        return Err("作品游标无效".to_string());
    }
    let tab = if value["w"].is_object() {
        Some((jnum(&value["w"]["t"]) as i64, jnum(&value["w"]["s"]) as i64))
    } else {
        None
    };
    Ok((next, tab))
}

/// 从主页 tab 列表中找到「剧作」对应的 tab/sub_tab。
fn parse_user_works_tab(m: &Value) -> Option<(i64, i64)> {
    let data = &m["data"];
    let mut tabs: Vec<&Value> = data["tabs"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
    if tabs.is_empty() && data["hightlight"].is_object() {
        tabs.push(&data["hightlight"]);
    }
    for tab in &tabs {
        if let Some(subs) = tab["sub_tabs"].as_array() {
            for sub in subs {
                if jstr(&sub["name"]).trim() == "剧作" {
                    return Some((jnum(&tab["tab_type"]) as i64, jnum(&sub["tab_type"]) as i64));
                }
            }
        }
    }
    for tab in &tabs {
        if jstr(&tab["name"]).trim() != "剧作" {
            continue;
        }
        let Some(subs) = tab["sub_tabs"].as_array() else { continue };
        let Some(first) = subs.first() else { continue };
        let chosen = subs
            .iter()
            .find(|s| jstr(&s["name"]).trim() == "全部")
            .unwrap_or(first);
        return Some((jnum(&tab["tab_type"]) as i64, jnum(&chosen["tab_type"]) as i64));
    }
    None
}

fn parse_user_works_page(m: &Value) -> (Vec<Series>, bool, String) {
    let mut items = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Some(rows) = m["data"]["data_list"].as_array() {
        for row in rows {
            let v = &row["video"];
            let id = jstr(&v["video_id"]).trim().to_string();
            let title = jstr(&v["common"]["title"]).trim().to_string();
            if id.is_empty() || id == "0" || title.is_empty() || !seen.insert(id.clone()) {
                continue;
            }
            items.push(Series {
                id,
                title,
                cover: img_url(&jstr(&v["common"]["cover"])),
                episodes: jnum(&v["expand"]["episode_cnt"]) as i32,
                plays: jnum(&v["stat"]["play_cnt"]) as i64,
                intro: jstr(&v["common"]["intro"]),
                category: String::new(),
                first_vid: String::new(),
                rank: 0,
                ..Default::default()
            });
        }
    }
    let info = &m["data"]["common_list_info"];
    let has_more = info["has_more"].as_bool().unwrap_or_else(|| jnum(&info["has_more"]) > 0.0);
    let cursor = jstr(&info["cursor"]);
    (items, has_more, cursor)
}

fn normalize_hot_item(row: &Value) -> Option<Value> {
    let title = first_non_empty(&[&row["tag_title"], &row["title"], &row["word"]]);
    if title.is_empty() {
        return None;
    }
    let data = jstr(&row["data"]);
    let tag_type = jnum(&row["tag_type"]) as i32;
    let is_hot = row["is_hot"].as_bool().unwrap_or_else(|| jnum(&row["is_hot"]) > 0.0);
    Some(json!({
        "title": title,
        "data": data,
        "tagId": jstr(&row["tag_id"]),
        "tagType": tag_type,
        "isHot": is_hot,
        "attached": jstr(&row["tag_attached"]),
        "icon": img_url(&jstr(&row["pic_url"])),
    }))
}

fn normalize_book_brief(row: &Value) -> Option<Value> {
    let id = first_non_empty(&[&row["book_id"], &row["series_id"], &row["id"]]);
    let title = first_non_empty(&[&row["book_name"], &row["series_name"], &row["title"]]);
    if id.is_empty() && title.is_empty() {
        return None;
    }
    let cover = img_url(&first_non_empty(&[
        &row["thumb_url"],
        &row["horiz_thumb_url"],
        &row["audio_thumb_uri"],
        &row["cover"],
    ]));
    Some(json!({
        "id": id,
        "title": title,
        "cover": cover,
        "author": jstr(&row["author"]),
        "category": first_non_empty(&[&row["category"], &row["tags"]]),
        "score": jstr(&row["score"]),
        "intro": first_non_empty(&[&row["abstract"], &row["book_abstract_v2"], &row["intro"]]),
        "wordCount": jnum(&row["word_number"]) as i64,
        "episodeCount": jnum(&row["serial_count"]) as i64,
        "creationStatus": jstr(&row["creation_status"]),
        "readCount": first_non_empty(&[&row["read_count"], &row["read_cnt_text"]]),
    }))
}

fn normalize_celebrity_user(row: &Value) -> Option<Value> {
    let base = if row.get("base_info").and_then(Value::as_object).is_some() {
        &row["base_info"]
    } else {
        row
    };
    let name = first_non_empty(&[
        &base["user_name"],
        &base["celebrity_name"],
        &base["name"],
        &base["nick_name"],
        &row["celebrity_name"],
        &row["name"],
    ]);
    let actor_id = first_non_empty(&[
        &base["actor_id_str"],
        &base["actor_id"],
        &base["celebrity_id"],
        &base["user_id_str"],
        &base["user_id"],
        &row["actor_id"],
        &row["celebrity_id"],
        &row["user_id"],
    ]);
    let encode_user_id = first_non_empty(&[
        &base["encode_user_id"],
        &base["encrypted_celebrity_id"],
        &row["encode_user_id"],
        &row["encrypted_celebrity_id"],
    ]);
    let user_id = first_non_empty(&[
        &base["user_id"],
        &base["user_id_str"],
        &row["user_id"],
        &row["user_id_str"],
    ]);
    if name.is_empty() && actor_id.is_empty() && encode_user_id.is_empty() {
        return None;
    }
    let avatar = img_url(&first_non_empty(&[
        &base["user_avatar"],
        &base["avatar_url"],
        &base["avatar"],
        &row["avatar"],
    ]));
    Some(json!({
        "name": name,
        "actorId": actor_id,
        "userId": user_id,
        "encodeUserId": encode_user_id,
        "avatar": avatar,
        "description": first_non_empty(&[&base["description"], &base["intro"], &row["description"], &row["intro"]]),
        "gender": jnum(&base["gender"]) as i32,
        "fansCount": first_non_empty(&[&row["fans_count"], &row["follower_count"], &base["fans_count"]]),
        "worksCount": jnum(&row["works_count"]) as i64,
        "role": first_non_empty(&[&row["role_name"], &row["group_type"]]),
    }))
}

impl Content {
    // =========================================================================
    // 1. 搜索发现：热搜词 / 热搜标签 / 搜索框推荐词 / 搜索热搜榜 / 搜演员用户
    // =========================================================================

    /// 热门搜索词（`/reading/bookapi/search/hot-search/v1/`）。
    pub async fn search_hot(
        &self,
        acct: &Account,
        tab: Option<i32>,
        limit: Option<usize>,
        force_refresh: bool,
    ) -> Result<Value, String> {
        let opts = self.opts();
        let tab_val = tab.unwrap_or_else(|| opts.effective_search_bookstore_tab()).clamp(0, 20);
        let lim = limit.unwrap_or_else(|| opts.effective_search_hot_limit()).clamp(1, 50);
        let ttl = opts.effective_discovery_cache_ttl_secs();
        let key = format!("ext:search_hot:{tab_val}:{lim}");
        if !force_refresh && ttl > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&key) {
                return Ok(v);
            }
        }
        let q = vec![
            ("bookstore_tab".into(), tab_val.to_string()),
            ("limit".into(), lim.to_string()),
        ];
        let m = acct
            .signed(APP_HOST, "/reading/bookapi/search/hot-search/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "热搜加载失败")?;
        let items: Vec<Value> = m["data"]
            .as_array()
            .map(|a| a.iter().filter_map(normalize_hot_item).collect())
            .unwrap_or_default();
        let out = json!({
            "tab": tab_val,
            "total": items.len(),
            "items": items,
        });
        if ttl > 0 {
            self.put_cached(key, CacheVal::Json(out.clone()), Duration::from_secs(ttl));
        }
        Ok(out)
    }

    /// 热门搜索标签（`/reading/bookapi/search/hot-tag/v1/`）。
    pub async fn search_hot_tags(
        &self,
        acct: &Account,
        tab: Option<i32>,
        limit: Option<usize>,
        force_refresh: bool,
    ) -> Result<Value, String> {
        let opts = self.opts();
        let tab_val = tab.unwrap_or_else(|| opts.effective_search_bookstore_tab()).clamp(0, 20);
        let lim = limit.unwrap_or_else(|| opts.effective_search_hot_limit()).clamp(1, 50);
        let ttl = opts.effective_discovery_cache_ttl_secs();
        let key = format!("ext:search_hot_tags:{tab_val}:{lim}");
        if !force_refresh && ttl > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&key) {
                return Ok(v);
            }
        }
        let q = vec![
            ("bookstore_tab".into(), tab_val.to_string()),
            ("limit".into(), lim.to_string()),
        ];
        let m = acct
            .signed(APP_HOST, "/reading/bookapi/search/hot-tag/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "热搜标签加载失败")?;
        let items: Vec<Value> = m["data"]
            .as_array()
            .map(|a| a.iter().filter_map(normalize_hot_item).collect())
            .unwrap_or_default();
        let out = json!({
            "tab": tab_val,
            "total": items.len(),
            "items": items,
        });
        if ttl > 0 {
            self.put_cached(key, CacheVal::Json(out.clone()), Duration::from_secs(ttl));
        }
        Ok(out)
    }

    /// 搜索框默认推荐热词（`/reading/bookapi/search/cue/v1/`）。
    pub async fn search_cue(
        &self,
        acct: &Account,
        tab: Option<i32>,
        limit: Option<usize>,
        force_refresh: bool,
    ) -> Result<Value, String> {
        let opts = self.opts();
        let tab_val = tab.unwrap_or_else(|| opts.effective_search_bookstore_tab()).clamp(0, 20);
        let lim = limit.unwrap_or_else(|| opts.effective_search_hot_limit()).clamp(1, 50);
        let ttl = opts.effective_discovery_cache_ttl_secs();
        let key = format!("ext:search_cue:{tab_val}:{lim}");
        if !force_refresh && ttl > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&key) {
                return Ok(v);
            }
        }
        let q = vec![
            ("bookstore_tab".into(), tab_val.to_string()),
            ("limit".into(), lim.to_string()),
        ];
        let m = acct
            .signed(APP_HOST, "/reading/bookapi/search/cue/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "搜索推荐词加载失败")?;
        let d = &m["data"];
        let tags: Vec<String> = d["display_tag"]
            .as_array()
            .map(|a| a.iter().map(|x| jstr(&x["text"])).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        let out = json!({
            "tab": tab_val,
            "candType": jstr(&m["cand_type"]),
            "text": first_non_empty(&[&d["text"], &d["display_text"]]),
            "displayText": jstr(&d["display_text"]),
            "bookId": jstr(&d["book_id"]),
            "recommendGroupId": jstr(&d["recommend_group_id"]),
            "tags": tags,
            "queryTypes": d["query_types"].clone(),
            "isDefault": d["is_default"].as_bool().unwrap_or(false),
        });
        if ttl > 0 {
            self.put_cached(key, CacheVal::Json(out.clone()), Duration::from_secs(ttl));
        }
        Ok(out)
    }

    /// 搜索热搜榜（`/reading/bookapi/search/rank_list/v1/`）。
    pub async fn search_rank_list(
        &self,
        acct: &Account,
        force_refresh: bool,
    ) -> Result<Value, String> {
        let ttl = self.opts().effective_discovery_cache_ttl_secs();
        let key = "ext:search_rank_list".to_string();
        if !force_refresh && ttl > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&key) {
                return Ok(v);
            }
        }
        let m = acct
            .signed(APP_HOST, "/reading/bookapi/search/rank_list/v1/", &[], None)
            .await?;
        check_upstream_code(&m, "搜索热搜榜加载失败")?;
        let mut boards = Vec::new();
        if let Some(arr) = m["data"].as_array() {
            for cell in arr {
                let items: Vec<Value> = cell["search_tag_data"]
                    .as_array()
                    .map(|a| a.iter().filter_map(normalize_hot_item).collect())
                    .unwrap_or_default();
                boards.push(json!({
                    "id": jnum(&cell["cell_id"]) as i64,
                    "name": jstr(&cell["cell_name"]),
                    "updatedText": jstr(&cell["cell_alias"]),
                    "items": items,
                }));
            }
        }
        let out = json!({
            "total": boards.len(),
            "boards": boards,
        });
        if ttl > 0 {
            self.put_cached(key, CacheVal::Json(out.clone()), Duration::from_secs(ttl));
        }
        Ok(out)
    }

    /// 搜索演员 / 创作者 / 用户（`/reading/user/search/v1/` + `/reading/bookapi/search/user-info/v1/` 聚合）。
    pub async fn search_users(
        &self,
        acct: &Account,
        query: &str,
        page: usize,
        count: Option<usize>,
    ) -> Result<Value, String> {
        let q_trim = query.trim();
        if q_trim.is_empty() {
            return Err("缺少搜索关键词".into());
        }
        let size = count
            .unwrap_or_else(|| self.opts().effective_celebrity_page_size())
            .clamp(1, 50);
        let safe_page = page.min(100_000);
        let q1 = vec![
            ("username".into(), q_trim.to_string()),
            ("page_index".into(), safe_page.to_string()),
            ("page_size".into(), size.to_string()),
        ];
        let mut items: Vec<Value> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut total = 0i64;

        if let Ok(m) = acct
            .signed(APP_HOST, "/reading/user/search/v1/", &q1, None)
            .await
        {
            if jnum(&m["code"]) as i64 == 0 {
                total = jnum(&m["data"]["total"]) as i64;
                if let Some(arr) = m["data"]["user_list"].as_array() {
                    for row in arr {
                        if let Some(u) = normalize_celebrity_user(row) {
                            let dedup = format!("{}|{}", jstr(&u["actorId"]), jstr(&u["name"]));
                            if seen.insert(dedup) {
                                items.push(u);
                            }
                        }
                    }
                }
            }
        }

        // 若主接口结果较少，补充 /reading/bookapi/search/user-info/v1/ 中的演员卡片
        if items.len() < size {
            let offset = safe_page.saturating_mul(size);
            let q2 = vec![
                ("query".into(), q_trim.to_string()),
                ("offset".into(), offset.to_string()),
                ("count".into(), size.to_string()),
            ];
            if let Ok(m2) = acct
                .signed(APP_HOST, "/reading/bookapi/search/user-info/v1/", &q2, None)
                .await
            {
                if jnum(&m2["code"]) as i64 == 0 {
                    if let Some(cells) = m2["data"].as_array() {
                        for cell in cells {
                            for key_name in ["celebrity_user_list", "user_list", "author_list"] {
                                if let Some(arr) = cell[key_name].as_array() {
                                    for row in arr {
                                        if let Some(u) = normalize_celebrity_user(row) {
                                            let dedup = format!(
                                                "{}|{}",
                                                jstr(&u["actorId"]),
                                                jstr(&u["name"])
                                            );
                                            if seen.insert(dedup) {
                                                items.push(u);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let total_final = total.max(items.len() as i64);
        let has_more = safe_page.saturating_add(1).saturating_mul(size) < (total_final as usize);
        Ok(json!({
            "query": q_trim,
            "page": safe_page,
            "total": total_final,
            "hasMore": has_more,
            "items": items,
        }))
    }

    // =========================================================================
    // 2. 演员 / 明星列表 & 主创人员 & 用户资料 / 关注
    // =========================================================================

    /// 演员/明星列表或单剧主创列表（`/reading/user/celebrity/list/v1/`）。
    /// `list_type`: `"all"` (1) | `"hot"` (2) | `"creators"` (3, 需传 `series_id`)。
    pub async fn celebrity_catalog(
        &self,
        acct: &Account,
        list_type: &str,
        series_id: Option<&str>,
        offset: usize,
        count: Option<usize>,
        force_refresh: bool,
    ) -> Result<Value, String> {
        let opts = self.opts();
        let size = count.unwrap_or_else(|| opts.effective_celebrity_page_size()).clamp(1, 50);
        let type_num = match list_type.trim().to_ascii_lowercase().as_str() {
            "all" | "1" => 1,
            "creators" | "main" | "main_creators" | "3" => 3,
            _ => 2, // hot
        };
        let sid = series_id.unwrap_or("").trim();
        if type_num == 3 && sid.is_empty() {
            return Err("查询主创列表需要提供 seriesId".into());
        }
        let ttl = opts.effective_celebrity_cache_ttl_secs();
        let key = format!("ext:celebrity_list:{type_num}:{sid}:{offset}:{size}");
        if !force_refresh && ttl > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&key) {
                return Ok(v);
            }
        }
        let mut q = vec![
            ("list_type".into(), type_num.to_string()),
            ("offset".into(), offset.to_string()),
            ("count".into(), size.to_string()),
        ];
        if !sid.is_empty() {
            q.push(("series_id".into(), sid.to_string()));
        }
        let m = acct
            .signed(APP_HOST, "/reading/user/celebrity/list/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "演员列表加载失败")?;
        let d = &m["data"];

        let mut items: Vec<Value> = Vec::new();
        let mut groups: Vec<Value> = Vec::new();

        if let Some(arr) = d["hot_celebrity_user_list"].as_array() {
            for row in arr {
                if let Some(u) = normalize_celebrity_user(row) {
                    items.push(u);
                }
            }
        }
        if let Some(arr) = d["main_creator_user_list"].as_array() {
            for g in arr {
                let role = jstr(&g["group_type"]);
                let mut members = Vec::new();
                if let Some(us) = g["ugc_user_infos"].as_array() {
                    for row in us {
                        if let Some(mut u) = normalize_celebrity_user(row) {
                            if jstr(&u["role"]).is_empty() && !role.is_empty() {
                                u["role"] = json!(role);
                            }
                            items.push(u.clone());
                            members.push(u);
                        }
                    }
                }
                groups.push(json!({
                    "role": role,
                    "totalCount": jnum(&g["total_count"]) as i64,
                    "members": members,
                }));
            }
        }
        // list_type=1 时上游返回按首字母分组的 Map 对象 {"A": [...], "B": [...]}，同时兼容数组形态
        if items.is_empty() {
            let map_val = if !d["celebrity_map_list"].is_null() {
                &d["celebrity_map_list"]
            } else {
                &d["data"]["celebrity_map_list"]
            };
            if let Some(obj) = map_val.as_object() {
                let mut letters: Vec<&String> = obj.keys().collect();
                letters.sort();
                for letter in letters {
                    if let Some(us) = obj.get(letter).and_then(Value::as_array) {
                        let mut members = Vec::new();
                        for row in us {
                            if let Some(u) = normalize_celebrity_user(row) {
                                items.push(u.clone());
                                members.push(u);
                            }
                        }
                        if !members.is_empty() {
                            groups.push(json!({
                                "letter": letter,
                                "totalCount": members.len(),
                                "members": members,
                            }));
                        }
                    }
                }
            } else if let Some(map_list) = map_val.as_array() {
                for sec in map_list {
                    if let Some(us) = sec["celebrity_user_list"]
                        .as_array()
                        .or_else(|| sec["user_list"].as_array())
                    {
                        for row in us {
                            if let Some(u) = normalize_celebrity_user(row) {
                                items.push(u);
                            }
                        }
                    }
                }
            }
        }

        let has_more = d["has_more"].as_bool().unwrap_or(false);
        let out = json!({
            "listType": match type_num { 1 => "all", 3 => "creators", _ => "hot" },
            "seriesId": sid,
            "offset": offset,
            "hasMore": has_more,
            "total": items.len(),
            "items": items,
            "groups": groups,
        });
        if ttl > 0 {
            self.put_cached(key, CacheVal::Json(out.clone()), Duration::from_secs(ttl));
        }
        Ok(out)
    }

    /// 用户主页资料（`/reading/user/profile/get/v1/`）。
    pub async fn user_profile(
        &self,
        acct: &Account,
        user_id: &str,
        force_refresh: bool,
    ) -> Result<Value, String> {
        let uid = user_id.trim();
        if uid.is_empty() {
            return Err("缺少 userId".into());
        }
        let ttl = self.opts().effective_celebrity_cache_ttl_secs();
        let viewer = viewer_scope(acct);
        let key = format!("ext:user_profile:{viewer}:{uid}");
        if !force_refresh && ttl > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&key) {
                return Ok(v);
            }
        }
        let q = vec![("user_id".into(), uid.to_string())];
        let m = acct
            .signed(APP_HOST, "/reading/user/profile/get/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "用户资料加载失败")?;
        let out = json!({
            "userId": uid,
            "profile": m["data"].clone(),
        });
        if ttl > 0 {
            self.put_cached(key, CacheVal::Json(out.clone()), Duration::from_secs(ttl));
        }
        Ok(out)
    }

    /// 红果号主页作品列表（`/novel/commentapi/user/profile/{user_id}/v1`）。
    /// 首次先取主页 tab 找到「剧作」tab，再按游标分页拉取作品。
    pub async fn user_works(
        &self,
        acct: &Account,
        user_id: &str,
        cursor: &str,
    ) -> Result<Value, String> {
        let uid = user_id.trim();
        if uid.is_empty() {
            return Err("缺少 userId".into());
        }
        if !uid.chars().all(|c| c.is_ascii_digit()) {
            return Err("用户编号无效".into());
        }
        let (next, tab) = decode_user_works_cursor(cursor, uid)?;
        let path = format!("/novel/commentapi/user/profile/{uid}/v1");
        let (tab, sub) = match tab {
            Some(v) => v,
            None => {
                let tabs_body = json!({
                    "aid": 8662,
                    "comment_source": 1506,
                    "extra_param": {"enter_source": "12"},
                    "locate_album_id": "",
                    "sort": "time_desc",
                    "target_user_id": uid,
                });
                let m = acct.signed(APP_HOST, &path, &[], Some(&tabs_body)).await?;
                check_upstream_code(&m, "用户作品加载失败")?;
                match parse_user_works_tab(&m) {
                    Some(t) => t,
                    None => {
                        return Ok(json!({
                            "items": Vec::<Series>::new(),
                            "hasMore": false,
                            "cursor": "",
                        }));
                    }
                }
            }
        };
        let works_body = json!({
            "comment_source": 1506,
            "count": 18,
            "cursor": next,
            "extra_param": {"is_video_tab_comment": "1"},
            "locate_post_id": "",
            "profile_user_type": 0,
            "sort": "time_desc",
            "sub_tab_type": sub,
            "tab_type": tab,
            "target_user_id": uid,
        });
        let w = acct.signed(APP_HOST, &path, &[], Some(&works_body)).await?;
        check_upstream_code(&w, "用户作品加载失败")?;
        let (items, has_more, raw_cursor) = parse_user_works_page(&w);
        let next_cursor = if has_more && !raw_cursor.is_empty() && !items.is_empty() {
            encode_user_works_cursor(uid, &raw_cursor, tab, sub)
        } else {
            String::new()
        };
        Ok(json!({
            "items": items,
            "hasMore": has_more && !next_cursor.is_empty(),
            "cursor": next_cursor,
        }))
    }

    /// 用户基础信息（`/reading/user/basic_info/get/v1/`）。
    pub async fn user_basic_info(
        &self,
        acct: &Account,
        user_id: &str,
        force_refresh: bool,
    ) -> Result<Value, String> {
        let uid = user_id.trim();
        if uid.is_empty() {
            return Err("缺少 userId".into());
        }
        let ttl = self.opts().effective_celebrity_cache_ttl_secs();
        let viewer = viewer_scope(acct);
        let key = format!("ext:user_basic_info:{viewer}:{uid}");
        if !force_refresh && ttl > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&key) {
                return Ok(v);
            }
        }
        let q = vec![("user_id".into(), uid.to_string())];
        let m = acct
            .signed(APP_HOST, "/reading/user/basic_info/get/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "用户基础信息加载失败")?;
        let out = json!({
            "userId": uid,
            "info": m["data"].clone(),
        });
        if ttl > 0 {
            self.put_cached(key, CacheVal::Json(out.clone()), Duration::from_secs(ttl));
        }
        Ok(out)
    }

    /// 用户历史评论/剧评列表（`/reading/ugc/person_comment/list/v1/`）。
    pub async fn user_comments(
        &self,
        acct: &Account,
        user_id: &str,
        offset: usize,
        count: Option<usize>,
    ) -> Result<Value, String> {
        let uid = user_id.trim();
        if uid.is_empty() {
            return Err("缺少 userId".into());
        }
        let size = count
            .unwrap_or_else(|| self.opts().effective_celebrity_page_size())
            .clamp(1, 50);
        let q = vec![
            ("user_id".into(), uid.to_string()),
            ("offset".into(), offset.to_string()),
            ("count".into(), size.to_string()),
        ];
        let m = acct
            .signed(APP_HOST, "/reading/ugc/person_comment/list/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "用户评论列表加载失败")?;
        Ok(json!({
            "userId": uid,
            "offset": offset,
            "data": m["data"].clone(),
        }))
    }

    /// 用户关注/粉丝关系列表（`/reading/ugc/follow/get_user_relation/v1/`）。
    pub async fn user_relations(
        &self,
        acct: &Account,
        user_id: &str,
        relation_type: i32,
        offset: usize,
        count: Option<usize>,
    ) -> Result<Value, String> {
        let uid = user_id.trim();
        if uid.is_empty() {
            return Err("缺少 userId".into());
        }
        let size = count
            .unwrap_or_else(|| self.opts().effective_celebrity_page_size())
            .clamp(1, 50);
        let q = vec![
            ("relative_user_id".into(), uid.to_string()),
            ("user_relation_type".into(), relation_type.to_string()),
            ("offset".into(), offset.to_string()),
            ("count".into(), size.to_string()),
        ];
        let m = acct
            .signed(APP_HOST, "/reading/ugc/follow/get_user_relation/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "关注关系加载失败")?;
        Ok(json!({
            "userId": uid,
            "relationType": relation_type,
            "offset": offset,
            "data": m["data"].clone(),
        }))
    }

    /// 关注/取消关注演员或用户（`POST /reading/ugc/general/follow/v1/`，需登录）。
    pub async fn user_follow(
        &self,
        acct: &Account,
        user_id: &str,
        follow: bool,
        relative_type: Option<i32>,
    ) -> Result<Value, String> {
        require_login(acct, "关注或取消关注")?;
        let uid = user_id.trim();
        if uid.is_empty() {
            return Err("缺少 userId".into());
        }
        let body = json!({
            "user_id": uid,
            "action_type": if follow { 1 } else { 0 },
            "relative_type": relative_type.unwrap_or(3),
            "follow_source": "user_profile",
        });
        let m = acct
            .signed(APP_HOST, "/reading/ugc/general/follow/v1/", &[], Some(&body))
            .await?;
        check_upstream_code(&m, if follow { "关注失败" } else { "取消关注失败" })?;
        let viewer = viewer_scope(acct);
        self.invalidate_cache_keys(&[
            format!("ext:user_profile:{viewer}:{uid}"),
            format!("ext:user_basic_info:{viewer}:{uid}"),
        ]);
        Ok(json!({
            "ok": true,
            "userId": uid,
            "followed": follow,
            "data": m["data"].clone(),
        }))
    }

    // =========================================================================
    // 3. 详情扩展、榜单推荐、批量详情、原著章节目录
    // =========================================================================

    /// 详情页同榜/同分类推荐（`/reading/bookapi/detail/rank/v1/`）。
    pub async fn detail_rank(
        &self,
        acct: &Account,
        book_id: &str,
        force_refresh: bool,
    ) -> Result<Value, String> {
        let id = book_id.trim();
        if id.is_empty() {
            return Err("缺少 bookId / id".into());
        }
        let ttl = self.opts().effective_book_directory_cache_ttl_secs();
        let key = format!("ext:detail_rank:{id}");
        if !force_refresh && ttl > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&key) {
                return Ok(v);
            }
        }
        let q = vec![("book_id".into(), id.to_string())];
        let m = acct
            .signed(APP_HOST, "/reading/bookapi/detail/rank/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "详情榜单推荐加载失败")?;
        let items: Vec<Value> = m["data"]
            .as_array()
            .map(|a| a.iter().filter_map(normalize_book_brief).collect())
            .unwrap_or_default();
        let out = json!({
            "bookId": id,
            "total": items.len(),
            "items": items,
        });
        if ttl > 0 {
            self.put_cached(key, CacheVal::Json(out.clone()), Duration::from_secs(ttl));
        }
        Ok(out)
    }

    /// 看短剧推荐原著/相关书（`/reading/bookapi/video_tab/video_recommend_book/v1/`）。
    pub async fn video_recommend_books(
        &self,
        acct: &Account,
        series_id: &str,
        force_refresh: bool,
    ) -> Result<Value, String> {
        let id = series_id.trim();
        if id.is_empty() {
            return Err("缺少 seriesId / id".into());
        }
        let ttl = self.opts().effective_book_directory_cache_ttl_secs();
        let key = format!("ext:video_rec_books:{id}");
        if !force_refresh && ttl > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&key) {
                return Ok(v);
            }
        }
        let q = vec![("video_series_id".into(), id.to_string())];
        let m = acct
            .signed(
                APP_HOST,
                "/reading/bookapi/video_tab/video_recommend_book/v1/",
                &q,
                None,
            )
            .await?;
        check_upstream_code(&m, "关联推书加载失败")?;
        let d = &m["data"];
        let items: Vec<Value> = d["book_info"]
            .as_array()
            .map(|a| a.iter().filter_map(normalize_book_brief).collect())
            .unwrap_or_default();
        let out = json!({
            "seriesId": id,
            "title": jstr(&d["title"]),
            "total": items.len(),
            "items": items,
        });
        if ttl > 0 {
            self.put_cached(key, CacheVal::Json(out.clone()), Duration::from_secs(ttl));
        }
        Ok(out)
    }

    /// 分类日榜频道列表（`/reading/bookapi/category_daily_ranklist/v1/`）。
    pub async fn category_daily_rank(
        &self,
        acct: &Account,
        category_ids: &str,
        force_refresh: bool,
    ) -> Result<Value, String> {
        let cats = category_ids.trim();
        let cats = if cats.is_empty() { "1013" } else { cats };
        let ttl = self.opts().effective_discovery_cache_ttl_secs();
        let key = format!("ext:cat_daily_rank:{cats}");
        if !force_refresh && ttl > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&key) {
                return Ok(v);
            }
        }
        let q = vec![("category_id_list".into(), cats.to_string())];
        let m = acct
            .signed(
                APP_HOST,
                "/reading/bookapi/category_daily_ranklist/v1/",
                &q,
                None,
            )
            .await?;
        check_upstream_code(&m, "分类日榜加载失败")?;
        let items: Vec<Value> = m["data"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|row| {
                        json!({
                            "categoryId": jnum(&row["category_id"]) as i64,
                            "name": jstr(&row["category_show_name"]),
                            "isNewCategory": row["is_new_category"].as_bool().unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let out = json!({
            "total": items.len(),
            "items": items,
        });
        if ttl > 0 {
            self.put_cached(key, CacheVal::Json(out.clone()), Duration::from_secs(ttl));
        }
        Ok(out)
    }

    /// 批量获取多部短剧/原著详情（`/reading/bookapi/multi-detail/v1/`）。
    pub async fn book_multi_detail(
        &self,
        acct: &Account,
        ids: &[String],
        force_refresh: bool,
    ) -> Result<Value, String> {
        let clean: Vec<String> = ids
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .take(30)
            .collect();
        if clean.is_empty() {
            return Err("缺少 ids 参数".into());
        }
        let joined = clean.join(",");
        let ttl = self.opts().effective_book_directory_cache_ttl_secs();
        let key = format!("ext:book_multi_detail:{joined}");
        if !force_refresh && ttl > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&key) {
                return Ok(v);
            }
        }
        let q = vec![("book_id".into(), joined.clone())];
        let m = acct
            .signed(APP_HOST, "/reading/bookapi/multi-detail/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "批量详情加载失败")?;
        let items: Vec<Value> = m["data"]
            .as_array()
            .map(|a| a.iter().filter_map(normalize_book_brief).collect())
            .unwrap_or_default();
        let out = json!({
            "requestedIds": clean,
            "total": items.len(),
            "items": items,
        });
        if ttl > 0 {
            self.put_cached(key, CacheVal::Json(out.clone()), Duration::from_secs(ttl));
        }
        Ok(out)
    }

    /// 剧集/书籍扩展信息（`/reading/bookapi/book_extra/v1/`）。
    pub async fn book_extra(
        &self,
        acct: &Account,
        book_id: &str,
        force_refresh: bool,
    ) -> Result<Value, String> {
        let id = book_id.trim();
        if id.is_empty() {
            return Err("缺少 bookId / id".into());
        }
        let ttl = self.opts().effective_book_directory_cache_ttl_secs();
        let key = format!("ext:book_extra:{id}");
        if !force_refresh && ttl > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&key) {
                return Ok(v);
            }
        }
        let q = vec![("book_id".into(), id.to_string())];
        let m = acct
            .signed(APP_HOST, "/reading/bookapi/book_extra/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "扩展信息加载失败")?;
        let out = json!({
            "bookId": id,
            "extra": m["data"].clone(),
        });
        if ttl > 0 {
            self.put_cached(key, CacheVal::Json(out.clone()), Duration::from_secs(ttl));
        }
        Ok(out)
    }

    /// 原著小说完整章节目录（`/reading/bookapi/directory/all_items/v1/`）。
    pub async fn book_directory(
        &self,
        acct: &Account,
        book_id: &str,
        force_refresh: bool,
    ) -> Result<Value, String> {
        let id = book_id.trim();
        if id.is_empty() {
            return Err("缺少 bookId / id".into());
        }
        let ttl = self.opts().effective_book_directory_cache_ttl_secs();
        let key = format!("ext:book_dir:{id}");
        if !force_refresh && ttl > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&key) {
                return Ok(v);
            }
        }
        let q = vec![("book_id".into(), id.to_string())];
        let m = acct
            .signed(APP_HOST, "/reading/bookapi/directory/all_items/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "原著目录加载失败")?;
        let d = &m["data"];
        let book_brief = normalize_book_brief(&d["book_info"]).unwrap_or(Value::Null);
        let mut chapters: Vec<Value> = Vec::new();
        if let Some(arr) = d["item_data_list"].as_array() {
            for (idx, ch) in arr.iter().enumerate() {
                chapters.push(json!({
                    "index": idx + 1,
                    "itemId": first_non_empty(&[&ch["item_id"], &ch["id"]]),
                    "title": jstr(&ch["title"]),
                    "volumeName": jstr(&ch["volume_name"]),
                    "wordCount": jnum(&ch["chapter_word_number"]) as i64,
                    "firstPassTime": jnum(&ch["first_pass_time"]) as i64,
                }));
            }
        } else if let Some(ids_arr) = d["item_list"].as_array() {
            for (idx, item) in ids_arr.iter().enumerate() {
                let item_id = jstr(item);
                if !item_id.is_empty() {
                    chapters.push(json!({
                        "index": idx + 1,
                        "itemId": item_id,
                    }));
                }
            }
        }
        let out = json!({
            "bookId": id,
            "book": book_brief,
            "total": chapters.len(),
            "chapters": chapters,
        });
        if ttl > 0 {
            self.put_cached(key, CacheVal::Json(out.clone()), Duration::from_secs(ttl));
        }
        Ok(out)
    }

    // =========================================================================
    // 4. 分享生成（官方短链 / 分享卡片信息）
    // =========================================================================

    /// 生成官方短链（`/reading/user/share/short_url/`）。
    /// 支持传入完整 URL `target`，或传 `seriesId` 自动拼装 `CoreOptions.shareBaseUrl`。
    pub async fn share_short_url(
        &self,
        acct: &Account,
        target: Option<&str>,
        series_id: Option<&str>,
    ) -> Result<Value, String> {
        let target_url = match target.map(str::trim).filter(|s| !s.is_empty()) {
            Some(u) => u.to_string(),
            None => {
                let sid = series_id.map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| {
                    "缺少 target 或 seriesId".to_string()
                })?;
                let base = self.opts().effective_share_base_url();
                format!("{base}/detail?series_id={sid}")
            }
        };
        let q = vec![("target".into(), target_url.clone())];
        let m = acct
            .signed(APP_HOST, "/reading/user/share/short_url/", &q, None)
            .await?;
        check_upstream_code(&m, "短链生成失败")?;
        let short_url = jstr(&m["data"]);
        if short_url.is_empty() {
            return Err("上游未返回有效短链".into());
        }
        Ok(json!({
            "target": target_url,
            "shortUrl": short_url,
        }))
    }

    /// 获取官方分享信息（`/reading/user/share/info/v1/`）。
    pub async fn share_info(&self, acct: &Account, group_id: &str) -> Result<Value, String> {
        let id = group_id.trim();
        if id.is_empty() {
            return Err("缺少 groupId / seriesId".into());
        }
        let q = vec![("group_id".into(), id.to_string())];
        let m = acct
            .signed(APP_HOST, "/reading/user/share/info/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "分享信息加载失败")?;
        let d = &m["data"];
        Ok(json!({
            "groupId": id,
            "shareUrl": jstr(&d["share_url"]),
            "schema": jstr(&d["schema"]),
            "uniqueShareId": jstr(&d["unique_share_id"]),
            "data": d.clone(),
        }))
    }

    // =========================================================================
    // 5. 整剧剧评写操作（发表 / 点赞 / 删除）& 评论表情包
    // =========================================================================

    /// 发表整剧剧评（`POST /reading/ugc/novel_comment/add/v1/`，需登录）。
    pub async fn review_send(
        &self,
        acct: &Account,
        book_id: &str,
        text: &str,
        score: Option<i32>,
    ) -> Result<Value, String> {
        require_login(acct, "发表剧评")?;
        let id = book_id.trim();
        let body_text = text.trim();
        if id.is_empty() || body_text.is_empty() {
            return Err("缺少 bookId 或评论内容".into());
        }
        let mut body = json!({
            "book_id": id,
            "group_id": id,
            "text": body_text,
            "from_book_comment": true,
        });
        if let Some(sc) = score {
            body["score"] = json!(sc.clamp(1, 10));
        }
        let m = acct
            .signed(APP_HOST, "/reading/ugc/novel_comment/add/v1/", &[], Some(&body))
            .await?;
        check_upstream_code(&m, "发表剧评失败")?;
        let base = self.opts().effective_series_reviews_base_url();
        let web_prefix = format!("series_reviews:{base}:{id}:");
        let app_prefix = format!("series_reviews_app:{id}:");
        let sticky_key = format!("series_reviews_web_empty:{base}:{id}");
        self.invalidate_cache_prefixes(&[
            web_prefix.as_str(),
            app_prefix.as_str(),
            sticky_key.as_str(),
        ]);
        Ok(json!({
            "ok": true,
            "bookId": id,
            "data": m["data"].clone(),
        }))
    }

    /// 点赞/取消点赞整剧剧评（`POST /reading/ugc/novel_comment/digg/v1/`，需登录）。
    pub async fn review_like(
        &self,
        acct: &Account,
        book_id: &str,
        comment_id: &str,
        like: bool,
    ) -> Result<Value, String> {
        require_login(acct, "点赞剧评")?;
        let cid = comment_id.trim();
        if cid.is_empty() {
            return Err("缺少 commentId".into());
        }
        let body = json!({
            "book_id": book_id.trim(),
            "comment_id": cid,
            "digg_type": if like { 1 } else { 3 },
            "target_type": 1,
        });
        let m = acct
            .signed(APP_HOST, "/reading/ugc/novel_comment/digg/v1/", &[], Some(&body))
            .await?;
        check_upstream_code(&m, if like { "点赞剧评失败" } else { "取消点赞失败" })?;
        Ok(json!({
            "ok": true,
            "commentId": cid,
            "liked": like,
            "data": m["data"].clone(),
        }))
    }

    /// 删除整剧剧评（`POST /reading/ugc/novel_comment/del/v1/`，需登录）。
    pub async fn review_delete(&self, acct: &Account, comment_id: &str) -> Result<Value, String> {
        require_login(acct, "删除剧评")?;
        let cid = comment_id.trim();
        if cid.is_empty() {
            return Err("缺少 commentId".into());
        }
        let body = json!({
            "comment_id": cid,
        });
        let m = acct
            .signed(APP_HOST, "/reading/ugc/novel_comment/del/v1/", &[], Some(&body))
            .await?;
        check_upstream_code(&m, "删除剧评失败")?;
        self.invalidate_cache_prefixes(&[
            "series_reviews:",
            "series_reviews_app:",
            "series_review_replies:",
            "series_reviews_web_empty:",
            "series_review_replies_web_empty:",
        ]);
        Ok(json!({
            "ok": true,
            "commentId": cid,
        }))
    }

    /// 评论表情包列表（`/reading/ugc/comment/emoticon/v1/`）。
    pub async fn ugc_emoticons(
        &self,
        acct: &Account,
        keyword: &str,
        offset: usize,
        count: Option<usize>,
    ) -> Result<Value, String> {
        let size = count.unwrap_or(20).clamp(1, 50);
        let mut q = vec![
            ("offset".into(), offset.to_string()),
            ("count".into(), size.to_string()),
        ];
        let kw = keyword.trim();
        if !kw.is_empty() {
            q.push(("keyword".into(), kw.to_string()));
        }
        let m = acct
            .signed(APP_HOST, "/reading/ugc/comment/emoticon/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "表情包加载失败")?;
        let d = &m["data"];
        Ok(json!({
            "hasMore": d["has_more"].as_bool().unwrap_or(false),
            "nextOffset": jnum(&d["next_offset"]) as i64,
            "items": d["info_list"].as_array().cloned().unwrap_or_default(),
        }))
    }

    // =========================================================================
    // 6. 书架检查/置顶、个人统计、偏好标签、消息通知
    // =========================================================================

    /// 检查作品是否在书架/收藏中（`/reading/bookapi/bookshelf/check/v1/`）。
    pub async fn bookshelf_check(&self, acct: &Account, book_id: &str) -> Result<Value, String> {
        let id = book_id.trim();
        if id.is_empty() {
            return Err("缺少 bookId / id".into());
        }
        let q = vec![("book_id".into(), id.to_string())];
        let m = acct
            .signed(APP_HOST, "/reading/bookapi/bookshelf/check/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "收藏状态查询失败")?;
        let in_shelf = m["data"].as_bool().unwrap_or_else(|| jnum(&m["data"]) > 0.0);
        Ok(json!({
            "bookId": id,
            "inBookshelf": in_shelf,
            "raw": m["data"].clone(),
        }))
    }

    /// 获取收藏置顶信息（`/reading/bookapi/bookshelf/topping/get/v1/`）。
    pub async fn bookshelf_topping_get(&self, acct: &Account) -> Result<Value, String> {
        let m = acct
            .signed(APP_HOST, "/reading/bookapi/bookshelf/topping/get/v1/", &[], None)
            .await?;
        check_upstream_code(&m, "置顶列表加载失败")?;
        Ok(m["data"].clone())
    }

    /// 个人观影/阅读统计详情（`/reading/bookapi/read_stat_detail/v1/`）。
    pub async fn user_read_stat(
        &self,
        acct: &Account,
        book_id: Option<&str>,
    ) -> Result<Value, String> {
        let mut q = Vec::new();
        if let Some(id) = book_id.map(str::trim).filter(|s| !s.is_empty()) {
            q.push(("book_id".into(), id.to_string()));
        }
        let m = acct
            .signed(APP_HOST, "/reading/bookapi/read_stat_detail/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "观影统计加载失败")?;
        let d = &m["data"];
        Ok(json!({
            "readDays": jnum(&d["read_day"]) as i64,
            "totalReadTimeSecs": jnum(&d["total_read_time"]) as i64,
            "readingBookCount": jnum(&d["reading_book_num"]) as i64,
            "finishedBookCount": jnum(&d["finish_book_num"]) as i64,
            "commentCount": jnum(&d["comment_num"]) as i64,
            "firstUseDay": jnum(&d["first_use_day"]) as i64,
            "lastReadDay": jnum(&d["last_read_day"]) as i64,
            "raw": d.clone(),
        }))
    }

    /// 用户偏好分类标签（`/reading/bookapi/preference_info/v1/`）。
    pub async fn user_preferences(
        &self,
        acct: &Account,
        force_refresh: bool,
    ) -> Result<Value, String> {
        let ttl = self.opts().effective_discovery_cache_ttl_secs();
        let viewer = viewer_scope(acct);
        let key = format!("ext:user_preferences:{viewer}");
        if !force_refresh && ttl > 0 {
            if let Some(CacheVal::Json(v)) = self.get_cached(&key) {
                return Ok(v);
            }
        }
        let m = acct
            .signed(APP_HOST, "/reading/bookapi/preference_info/v1/", &[], None)
            .await?;
        check_upstream_code(&m, "偏好分类加载失败")?;
        let mut groups = Vec::new();
        if let Some(arr) = m["data"].as_array() {
            for g in arr {
                let cats: Vec<Value> = g["category_cover_info_list"]
                    .as_array()
                    .map(|list| {
                        list.iter()
                            .filter(|c| c.is_object())
                            .map(|c| {
                                json!({
                                    "name": jstr(&c["category_name"]),
                                    "cover": img_url(&jstr(&c["picture_url"])),
                                })
                            })
                            .filter(|c| !jstr(&c["name"]).is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                groups.push(json!({
                    "gender": jnum(&g["gender"]) as i32,
                    "categories": cats,
                }));
            }
        }
        let out = json!({
            "total": groups.len(),
            "groups": groups,
        });
        if ttl > 0 {
            self.put_cached(key, CacheVal::Json(out.clone()), Duration::from_secs(ttl));
        }
        Ok(out)
    }

    /// 未读消息数（`/reading/msgapi/getnewmsggroupcount/v1/`）。
    pub async fn msg_unread_count(&self, acct: &Account) -> Result<Value, String> {
        let m = acct
            .signed(APP_HOST, "/reading/msgapi/getnewmsggroupcount/v1/", &[], None)
            .await?;
        let code = jnum(&m["code"]) as i64;
        if code == 100 {
            return Ok(json!({
                "total": 0,
                "notifications": 0,
                "interactions": 0,
                "diggs": 0,
                "replies": 0,
                "mentions": 0,
                "isNew": false,
            }));
        }
        check_upstream_code(&m, "未读消息数加载失败")?;
        let d = &m["data"];
        Ok(json!({
            "total": jnum(&d["total"]) as i64,
            "notifications": jnum(&d["notification_count"]) as i64,
            "interactions": jnum(&d["interactivation_count"]) as i64,
            "diggs": jnum(&d["im_digg_count"]) as i64,
            "replies": jnum(&d["im_reply_count"]) as i64,
            "mentions": jnum(&d["mention_count"]) as i64,
            "isNew": jstr(&d["is_new"]) == "true" || d["is_new"].as_bool().unwrap_or(false),
        }))
    }

    /// 系统通知列表（`/reading/msgapi/notifylist/v1/`）。
    pub async fn msg_notifications(&self, acct: &Account) -> Result<Value, String> {
        let m = acct
            .signed(APP_HOST, "/reading/msgapi/notifylist/v1/", &[], None)
            .await?;
        check_upstream_code(&m, "系统通知加载失败")?;
        let items = m["data"]["msg"].as_array().cloned().unwrap_or_default();
        Ok(json!({
            "total": items.len(),
            "items": items,
        }))
    }

    /// 互动消息列表（`/reading/msgapi/getinteractivation/v1/`）。
    pub async fn msg_interactions(
        &self,
        acct: &Account,
        offset: usize,
        count: Option<usize>,
    ) -> Result<Value, String> {
        let size = count
            .unwrap_or_else(|| self.opts().effective_msg_page_size())
            .clamp(1, 50);
        let q = vec![
            ("offset".into(), offset.to_string()),
            ("count".into(), size.to_string()),
        ];
        let m = acct
            .signed(APP_HOST, "/reading/msgapi/getinteractivation/v1/", &q, None)
            .await?;
        check_upstream_code(&m, "互动消息加载失败")?;
        let d = &m["data"];
        let items = d["data"].as_array().cloned().unwrap_or_default();
        Ok(json!({
            "offset": offset,
            "hasMore": d["has_more"].as_bool().unwrap_or(false),
            "nextMaxMsgId": jstr(&d["next_max_msg_id"]),
            "total": items.len(),
            "items": items,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CoreOptions;

    #[test]
    fn extended_options_defaults_and_clamping() {
        let mut opts = CoreOptions::default();
        assert_eq!(opts.effective_discovery_cache_ttl_secs(), 300);
        assert_eq!(opts.effective_celebrity_cache_ttl_secs(), 600);
        assert_eq!(opts.effective_book_directory_cache_ttl_secs(), 600);
        assert_eq!(opts.effective_search_bookstore_tab(), 2);
        assert_eq!(opts.effective_search_hot_limit(), 20);
        assert_eq!(opts.effective_celebrity_page_size(), 20);
        assert_eq!(opts.effective_share_base_url(), "https://novelquickapp.com");
        assert_eq!(opts.effective_msg_page_size(), 20);

        let (live, restart) = opts.apply_patch(&json!({
            "discoveryCacheTtlSecs": 120,
            "celebrityCacheTtlSecs": 99999,
            "bookDirectoryCacheTtlSecs": 0,
            "searchBookstoreTab": 5,
            "searchHotLimit": 999,
            "celebrityPageSize": 0,
            "shareBaseUrl": "https://share.example.com/",
            "msgPageSize": 35
        }));
        assert!(restart.is_empty());
        assert_eq!(live.len(), 8);
        assert_eq!(opts.effective_discovery_cache_ttl_secs(), 120);
        assert_eq!(opts.effective_celebrity_cache_ttl_secs(), 3600);
        assert_eq!(opts.effective_book_directory_cache_ttl_secs(), 0);
        assert_eq!(opts.effective_search_bookstore_tab(), 5);
        assert_eq!(opts.effective_search_hot_limit(), 50);
        assert_eq!(opts.effective_celebrity_page_size(), 1);
        assert_eq!(opts.effective_share_base_url(), "https://share.example.com");
        assert_eq!(opts.effective_msg_page_size(), 35);
    }

    #[test]
    fn normalize_helpers_handle_upstream_shapes() {
        let hot = normalize_hot_item(&json!({
            "tag_title": "都市",
            "data": "都市",
            "tag_type": 2,
            "is_hot": 1
        }))
        .expect("hot item");
        assert_eq!(hot["title"], "都市");
        assert_eq!(hot["isHot"], true);

        let celeb = normalize_celebrity_user(&json!({
            "base_info": {
                "actor_id_str": "7437059854415451416",
                "user_name": "柯淳",
                "description": "中国内地男演员",
                "gender": 1
            }
        }))
        .expect("celeb");
        assert_eq!(celeb["actorId"], "7437059854415451416");
        assert_eq!(celeb["name"], "柯淳");

        let map_celeb = normalize_celebrity_user(&json!({
            "celebrity_id": "7548334857047266622",
            "encrypted_celebrity_id": "#c8662_demo",
            "name": "阿曼达",
            "intro": "2000年生"
        }))
        .expect("map celeb");
        assert_eq!(map_celeb["actorId"], "7548334857047266622");
        assert_eq!(map_celeb["encodeUserId"], "#c8662_demo");
        assert_eq!(map_celeb["description"], "2000年生");
    }

    #[test]
    fn user_works_cursor_tab_and_page_parse() {
        let token = encode_user_works_cursor("1581562965275456", "next-1", 8, 100);
        let (next, tab) = decode_user_works_cursor(&token, "1581562965275456").expect("cursor");
        assert_eq!(next, "next-1");
        assert_eq!(tab, Some((8, 100)));
        assert!(decode_user_works_cursor(&token, "999").is_err());
        assert_eq!(decode_user_works_cursor("", "1").expect("empty"), (String::new(), None));

        let tabs = json!({
            "code": 0,
            "data": {"tabs": [
                {"name": "作品", "tab_type": 23, "sub_tabs": [
                    {"name": "剧作", "tab_type": 22}
                ]}
            ]}
        });
        assert_eq!(parse_user_works_tab(&tabs), Some((23, 22)));

        let works = json!({
            "code": 0,
            "data": {
                "data_list": [{
                    "video": {
                        "video_id": "7001",
                        "common": {"title": "测试剧", "intro": "简介", "cover": "http://p3.byteimg.com/a.jpg"},
                        "stat": {"play_cnt": 12345},
                        "expand": {"episode_cnt": 60}
                    }
                }],
                "common_list_info": {"has_more": true, "cursor": "abc"}
            }
        });
        let (items, more, cursor) = parse_user_works_page(&works);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "7001");
        assert_eq!(items[0].title, "测试剧");
        assert_eq!(items[0].episodes, 60);
        assert!(items[0].cover.starts_with("https://"));
        assert!(more);
        assert_eq!(cursor, "abc");
    }

    #[tokio::test]
    #[ignore = "requires live upstream network"]
    async fn live_extended_apis_smoke() {
        use std::sync::Arc;
        use uuid::Uuid;
        use crate::config::default_playback_config;
        use crate::upstream::device::{build_http_client, DeviceStore, UserJar};

        let root = std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join("target");
        let dir = root.join(format!("lvguo-ext-smoke-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let http = build_http_client(15);
        let config = default_playback_config();
        let devices = Arc::new(DeviceStore::new_with_profile(
            &dir,
            http.clone(),
            config.device_profile.clone(),
        ));
        let user = Arc::new(UserJar::new(&dir));
        let acct = Account::new(&dir, http.clone(), devices.clone(), user);
        let content = Content::new_with_config(http, devices, config);

        let series_id = "7703820735365532734";
        let orig_book_id = "7644187755781573656";

        let hot = content.search_hot(&acct, None, Some(10), true).await.expect("search_hot");
        assert!(hot["total"].as_u64().unwrap_or(0) > 0);

        let tags = content.search_hot_tags(&acct, None, Some(10), true).await.expect("search_hot_tags");
        assert!(tags["total"].as_u64().unwrap_or(0) > 0);

        let cue = content.search_cue(&acct, None, Some(5), true).await.expect("search_cue");
        assert!(!cue["bookId"].as_str().unwrap_or("").is_empty() || !cue["text"].as_str().unwrap_or("").is_empty());

        let rlist = content.search_rank_list(&acct, true).await.expect("search_rank_list");
        assert!(rlist["total"].as_u64().unwrap_or(0) > 0);

        let users = content.search_users(&acct, "柯淳", 0, Some(5)).await.expect("search_users");
        assert!(users["total"].as_u64().unwrap_or(0) > 0);

        let celebs = content.celebrity_catalog(&acct, "hot", None, 0, Some(5), true).await.expect("celebrity_catalog hot");
        assert!(celebs["total"].as_u64().unwrap_or(0) > 0);

        let creators = content.celebrity_catalog(&acct, "creators", Some(series_id), 0, Some(10), true).await.expect("celebrity_catalog creators");
        assert!(creators["total"].as_u64().unwrap_or(0) > 0);

        let drank = content.detail_rank(&acct, series_id, true).await.expect("detail_rank");
        assert!(drank["total"].as_u64().unwrap_or(0) > 0);

        let rec_books = content.video_recommend_books(&acct, series_id, true).await.expect("video_recommend_books");
        assert!(rec_books["total"].as_u64().unwrap_or(0) > 0);

        let daily = content.category_daily_rank(&acct, "1013", true).await.expect("category_daily_rank");
        assert!(daily["total"].as_u64().unwrap_or(0) > 0);

        let multi = content.book_multi_detail(&acct, &[series_id.into(), orig_book_id.into()], true).await.expect("book_multi_detail");
        assert_eq!(multi["total"].as_u64().unwrap_or(0), 2);

        let extra = content.book_extra(&acct, series_id, true).await.expect("book_extra");
        assert!(extra["extra"].is_object());

        let dir_res = content.book_directory(&acct, orig_book_id, true).await.expect("book_directory");
        assert!(dir_res["total"].as_u64().unwrap_or(0) > 0);

        let short = content.share_short_url(&acct, None, Some(series_id)).await.expect("share_short_url");
        assert!(short["shortUrl"].as_str().unwrap_or("").starts_with("http"));

        let sinfo = content.share_info(&acct, series_id).await.expect("share_info");
        assert!(!sinfo["uniqueShareId"].as_str().unwrap_or("").is_empty());

        let shelf = content.bookshelf_check(&acct, series_id).await.expect("bookshelf_check");
        assert!(shelf["inBookshelf"].is_boolean());

        let _top = content.bookshelf_topping_get(&acct).await.expect("bookshelf_topping_get");
        let stat = content.user_read_stat(&acct, Some(series_id)).await.expect("user_read_stat");
        assert!(stat["raw"].is_object());

        let pref = content.user_preferences(&acct, true).await.expect("user_preferences");
        assert!(pref["total"].as_u64().unwrap_or(0) > 0);

        let unread = content.msg_unread_count(&acct).await.expect("msg_unread_count");
        assert!(unread["total"].is_i64());

        let _notifs = content.msg_notifications(&acct).await.expect("msg_notifications");
        let _inter = content.msg_interactions(&acct, 0, Some(10)).await.expect("msg_interactions");
        let _emo = content.ugc_emoticons(&acct, "", 0, Some(10)).await.expect("ugc_emoticons");

        println!(
            "ALL 23 LIVE EXTENDED APIs PASSED! hot={}, users={}, creators={}, dir_chapters={}, short_url={}",
            hot["total"], users["total"], creators["total"], dir_res["total"], short["shortUrl"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "requires live upstream network"]
    async fn live_user_works_producer_smoke() {
        use std::sync::Arc;
        use uuid::Uuid;
        use crate::config::default_playback_config;
        use crate::upstream::device::{build_http_client, DeviceStore, UserJar};

        let root = std::env::current_dir()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join("target");
        let dir = root.join(format!("lvguo-works-smoke-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let http = build_http_client(15);
        let config = default_playback_config();
        let devices = Arc::new(DeviceStore::new_with_profile(
            &dir,
            http.clone(),
            config.device_profile.clone(),
        ));
        let user = Arc::new(UserJar::new(&dir));
        let acct = Account::new(&dir, http.clone(), devices.clone(), user);
        let content = Content::new_with_config(http, devices, config);

        let first = content
            .user_works(&acct, "1581562965275456", "")
            .await
            .expect("user_works first page");
        let items = first["items"].as_array().cloned().unwrap_or_default();
        println!(
            "user_works: count={} hasMore={} cursor={} titles={:?}",
            items.len(),
            first["hasMore"],
            first["cursor"],
            items.iter().map(|s| jstr(&s["title"])).collect::<Vec<_>>()
        );
        assert!(!items.is_empty(), "expected producer works");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
