use crate::sign::passport::{protocol_random, sign_passport_request_version};
use crate::sign::{encode_params, md5_bytes, rand_f64, set_param, sign_v3, Params};
use crate::upstream::device::{
    do_request, img_url, is_digits, jnum, jstr, now_ms, nz, DeviceStore, HttpResp, UserJar,
    APP_HOST,
};
use chrono::{Datelike, FixedOffset, TimeZone, Timelike};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const SUBSCRIBE_HOST: &str = "https://reading.snssdk.com";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub uid: String,
    pub name: String,
    pub avatar: String,
    pub cover: String,
    pub signature: String,
    pub vip: bool,
    pub watch_ms: i64,
    pub active_days: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub series_id: String,
    pub title: String,
    pub cover: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub vid: String,
    pub episode_index: i32,
    pub episode_count: i32,
    pub position_ms: i32,
    pub time: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reservation {
    pub series_id: String,
    pub title: String,
    pub cover: String,
    pub online: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub desc: String,
    pub episode_count: i32,
    /// 预约记录 id（row.item_id）：取消预约的唯一凭证，与剧集 id 不同。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reservation_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub publish_text: String,
    #[serde(default)]
    pub time: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarDay {
    pub date: String,
    pub label: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarItem {
    pub series_id: String,
    pub title: String,
    pub cover: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub desc: String,
    pub episode_count: i32,
    pub online: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub publish_text: String,
    #[serde(default)]
    pub time: i64,
    pub subscribed: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reservation_id: String,
    /// 官方原始类型编码（detail_schema.video_content_type 或 subscribe_data.content_type），0=未下发。
    pub content_type: i32,
    /// 归一分类：short=短剧（真人）/ comic=漫剧 / ai=AI剧 / 空=未知，不臆测。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tags: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarData {
    pub date: String,
    pub today: String,
    pub days: Vec<CalendarDay>,
    pub items: Vec<CalendarItem>,
    pub next_offset: i64,
    pub subscribe_offset: i64,
    pub session_id: String,
    pub has_more: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalProgressRow {
    pub series_id: String,
    pub vid: String,
    pub index: i32,
    pub pos: i32,
    pub title: String,
    pub cover: String,
    pub episode_count: i32,
    pub ts: i64,
    #[serde(default)]
    pub dirty: bool,
    #[serde(default)]
    pub deleted: bool,
}

pub struct Account {
    pub http: Client,
    pub devices: Arc<DeviceStore>,
    pub user: Arc<UserJar>,
    lib_path: PathBuf,
    lib_rows: Mutex<HashMap<String, LocalProgressRow>>,
    /// 预约列表内存缓存（online -> (毫秒时间戳, 会话键, 列表)），TTL 60s：
    /// 详情/日历/我的预约共用，避免每次点预约都串行翻页拉两态列表。
    res_cache: Mutex<HashMap<bool, (i64, String, Vec<Reservation>)>>,
}

fn norm_ms(t: i64) -> i64 {
    if t > 0 && t < 100_000_000_000 {
        t * 1000
    } else {
        t
    }
}

impl Account {
    /// 创建账号通道，并从本地加载离线观看记录缓存。
    pub fn new(
        data_dir: &Path,
        http: Client,
        devices: Arc<DeviceStore>,
        user: Arc<UserJar>,
    ) -> Arc<Self> {
        let lib_path = data_dir.join("library.json");
        // 历史/进度本地库加密落盘；旧明文读取后下次写入自动迁移。
        let lib_rows = crate::secret::read(&lib_path)
            .and_then(|b| serde_json::from_slice::<HashMap<String, LocalProgressRow>>(&b).ok())
            .unwrap_or_default();
        Arc::new(Self {
            http,
            devices,
            user,
            lib_path,
            lib_rows: Mutex::new(lib_rows),
            res_cache: Mutex::new(HashMap::new()),
        })
    }

    pub async fn params(&self) -> Result<Params, String> {
        let dev = self.devices.get().await?;
        let profile = self.devices.profile();
        let mut p = vec![
            ("aid".into(), "8662".into()),
            ("app_name".into(), "novelread".into()),
            ("device_platform".into(), "android".into()),
            ("device_type".into(), profile.device_type.clone()),
            ("device_brand".into(), profile.device_brand.clone()),
            ("device_manufacturer".into(), profile.device_manufacturer.clone()),
            ("channel".into(), profile.channel.clone()),
            ("version_code".into(), profile.version_code.clone()),
            ("version_name".into(), profile.version_name.clone()),
            ("manifest_version_code".into(), profile.version_code.clone()),
            ("update_version_code".into(), profile.version_code.clone()),
            ("pv_player".into(), profile.version_code.clone()),
            ("os".into(), "android".into()),
            ("os_version".into(), profile.os_version.clone()),
            ("os_api".into(), profile.os_api.clone()),
            ("ac".into(), "wifi".into()),
            ("language".into(), "zh".into()),
            ("resolution".into(), profile.resolution.clone()),
            ("dpi".into(), profile.dpi.clone()),
            ("rom_version".into(), profile.rom_version.clone()),
            ("host_abi".into(), "arm64-v8a".into()),
            ("ssmix".into(), "a".into()),
            ("dragon_device_type".into(), "phone".into()),
            ("compliance_status".into(), "0".into()),
            ("need_personal_recommend".into(), "1".into()),
            ("player_so_load".into(), "1".into()),
            ("is_android_pad_screen".into(), "0".into()),
            ("device_id".into(), dev.id),
            ("iid".into(), dev.iid),
        ];
        if !dev.cdid.is_empty() {
            p.push(("cdid".into(), dev.cdid));
        }
        if !dev.openudid.is_empty() {
            p.push(("openudid".into(), dev.openudid));
        }
        if !dev.clientudid.is_empty() {
            p.push(("clientudid".into(), dev.clientudid));
        }
        Ok(p)
    }

    fn headers(&self) -> Vec<(String, String)> {
        vec![
            ("User-Agent".into(), self.devices.profile().ua.clone()),
            ("Accept".into(), "application/json; charset=utf-8".into()),
            ("Cookie".into(), self.user.cookie_string()),
        ]
    }

    fn parse(&self, r: &HttpResp) -> Result<serde_json::Value, String> {
        self.parse_opts(r, true)
    }

    fn parse_opts(&self, r: &HttpResp, absorb: bool) -> Result<serde_json::Value, String> {
        // 游客回退请求不吸收 Set-Cookie，避免游客 session 覆盖真实登录态。
        if absorb {
            self.user.absorb(&r.cookies);
        }
        let m = r
            .json()
            .map_err(|_| "服务器没有返回数据，请稍后重试".to_string())?;
        let mut code = jnum(&m["code"]) as i64;
        if code == 0 {
            code = jnum(&m["Code"]) as i64;
        }
        let in_obj = &m["data"];
        let mut name = jstr(&in_obj["name"]);
        if name.is_empty() {
            name = jstr(&in_obj["error_name"]);
        }
        if jstr(&m["message"]).contains("session_expired")
            || name.contains("session_expired")
            || code == 100004
        {
            return Err("SESSION_EXPIRED:登录已失效，请重新登录".into());
        }
        Ok(m)
    }

    pub async fn get(&self, path: &str, extra: &[(String, String)]) -> Result<serde_json::Value, String> {
        let mut q = self.params().await?;
        for (k, v) in extra {
            set_param(&mut q, k, v);
        }
        let u = format!("{APP_HOST}{path}?{}", encode_params(&q));
        let r = do_request(&self.http, "GET", &u, &self.headers(), None).await?;
        self.parse(&r)
    }

    pub async fn post(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let q = self.params().await?;
        let raw = serde_json::to_vec(body).map_err(|e| e.to_string())?;
        let mut h = self.headers();
        h.push(("x-ss-stub".into(), hex::encode_upper(md5_bytes(&raw))));
        h.push(("Content-Type".into(), "application/json; charset=UTF-8".into()));
        let u = format!("{APP_HOST}{path}?{}", encode_params(&q));
        let r = do_request(&self.http, "POST", &u, &h, Some(&raw)).await?;
        self.parse(&r)
    }

    pub async fn signed(
        &self,
        host: &str,
        path: &str,
        extra: &[(String, String)],
        body: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        self.signed_opts(host, path, extra, body, true).await
    }

    /// with_cookie=false 时不带登录 cookie 也不吸收响应 cookie（公开接口游客回退）。
    pub async fn signed_opts(
        &self,
        host: &str,
        path: &str,
        extra: &[(String, String)],
        body: Option<&serde_json::Value>,
        with_cookie: bool,
    ) -> Result<serde_json::Value, String> {
        let mut q = self.params().await?;
        for (k, v) in extra {
            set_param(&mut q, k, v);
        }
        let raw = match body {
            Some(b) => Some(serde_json::to_vec(b).map_err(|e| e.to_string())?),
            None => None,
        };
        let dev = self.devices.get().await?;
        let profile = self.devices.profile();
        let version = q
            .iter()
            .find(|(k, _)| k == "version_name")
            .map(|(_, v)| v.as_str())
            .unwrap_or(&profile.version_name)
            .to_string();

        let base_url = format!("{host}{path}");
        let mut rng = rand_f64;
        let mut s = sign_v3(
            &base_url,
            &q,
            raw.as_deref(),
            &dev.id,
            &version,
            now_ms(),
            &mut rng,
        )?;

        for (k, v) in &mut s.headers {
            if k.eq_ignore_ascii_case("User-Agent") {
                *v = profile.ua.clone();
            }
        }
        if with_cookie {
            let ck = self.user.cookie_string();
            if !ck.is_empty() {
                s.headers.push(("Cookie".into(), ck));
            }
        }
        s.headers.push(("X-Xs-From-Web".into(), "0".into()));
        let method = if raw.is_some() { "POST" } else { "GET" };
        let r = do_request(&self.http, method, &s.url, &s.headers, raw.as_deref()).await?;
        self.parse_opts(&r, with_cookie)
    }

    pub async fn profile(&self) -> Result<Profile, String> {
        let m = self.get("/reading/user/info/v1/", &[]).await?;
        let d = &m["data"];
        let uid = jstr(&d["biz_user_id"]);
        if !d.is_object() || uid.trim().is_empty() {
            return Err("SESSION_EXPIRED:登录已失效，请重新登录".into());
        }
        let avatar = img_url(&nz(jstr(&d["expand_avatar_url"]), jstr(&d["avatar_url"])));
        let cover = img_url(&jstr(&d["profile_cover_url"]));
        Ok(Profile {
            uid,
            name: jstr(&d["user_name"]),
            avatar,
            cover,
            signature: jstr(&d["description"]),
            vip: jstr(&d["vip_info"]["is_vip"]) == "1",
            watch_ms: jnum(&d["video_consume_duration"]) as i64,
            active_days: jnum(&d["active_day"]) as i32,
        })
    }

    pub async fn heartbeat(&self) -> Result<(), String> {
        let q = self.params().await?;
        let mut h = self.headers();
        h.push(("Content-Type".into(), "application/x-www-form-urlencoded".into()));
        let u = format!("{APP_HOST}/passport/token/beat/v2/?{}", encode_params(&q));
        let r = do_request(&self.http, "POST", &u, &h, Some(b"scene=normal")).await?;
        let _ = self.parse(&r)?;
        Ok(())
    }

    pub async fn logout_remote(&self) {
        self.logout_remote_with_cookie(&self.user.cookie_string()).await;
    }

    /// 用退出前快照的 cookie 做远程退出：本地登录态已先清除落盘，
    /// 远程请求慢/失败/进程被杀都不影响退出持久化。
    pub async fn logout_remote_with_cookie(&self, cookie: &str) {
        if cookie.is_empty() {
            return;
        }
        if let Ok(q) = self.params().await {
            let body = b"{}";
            let mut h = vec![
                ("User-Agent".into(), self.devices.profile().ua.clone()),
                ("Accept".into(), "application/json; charset=UTF-8".into()),
                ("Cookie".into(), cookie.to_string()),
            ];
            h.push(("Content-Type".into(), "application/json; charset=UTF-8".into()));
            h.push(("x-ss-stub".into(), hex::encode_upper(md5_bytes(body))));
            let u = format!("{APP_HOST}/passport/user/logout/?{}", encode_params(&q));
            let _ = do_request(&self.http, "POST", &u, &h, Some(body)).await;
        }
    }

    pub async fn history(&self, limit: usize) -> Result<Vec<Entry>, String> {
        let mut out = Vec::new();
        let mut offset = 0i64;
        while out.len() < limit {
            let m = self
                .get(
                    "/reading/bookapi/read_history/list/v1/",
                    &[
                        ("book_type".into(), "2".into()),
                        ("limit".into(), "500".into()),
                        ("last_min_read_timestamp_ms".into(), "0".into()),
                        ("offset".into(), offset.to_string()),
                        ("full_field".into(), "false".into()),
                        ("is_first_load".into(), "false".into()),
                        ("query_soft_deleted".into(), "false".into()),
                    ],
                )
                .await?;
            check_ok(&m, "读取观看历史")?;
            let blk = &m["data"];
            if !blk.is_object() || blk.get("has_more").is_none() {
                return Err("观看历史分页状态不完整，请重试".into());
            }
            if let Some(rows) = blk["data_list"].as_array() {
                for row in rows {
                    if row["is_delete"].as_bool() == Some(true) {
                        continue;
                    }
                    let mut sid = jstr(&row["book_id_str"]);
                    if sid.is_empty() || sid == "null" {
                        sid = jstr(&row["book_id"]);
                    }
                    if !is_digits(&sid) {
                        continue;
                    }
                    let ep_idx = (jnum(&row["vid_index"]) as i32 - 1).max(0);
                    let vid_n = jnum(&row["vid"]) as i64;
                    let vid = if vid_n > 0 { jstr(&row["vid"]) } else { String::new() };
                    out.push(Entry {
                        series_id: sid,
                        title: jstr(&row["book_name"]),
                        cover: img_url(&jstr(&row["thumb_url"])),
                        vid,
                        episode_index: ep_idx,
                        episode_count: jnum(&row["episode_cnt"]) as i32,
                        position_ms: jnum(&row["current_play_position"]) as i32,
                        time: norm_ms(jnum(&row["read_timestamp_ms"]) as i64),
                    });
                }
            }
            let more = blk["has_more"].as_bool() == Some(true);
            let next = jnum(&blk["next_offset"]) as i64;
            if !more {
                break;
            }
            if next <= offset {
                return Err("观看历史分页不完整，请重试".into());
            }
            offset = next;
        }
        out.sort_by_key(|a| std::cmp::Reverse(norm_ms(a.time)));
        out.truncate(limit);
        Ok(out)
    }

    pub async fn apply_progress(&self, list: &mut [Entry]) {
        let mut ids: Vec<i64> = Vec::new();
        let mut seen = HashSet::new();
        for e in list.iter() {
            if is_digits(&e.series_id) && seen.insert(e.series_id.clone()) {
                if let Ok(n) = e.series_id.parse::<i64>() {
                    ids.push(n);
                }
            }
        }
        for chunk in ids.chunks(50) {
            let body = serde_json::json!({ "book_ids": { "2": chunk } });
            let Ok(m) = self.post("/reading/bookapi/read_progress/get/v1/", &body).await else {
                return;
            };
            if check_ok(&m, "读取播放进度").is_err() {
                return;
            }
            let mut by: HashMap<String, &serde_json::Value> = HashMap::new();
            if let Some(arr) = m["video_data"].as_array() {
                for row in arr {
                    let sid = jstr(&row["series_id"]);
                    if !sid.is_empty() {
                        by.insert(sid, row);
                    }
                }
            }
            for item in list.iter_mut() {
                let Some(&row) = by.get(&item.series_id) else {
                    continue;
                };
                let idx = (jnum(&row["vid_index"]) as i32 - 1).max(0);
                let watched_at = norm_ms(jnum(&row["last_watch_time"]) as i64);
                let cur_time = norm_ms(item.time);
                if watched_at > 0 && cur_time > 0 && watched_at + 999 < cur_time {
                    continue;
                }
                if watched_at > cur_time {
                    item.time = watched_at;
                }
                item.episode_index = idx;
                item.position_ms = jnum(&row["current_play_time"]) as i32;
                let cnt = jnum(&row["episode_count"]) as i32;
                if cnt > 0 {
                    item.episode_count = cnt;
                }
                let v = jstr(&row["vid"]);
                if !v.is_empty() && v != "0" {
                    item.vid = v;
                }
            }
        }
    }

    pub async fn cloud_history(&self, limit: usize) -> Result<Vec<Entry>, String> {
        // 先将本地待上传进度与待删除记录刷到云端，确保各端读取一致
        self.flush_dirty_progress().await;
        let mut h = self.history(limit).await?;
        self.apply_progress(&mut h).await;
        h.sort_by_key(|a| std::cmp::Reverse(norm_ms(a.time)));
        // Reload disk state so writes from standalone player processes are visible.
        let local: Vec<LocalProgressRow> = {
            let mut g = self.lib_rows.lock().unwrap();
            self.reload_lib_locked(&mut g);
            g.values().cloned().collect()
        };
        let mut by_id: HashMap<String, Entry> = h
            .into_iter()
            .map(|e| (e.series_id.clone(), e))
            .collect();
        for lr in local {
            if lr.deleted {
                if let Some(cur) = by_id.get(&lr.series_id) {
                    if norm_ms(lr.ts) >= norm_ms(cur.time) {
                        by_id.remove(&lr.series_id);
                    }
                }
                continue;
            }
            let replace = match by_id.get(&lr.series_id) {
                None => true,
                Some(cur) => norm_ms(lr.ts) >= norm_ms(cur.time),
            };
            if replace {
                let prev = by_id.get(&lr.series_id).cloned().unwrap_or_default();
                by_id.insert(
                    lr.series_id.clone(),
                    Entry {
                        series_id: lr.series_id,
                        title: nz(lr.title, prev.title),
                        cover: img_url(&nz(lr.cover, prev.cover)),
                        vid: lr.vid,
                        episode_index: lr.index,
                        episode_count: if lr.episode_count > 0 {
                            lr.episode_count
                        } else {
                            prev.episode_count
                        },
                        position_ms: lr.pos,
                        time: norm_ms(lr.ts),
                    },
                );
            }
        }
        let mut out: Vec<Entry> = by_id.into_values().collect();
        out.sort_by_key(|a| std::cmp::Reverse(norm_ms(a.time)));
        out.truncate(limit);
        Ok(out)
    }

    pub fn local_history(&self, limit: usize) -> Vec<Entry> {
        let mut g = self.lib_rows.lock().unwrap();
        self.reload_lib_locked(&mut g);
        let mut list: Vec<Entry> = g
            .values()
            .filter(|r| !r.deleted)
            .map(|r| Entry {
                series_id: r.series_id.clone(),
                title: r.title.clone(),
                cover: img_url(&r.cover),
                vid: r.vid.clone(),
                episode_index: r.index,
                episode_count: r.episode_count,
                position_ms: r.pos,
                time: norm_ms(r.ts),
            })
            .collect();
        list.sort_by_key(|a| std::cmp::Reverse(norm_ms(a.time)));
        list.truncate(limit);
        list
    }

    pub fn save_local_progress(&self, row: LocalProgressRow) {
        let mut g = self.lib_rows.lock().unwrap();
        self.reload_lib_locked(&mut g);
        g.insert(row.series_id.clone(), row);
        self.save_lib_locked(&g);
    }

    pub fn forget_local_history(&self, series_id: &str) -> i64 {
        let now = now_ms();
        let mut g = self.lib_rows.lock().unwrap();
        self.reload_lib_locked(&mut g);
        if let Some(r) = g.get_mut(series_id) {
            r.deleted = true;
            r.dirty = true;
            r.ts = now;
        } else {
            g.insert(
                series_id.to_string(),
                LocalProgressRow {
                    series_id: series_id.to_string(),
                    ts: now,
                    dirty: true,
                    deleted: true,
                    ..Default::default()
                },
            );
        }
        self.save_lib_locked(&g);
        now
    }

    fn reload_lib_locked(&self, g: &mut HashMap<String, LocalProgressRow>) {
        let Some(bytes) = crate::secret::read(&self.lib_path) else {
            return;
        };
        let Ok(disk) = serde_json::from_slice::<HashMap<String, LocalProgressRow>>(&bytes) else {
            return;
        };
        for (k, row) in disk {
            let take = match g.get(&k) {
                None => true,
                Some(cur) => {
                    norm_ms(row.ts) > norm_ms(cur.ts)
                        || (norm_ms(row.ts) == norm_ms(cur.ts) && row.deleted && !cur.deleted)
                }
            };
            if take {
                g.insert(k, row);
            }
        }
    }

    pub fn clear_local_library(&self) {
        let mut g = self.lib_rows.lock().unwrap();
        g.clear();
        let _ = std::fs::remove_file(&self.lib_path);
    }

    fn save_lib_locked(&self, g: &HashMap<String, LocalProgressRow>) {
        if let Ok(json) = serde_json::to_vec(g) {
            let _ = crate::secret::write(&self.lib_path, &json);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn report_progress(
        &self,
        series_id: &str,
        vid: &str,
        index: i32,
        pos: i32,
        title: &str,
        cover: &str,
        episode_count: i32,
        upload_now: bool,
    ) -> Result<(), String> {
        if !is_digits(series_id) || !is_digits(vid) {
            return Err("参数无效".into());
        }
        let ts = now_ms();
        let row = LocalProgressRow {
            series_id: series_id.to_string(),
            vid: vid.to_string(),
            index: index.max(0),
            pos: pos.max(0),
            title: title.to_string(),
            cover: cover.to_string(),
            episode_count: episode_count.max(0),
            ts,
            dirty: true,
            deleted: false,
        };
        self.save_local_progress(row.clone());
        if upload_now && self.user.logged_in() {
            self.upload_progress_rows(std::slice::from_ref(&row)).await?;
            let mut g = self.lib_rows.lock().unwrap();
            self.reload_lib_locked(&mut g);
            if let Some(cur) = g.get_mut(&row.series_id) {
                if cur.ts == row.ts {
                    cur.dirty = false;
                }
            }
            self.save_lib_locked(&g);
        }
        Ok(())
    }

    pub async fn flush_dirty_progress(&self) {
        if !self.user.logged_in() {
            return;
        }
        let (dirty_watch, dirty_del): (Vec<LocalProgressRow>, Vec<LocalProgressRow>) = {
            let mut g = self.lib_rows.lock().unwrap();
            self.reload_lib_locked(&mut g);
            let mut w = Vec::new();
            let mut d = Vec::new();
            for r in g.values() {
                if !r.dirty {
                    continue;
                }
                if r.deleted {
                    d.push(r.clone());
                } else {
                    w.push(r.clone());
                }
            }
            (w, d)
        };
        if !dirty_watch.is_empty() && self.upload_progress_rows(&dirty_watch).await.is_ok() {
            self.clear_dirty_flags(&dirty_watch);
        }
        if !dirty_del.is_empty() && self.delete_history_rows(&dirty_del).await.is_ok() {
            self.clear_dirty_flags(&dirty_del);
        }
    }

    fn clear_dirty_flags(&self, rows: &[LocalProgressRow]) {
        let mut g = self.lib_rows.lock().unwrap();
        self.reload_lib_locked(&mut g);
        for r in rows {
            if let Some(cur) = g.get_mut(&r.series_id) {
                if cur.ts == r.ts {
                    cur.dirty = false;
                }
            }
        }
        self.save_lib_locked(&g);
    }

    async fn upload_progress_rows(&self, rows: &[LocalProgressRow]) -> Result<(), String> {
        let mut books = Vec::new();
        let mut hist_list = Vec::new();
        for r in rows {
            if !is_digits(&r.series_id) || !is_digits(&r.vid) {
                continue;
            }
            let ep_num = r.index.max(0) + 1;
            books.push(serde_json::json!({
                "book_id": r.series_id, "book_type": 2, "item_id": r.vid, "read_timestamp_ms": r.ts, "current_play_time": r.pos.max(0),
                "player_cumulative_total_duration": 0, "vid_index": ep_num, "channel_id": 0, "cur_channel_id": 0,
                "page_index": 0, "page_progress_rate": 0.0, "paragraph_offset": 0, "progress_type": 0, "tone_id": 0,
                "check_timestamp": false, "is_listen_mode": false, "is_local_book": false, "listen_and_read": false,
            }));
            if let (Ok(sid), Ok(v)) = (r.series_id.parse::<i64>(), r.vid.parse::<i64>()) {
                hist_list.push(serde_json::json!({
                    "book_id": sid, "book_type": 2, "is_delete": false, "read_timestamp_ms": r.ts,
                    "update_timestamp_ms": r.ts, "recent_reads": 0, "tone_id": 0, "current_play_position": r.pos.max(0),
                    "player_accumulate_total_time": r.pos.max(0), "vid_index": ep_num, "vid": v, "episode_cnt": 0, "duration": 0,
                    "series_play_cnt": 0, "retain_video_play_time": 0, "digged_count": 0, "user_digg": false, "is_listen_mode": false,
                    "is_multi_season": 0, "season_index": 0, "chapter_index": 0, "is_interactive_game": false,
                    "origin_novel_book_id": 0, "meet_guide_comment_tag": false, "user_playlet_comment_flag": false, "use_soft_delete": false
                }));
            }
        }
        if !books.is_empty() {
            let m = self
                .post("/reading/bookapi/read_progress/upload/v1/", &serde_json::json!({ "books": books }))
                .await?;
            check_ok(&m, "同步播放进度")?;
        }
        if !hist_list.is_empty() {
            let m = self
                .account_post(
                    "/reading/bookapi/read_history/update/v1/",
                    &serde_json::json!({ "update_datas": hist_list }),
                )
                .await?;
            check_ok(&m, "上报观看历史")?;
            if m["data"]["update_fail_datas"].as_array().is_some_and(|a| !a.is_empty()) {
                return Err("观看历史被服务端拒绝".into());
            }
        }
        Ok(())
    }

    async fn delete_history_rows(&self, rows: &[LocalProgressRow]) -> Result<(), String> {
        let mut del_list = Vec::new();
        for r in rows {
            if let Ok(sid) = r.series_id.parse::<i64>() {
                let ts = if r.ts > 0 { r.ts } else { now_ms() };
                del_list.push(serde_json::json!({
                    "book_id": sid,
                    "book_type": 2,
                    "is_delete": true,
                    "use_soft_delete": false,
                    "update_timestamp_ms": ts,
                    "read_timestamp_ms": ts
                }));
            }
        }
        if del_list.is_empty() {
            return Ok(());
        }
        let m = self
            .account_post(
                "/reading/bookapi/read_history/update/v1/",
                &serde_json::json!({ "update_datas": del_list }),
            )
            .await?;
        check_ok(&m, "删除观看历史")?;
        if m["data"]["update_fail_datas"].as_array().is_some_and(|a| !a.is_empty()) {
            return Err("远端删除观看历史失败".into());
        }
        Ok(())
    }

    async fn account_post(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let dev = self.devices.get().await?;
        let profile = self.devices.profile();
        let raw = serde_json::to_vec(body).map_err(|e| e.to_string())?;
        let mut q = vec![
            ("ac".into(), "wifi".into()),
            ("aid".into(), "8662".into()),
            ("app_name".into(), "novelread".into()),
            ("channel".into(), profile.channel.clone()),
            ("device_brand".into(), profile.device_brand.clone()),
            ("device_id".into(), dev.id.clone()),
            ("device_platform".into(), "android".into()),
            ("device_manufacturer".into(), profile.device_manufacturer.clone()),
            ("device_type".into(), profile.device_type.clone()),
            ("dpi".into(), profile.dpi.clone()),
            ("iid".into(), dev.iid.clone()),
            ("language".into(), "zh".into()),
            ("manifest_version_code".into(), profile.version_code.clone()),
            ("os".into(), "android".into()),
            ("os_api".into(), profile.os_api.clone()),
            ("os_version".into(), profile.os_version.clone()),
            ("resolution".into(), profile.resolution.clone()),
            ("rom_version".into(), profile.rom_version.clone()),
            ("ssmix".into(), "a".into()),
            ("update_version_code".into(), profile.version_code.clone()),
            ("version_code".into(), profile.version_code.clone()),
            ("version_name".into(), profile.version_name.clone()),
        ];
        if !dev.cdid.is_empty() {
            q.push(("cdid".into(), dev.cdid.clone()));
        }
        if !dev.openudid.is_empty() {
            q.push(("openudid".into(), dev.openudid.clone()));
        }
        let stamp = now_ms();
        let (query, signed_hdrs) =
            sign_passport_request_version(&mut q, &raw, stamp, &dev.id, &profile.version_name)?;
        let mut h: Vec<(String, String)> = signed_hdrs.into_iter().collect();
        h.push(("User-Agent".into(), profile.ua.clone()));
        h.push(("Content-Type".into(), "application/json; charset=UTF-8".into()));
        h.push(("Accept".into(), "application/json; charset=utf-8".into()));
        h.push(("Passport-Sdk-Version".into(), "50561".into()));
        h.push(("X-SS-DP".into(), "8662".into()));
        h.push(("Cookie".into(), self.user.cookie_string()));
        h.push((
            "X-Reading-Request".into(),
            format!("{stamp}-{}", protocol_random() & 0x7fffffff),
        ));
        let u = format!("{APP_HOST}{path}?{query}");
        let r = do_request(&self.http, "POST", &u, &h, Some(&raw)).await?;
        if r.status < 200 || r.status >= 300 {
            return Err(format!("HTTP {}", r.status));
        }
        let m = r.json().map_err(|_| "空响应".to_string())?;
        let code = jnum(&m["code"]) as i64;
        if jstr(&m["message"]).contains("session_expired") || code == 100004 {
            return Err("SESSION_EXPIRED:登录已失效，请重新登录".into());
        }
        Ok(m)
    }

    pub async fn delete_history(&self, series_id: &str) -> Result<(), String> {
        if !is_digits(series_id) {
            return Err("参数无效".into());
        }
        let ts = self.forget_local_history(series_id);
        let row = LocalProgressRow {
            series_id: series_id.to_string(),
            ts,
            dirty: true,
            deleted: true,
            ..Default::default()
        };
        if !self.user.logged_in() {
            return Ok(());
        }
        self.delete_history_rows(std::slice::from_ref(&row)).await?;
        self.clear_dirty_flags(std::slice::from_ref(&row));
        Ok(())
    }

    pub async fn favorites(&self) -> Result<Vec<Entry>, String> {
        let m = self
            .get(
                "/reading/bookapi/bookshelf/video/info/v1/",
                &[("offset".into(), "0".into()), ("count".into(), "0".into())],
            )
            .await?;
        check_ok(&m, "读取收藏")?;
        let mut out = Vec::new();
        if let Some(arr) = m["data"]["video_shelf_info"].as_array() {
            for row in arr {
                let v = if row["video_data"].is_object() {
                    &row["video_data"]
                } else {
                    row
                };
                let sid = nz(
                    jstr(&v["series_id"]),
                    nz(jstr(&row["series_id"]), jstr(&row["book_id"])),
                );
                if !is_digits(&sid) {
                    continue;
                }
                let mut t = jnum(&row["collect_time"]) as i64;
                if t > 0 && t < 10_000_000_000 {
                    t *= 1000;
                }
                let ep_idx = (jnum(&v["vid_index"]) as i32 - 1).max(0);
                let vid = if jnum(&v["vid"]) > 0.0 {
                    jstr(&v["vid"])
                } else {
                    String::new()
                };
                out.push(Entry {
                    series_id: sid,
                    title: nz(jstr(&row["series_title"]), jstr(&v["title"])),
                    cover: img_url(&nz(
                        jstr(&row["series_cover_url"]),
                        nz(
                            jstr(&v["cover_url"]),
                            nz(jstr(&v["cover"]), jstr(&v["thumb_url"])),
                        ),
                    )),
                    vid,
                    episode_index: ep_idx,
                    episode_count: jnum(&v["episode_cnt"]) as i32,
                    position_ms: 0,
                    time: t,
                });
            }
        }
        out.sort_by_key(|a| std::cmp::Reverse(a.time));
        self.apply_progress(&mut out).await;
        Ok(out)
    }

    pub async fn set_favorite(&self, series_id: &str, add: bool) -> Result<(), String> {
        if !is_digits(series_id) {
            return Err("剧集编号无效".into());
        }
        let ts = now_ms();
        let op = if add { 0 } else { 1 };
        let body = serde_json::json!({
            "book_id_list": [series_id], "is_cancelled": false, "modify_time": [ts],
            "update_bookshelf_video_list": [{
                "book_id": series_id, "book_type": 2, "group_name": "",
                "modify_time": ts, "video_shelf_operate_type": op
            }],
        });
        let m = self
            .signed(
                APP_HOST,
                "/reading/bookapi/bookshelf/video/update/v1/",
                &[],
                Some(&body),
            )
            .await?;
        let what = if add { "加入收藏" } else { "取消收藏" };
        check_ok(&m, what)?;
        for i in 0..3 {
            if i > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            if let Ok(fav) = self.favorites().await {
                let found = fav.iter().any(|f| f.series_id == series_id);
                if found == add {
                    return Ok(());
                }
            }
        }
        Err("云端收藏状态未确认，请重试".into())
    }

    /// 预约列表（60s 内存缓存）：状态展示/写前核对走缓存，写后定向回读走 fresh。
    pub async fn reservations(&self, online: bool) -> Result<Vec<Reservation>, String> {
        let key = self.user.session_key();
        {
            let cache = self.res_cache.lock().unwrap();
            if let Some((ts, k, rows)) = cache.get(&online) {
                if *k == key && now_ms().saturating_sub(*ts) < 60_000 {
                    return Ok(rows.clone());
                }
            }
        }
        let (rows, _) = self.fetch_reservations(online, None).await?;
        self.store_res_cache(online, rows.clone());
        Ok(rows)
    }

    fn store_res_cache(&self, online: bool, rows: Vec<Reservation>) {
        let key = self.user.session_key();
        self.res_cache.lock().unwrap().insert(online, (now_ms(), key, rows));
    }

    fn invalidate_res_cache(&self) {
        self.res_cache.lock().unwrap().clear();
    }

    /// 定向回读：只扫相关一态列表，找到目标即早停（取消确认消失需扫完该态）。
    async fn reservations_contains(&self, online: bool, series_id: &str, rid: &str)
        -> Result<bool, String> {
        let (_, found) = self.fetch_reservations(online, Some((series_id, rid))).await?;
        Ok(found)
    }

    async fn fetch_reservations(&self, online: bool, find: Option<(&str, &str)>)
        -> Result<(Vec<Reservation>, bool), String> {
        // 翻页拉全：has_more/next_offset/session_id 续拉（上限 20 页防死循环），
        // 否则预约超过 50 条时状态判断与回读确认都会漏。find 命中即早停。
        let mut out: Vec<Reservation> = Vec::new();
        let mut offset: i64 = 0;
        let mut session_id = String::new();
        for _page in 0..20 {
            let q = vec![
                ("offset".into(), offset.to_string()),
                ("limit".into(), "50".into()),
                ("is_online".into(), online.to_string()),
                ("tab_type".into(), "13".into()),
                ("session_id".into(), session_id.clone()),
                ("subscribe_order_type".into(), "0".into()),
                ("swipe_type".into(), "0".into()),
                ("need_calendar_schema".into(), "false".into()),
                ("subscribe_offset".into(), "0".into()),
            ];
            let m = self
                .signed(SUBSCRIBE_HOST, "/reading/user/subscribe/list/v1/", &q, None)
                .await?;
            check_ok(&m, "读取预约")?;
            let data = &m["data"];
            let mut count = 0usize;
            if let Some(arr) = data["subscribe_items"].as_array() {
                count = arr.len();
                for row in arr {
                    let sd = &row["subscribe_data"];
                    let on = row["is_online"].as_bool().unwrap_or(online);
                    let rid = jstr(&row["item_id"]);
                    let id = if on {
                        nz(jstr(&sd["series_id"]), rid.clone())
                    } else {
                        nz(rid.clone(), jstr(&sd["series_id"]))
                    };
                    if !is_digits(&id) {
                        continue;
                    }
                    let mut t = jnum(&row["expected_publish_time"]) as i64;
                    if t == 0 {
                        t = jnum(&row["schedule_publish_time"]) as i64;
                    }
                    if t > 0 && t < 10_000_000_000 {
                        t *= 1000;
                    }
                    if out.iter().any(|r: &Reservation| {
                        !rid.is_empty() && r.reservation_id == rid
                    }) {
                        continue;
                    }
                    out.push(Reservation {
                        series_id: id,
                        title: nz(
                            jstr(&sd["title"]),
                            nz(jstr(&row["name"]), jstr(&row["title"])),
                        ),
                        cover: img_url(&nz(jstr(&sd["cover"]), jstr(&row["cover"]))),
                        online: on,
                        desc: nz(jstr(&sd["video_desc"]), jstr(&row["item_desc"])),
                        episode_count: jnum(&sd["episode_cnt"]) as i32,
                        reservation_id: rid,
                        publish_text: publish_label(t, &jstr(&row["expected_rec_text"])),
                        time: t,
                    });
                }
            }
            let has_more = data["has_more"].as_bool();
            if has_more == Some(false) || (has_more.is_none() && count < 50) {
                break;
            }
            let next = jnum(&data["next_offset"]) as i64;
            if has_more == Some(true) && next <= offset {
                break;
            }
            let sid = jstr(&data["session_id"]);
            if !sid.is_empty() {
                session_id = sid;
            }
            if let Some((sid, rid)) = find {
                if out.iter().any(|r| r.series_id == sid
                    || (!rid.is_empty() && r.reservation_id == rid)) {
                    return Ok((out, true));
                }
            }
            offset = if next > offset { next } else { offset + 50 };
        }
        let found = match find {
            Some((sid, rid)) => out.iter().any(|r| r.series_id == sid
                || (!rid.is_empty() && r.reservation_id == rid)),
            None => false,
        };
        Ok((out, found))
    }

    /// 全站上线日历：与预约同一端点，打开 need_calendar_schema 返回官方 15 天
    /// date_list + 指定日期当日剧。公开可读：游客（无 cookie）也能拉，登录后
    /// 行内带已预约状态。date 为 yyyyMMdd（空=今天，北京时间）。
    pub async fn calendar(
        &self,
        date: &str,
        offset: i64,
        subscribe_offset: i64,
        session_id: &str,
        gender: i64,
    ) -> Result<CalendarData, String> {
        // 真机失败而本地游客成功，差异只在登录态/网络路径：依次回退
        // 带登录态 → 游客（公开接口不依赖登录，过期 session 不该拖垮日历）
        // → 备用域名（同路径 api5 实测可达，绕开 reading 域名 DNS/TLS 问题）。
        // 任一成功且有日期条即返回；全空视为接口空返回而非错误。
        let logged = self.user.logged_in();
        let attempts: Vec<(&str, bool)> = if logged {
            vec![
                (SUBSCRIBE_HOST, true),
                (SUBSCRIBE_HOST, false),
                (APP_HOST, false),
                (APP_HOST, true),
            ]
        } else {
            vec![(SUBSCRIBE_HOST, false), (APP_HOST, false)]
        };
        let mut empty_ok: Option<CalendarData> = None;
        let mut last_err = String::new();
        for (host, with_cookie) in attempts {
            match self
                .calendar_once(host, with_cookie, date, offset, subscribe_offset, session_id, gender)
                .await
            {
                Ok(d) if !d.days.is_empty() || !d.items.is_empty() => return Ok(d),
                Ok(d) => {
                    if empty_ok.is_none() {
                        empty_ok = Some(d);
                    }
                }
                Err(e) => last_err = e,
            }
        }
        if let Some(d) = empty_ok {
            return Ok(d);
        }
        Err(shorten_net_err(&last_err))
    }

    async fn calendar_once(
        &self,
        host: &str,
        with_cookie: bool,
        date: &str,
        offset: i64,
        subscribe_offset: i64,
        session_id: &str,
        gender: i64,
    ) -> Result<CalendarData, String> {
        let target = if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) {
            date.to_string()
        } else {
            let zone = FixedOffset::east_opt(8 * 3600).unwrap();
            chrono::Utc::now()
                .with_timezone(&zone)
                .format("%Y%m%d")
                .to_string()
        };
        let mut q = vec![
            ("offset".into(), offset.max(0).to_string()),
            ("limit".into(), "50".into()),
            ("tab_type".into(), "5".into()),
            ("session_id".into(), session_id.to_string()),
            ("subscribe_order_type".into(), "0".into()),
            ("swipe_type".into(), "0".into()),
            ("need_calendar_schema".into(), "true".into()),
            ("subscribe_offset".into(), subscribe_offset.max(0).to_string()),
            ("target_date".into(), target.clone()),
        ];
        if gender > 0 {
            q.push(("gender".into(), gender.to_string()));
        }
        let m = self
            .signed_opts(host, "/reading/user/subscribe/list/v1/", &q, None, with_cookie)
            .await?;
        check_ok(&m, "读取上线日历")?;
        let data = &m["data"];
        // 日期条：calendar_schema.date_list，元素可能是字符串或对象，两种都认。
        let mut days = Vec::new();
        let date_list = data["calendar_schema"]["date_list"]
            .as_array()
            .or_else(|| data["calendar_schema"]["dates"].as_array())
            .or_else(|| data["date_list"].as_array());
        if let Some(arr) = date_list {
            for row in arr {
                let (d, label) = if let Some(s) = row.as_str() {
                    (s.to_string(), String::new())
                } else {
                    let mut d = nz(
                        jstr(&row["date"]),
                        nz(jstr(&row["day"]), jstr(&row["target_date"])),
                    );
                    if d.is_empty() {
                        let ts = jnum(&row["timestamp"]) as i64;
                        if ts > 0 {
                            let zone = FixedOffset::east_opt(8 * 3600).unwrap();
                            let ms = if ts < 10_000_000_000 { ts * 1000 } else { ts };
                            if let Some(dt) = zone.timestamp_millis_opt(ms).single() {
                                d = dt.format("%Y%m%d").to_string();
                            }
                        }
                    }
                    let label = nz(
                        jstr(&row["label"]),
                        nz(jstr(&row["week"]), jstr(&row["weekday"])),
                    );
                    (d, label)
                };
                let digits: String = d.chars().filter(|c| c.is_ascii_digit()).collect();
                if digits.len() == 8 {
                    days.push(CalendarDay {
                        date: digits,
                        label,
                    });
                }
            }
        }
        days.sort_by(|a, b| a.date.cmp(&b.date));
        days.dedup_by(|a, b| a.date == b.date);

        let mut items = Vec::new();
        let item_rows = data["subscribe_items"]
            .as_array()
            .or_else(|| data["items"].as_array())
            .or_else(|| data["list"].as_array());
        if let Some(arr) = item_rows {
            for row in arr {
                let sd = &row["subscribe_data"];
                let ds = &row["detail_schema"];
                let on = row["is_online"].as_bool().unwrap_or(false);
                let id = nz(
                    jstr(&sd["series_id"]),
                    nz(jstr(&row["item_id"]), jstr(&ds["series_id"])),
                );
                if !is_digits(&id) {
                    continue;
                }
                let mut t = jnum(&row["expected_publish_time"]) as i64;
                if t == 0 {
                    t = jnum(&row["schedule_publish_time"]) as i64;
                }
                if t == 0 {
                    t = jnum(&ds["publish_time"]) as i64;
                }
                if t > 0 && t < 10_000_000_000 {
                    t *= 1000;
                }
                // 类型编码两套并存：未上线行 detail_schema.video_content_type，
                // 已上线行 subscribe_data.content_type。原始值原样带出，归一见 calendar_category。
                // detail_schema 未上线行是 URL 字符串（…&video_content_type=1007），
                // 已上线行没有它、类型在 subscribe_data.content_type。
                let ds_str = jstr(&row["detail_schema"]);
                let mut ct = ds_str
                    .split("video_content_type=")
                    .nth(1)
                    .and_then(|v| v.split('&').next())
                    .and_then(|v| v.parse::<i32>().ok())
                    .unwrap_or(0);
                if ct == 0 {
                    ct = jnum(&ds["video_content_type"]) as i32;
                }
                if ct == 0 {
                    ct = jnum(&sd["content_type"]) as i32;
                }
                if ct == 0 {
                    ct = jnum(&row["content_type"]) as i32;
                }
                let mut tags = nz(
                    jstr(&sd["tags"]),
                    nz(jstr(&row["tags"]), jstr(&ds["tags"])),
                );
                if tags.is_empty() {
                    if let Some(arr) = row["categories"].as_array() {
                        tags = arr
                            .iter()
                            .map(|v| jstr(v))
                            .filter(|v| !v.is_empty())
                            .collect::<Vec<_>>()
                            .join(" · ");
                    }
                }
                if tags.is_empty() {
                    tags = jstr(&row["category"]);
                }
                let subscribed = row["is_subscribed"].as_bool().unwrap_or(false)
                    || row["subscribed"].as_bool().unwrap_or(false)
                    || jnum(&row["subscribe_status"]) as i64 == 1
                    || jnum(&sd["subscribe_status"]) as i64 == 1;
                items.push(CalendarItem {
                    series_id: id,
                    title: nz(
                        jstr(&sd["title"]),
                        nz(jstr(&row["name"]), nz(jstr(&row["title"]), jstr(&ds["title"]))),
                    ),
                    cover: img_url(&nz(
                        jstr(&sd["cover"]),
                        nz(jstr(&row["cover"]), jstr(&ds["cover"])),
                    )),
                    desc: nz(
                        jstr(&sd["video_desc"]),
                        nz(jstr(&row["item_desc"]), jstr(&ds["video_desc"])),
                    ),
                    episode_count: {
                        let mut n = jnum(&sd["episode_cnt"]) as i32;
                        if n == 0 {
                            n = jnum(&ds["episode_cnt"]) as i32;
                        }
                        if n == 0 {
                            n = jnum(&row["episode_cnt"]) as i32;
                        }
                        n
                    },
                    online: on,
                    publish_text: publish_label(t, &jstr(&row["sub_info"])),
                    time: t,
                    subscribed,
                    reservation_id: {
                        let rid = jstr(&row["item_id"]);
                        if rid == "0" { String::new() } else { rid }
                    },
                    content_type: ct,
                    category: calendar_category(ct, &tags).to_string(),
                    tags,
                });
            }
        }
        let next_offset = {
            let mut v = jnum(&data["offset"]) as i64;
            if v == 0 {
                v = jnum(&data["next_offset"]) as i64;
            }
            v
        };
        let sub_off = jnum(&data["subscribe_offset"]) as i64;
        Ok(CalendarData {
            today: nz(
                jstr(&data["calendar_schema"]["current_date"]),
                target.clone(),
            ),
            date: target,
            days,
            items,
            next_offset,
            subscribe_offset: sub_off,
            session_id: nz(jstr(&data["session_id"]), session_id.to_string()),
            has_more: data["has_more"].as_bool().unwrap_or(false),
        })
    }

    /// 预约/取消预约（第三方实测协议）：
    /// - 预约：uncover_subscribe，item_id=预约凭证 reservationId（subscribe_item.item_id，
    ///   缺失才用剧集 id 数字兜底），item_type=3，op_type=1，subscribe_source=0。
    /// - 取消：/reading/user/subscribe/delete/v0/，item_id=[预约记录 id]，
    ///   is_online/tab_type=13；缺凭证先回查预约列表，仍缺则报错不乱写
    ///   （用剧集 id 取消会 code=0 假成功）。
    /// - 写后回读两态预约列表确认才算成功；未确认报错，界面保留原状态。
    pub async fn set_reservation(
        &self,
        series_id: &str,
        reservation_id: &str,
        add: bool,
        online: bool,
    ) -> Result<(), String> {
        if !is_digits(series_id) && !is_digits(reservation_id) {
            return Err("剧集编号无效".into());
        }
        // 写前核对真实状态：两态列表并行拉（60s 缓存命中零请求），
        // 已约再约/未约取消直接按真实态返回，不重复写、不假成功（OOIUa 口径）。
        let mut pre_rows: Vec<Reservation> = Vec::new();
        {
            let (off, onl) = tokio::join!(self.reservations(false), self.reservations(true));
            let mut present = false;
            let mut read_ok = true;
            for res in [off, onl] {
                match res {
                    Ok(rows) => {
                        if rows.iter().any(|r| {
                            r.series_id == series_id
                                || (!reservation_id.is_empty()
                                    && r.reservation_id == reservation_id)
                        }) {
                            present = true;
                        }
                        pre_rows.extend(rows);
                    }
                    Err(_) => read_ok = false,
                }
            }
            if read_ok && present == add {
                return Ok(());
            }
            if !read_ok {
                return Err("预约状态核对失败，请稍后刷新重试".into());
            }
        }
        let mut used_id = String::new();
        if add {
            let item = if is_digits(reservation_id) {
                reservation_id.to_string()
            } else {
                series_id.to_string()
            };
            let num: u64 = item.parse().map_err(|_| "剧集编号无效".to_string())?;
            used_id = item;
            let body = serde_json::json!({
                "item_id": num, "item_type": 3, "op_type": 1, "subscribe_source": 0
            });
            let m = self
                .signed(
                    SUBSCRIBE_HOST,
                    "/reading/bookapi/search/uncover_subscribe/v1/",
                    &[],
                    Some(&body),
                )
                .await?;
            check_ok(&m, "预约")?;
        } else {
            let mut rid = reservation_id.to_string();
            if !is_digits(&rid) {
                // 缺凭证：从写前核对的列表按剧集 id 找记录 id，找不到不乱写。
                if let Some(r) = pre_rows.iter().find(|r| r.series_id == series_id) {
                    rid = r.reservation_id.clone();
                }
            }
            if !is_digits(&rid) {
                return Err("暂无可取消的预约记录，请刷新后重试".into());
            }
            used_id = rid.clone();
            let body = serde_json::json!({
                "item_id": [rid], "all_select": false, "not_del_item_id": [],
                "is_online": online, "tab_type": 13
            });
            let m = self
                .signed(
                    SUBSCRIBE_HOST,
                    "/reading/user/subscribe/delete/v0/",
                    &[],
                    Some(&body),
                )
                .await?;
            check_ok(&m, "取消预约")?;
            if let Some(fails) = m["data"]["del_fail_list"].as_array() {
                if !fails.is_empty() {
                    return Err("红果未取消这项预约，请稍后重试".into());
                }
            }
        }
        // 定向回读确认：code=0 只代表受理。只扫相关一态列表（预约查未上线态、
        // 取消查该剧所在态），命中早停；未确认报错，界面保留原状态不虚报。
        self.invalidate_res_cache();
        let verify_online = if add { false } else { online };
        let mut present = match self.reservations_contains(verify_online, series_id, &used_id).await {
            Ok(v) => v,
            Err(_) => {
                return Err(if add {
                    "已提交预约，请稍后在我的预约里刷新核对".into()
                } else {
                    "已提交取消，请稍后在我的预约里刷新核对".into()
                });
            }
        };
        if add && !present {
            // 个别剧预约后直接进已上线态：兜底再查另一态（仅未命中时多一请求）。
            if let Ok(v) = self.reservations_contains(true, series_id, &used_id).await {
                present = v;
            }
        }
        if present != add {
            return Err(if add {
                "已提交预约，请稍后在我的预约里刷新核对".into()
            } else {
                "已提交取消，请稍后在我的预约里刷新核对".into()
            });
        }
        Ok(())
    }
}

/// 网络错误原文带整条签名 URL，界面只显示可读原因（不含参数）。
fn shorten_net_err(e: &str) -> String {
    if e.contains("网络请求失败") {
        "网络请求失败（日历接口无响应）".to_string()
    } else if e.is_empty() {
        "日历加载失败".to_string()
    } else {
        e.chars().take(60).collect()
    }
}

pub fn check_ok(m: &serde_json::Value, what: &str) -> Result<(), String> {
    let mut code = jnum(&m["code"]) as i64;
    if code == 0 {
        code = jnum(&m["Code"]) as i64;
    }
    if code != 0 {
        let mut msg = jstr(&m["message"]);
        if !msg.is_empty() && !msg.eq_ignore_ascii_case("success") {
            let truncated: String = msg.chars().take(30).collect();
            msg = format!("：{truncated}");
        } else {
            msg.clear();
        }
        return Err(format!("{what}未完成（{code}）{msg}"));
    }
    Ok(())
}

/// 日历行分类归一。官方两套编码：已上线 subscribe_data.content_type
/// 1=真人短剧、1004=漫剧；未上线 detail_schema.video_content_type
/// 1002=真人短剧、1007=漫剧（开源参考实现注释称真机实测）。
/// AI 剧无独立编码（归漫剧口径），只能靠 tags 明示「AI剧」识别；
/// 未知编码返回空，不臆测分类。
fn calendar_category(content_type: i32, tags: &str) -> &'static str {
    if tags.contains("AI剧") || tags.contains("AI短剧") || tags.contains("AI生成") {
        return "ai";
    }
    match content_type {
        1 | 1002 => "short",
        1004 | 1007 => "comic",
        _ => "",
    }
}

fn publish_label(ms: i64, text: &str) -> String {
    if ms > 0 {
        let zone = FixedOffset::east_opt(8 * 3600).unwrap();
        if let Some(dt) = zone.timestamp_millis_opt(ms).single() {
            let mut s = format!("{}月{}日", dt.month(), dt.day());
            if dt.hour() != 0 || dt.minute() != 0 {
                s.push_str(&format!(" {:02}:{:02}", dt.hour(), dt.minute()));
            }
            return format!("{s} 上线");
        }
    }
    let t = text.trim();
    if t.chars().any(|c| c.is_ascii_digit()) {
        t.to_string()
    } else {
        String::new()
    }
}
