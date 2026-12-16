//! 多账号槽位管理（支持 TV / PC / Web 各端按目录隔离登录态与本地历史）。
//!
//! 兼容性设计：
//! - 老用户根目录下的 `session.json` / `library.json` 直接映射为 `default` 槽位，零迁移风险；
//! - 新增账号存放在 `<base_dir>/accounts/<slot_id>/` 下，彼此完全隔离；
//! - 退出当前账号时仅清理当前槽位并切回游客态，其它已保存账号完好保留。

use crate::upstream::account::{Account, Profile};
use crate::upstream::device::{now_secs, DeviceStore, UserJar};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

pub const DEFAULT_ACCOUNT_ID: &str = "default";
pub const GUEST_ACCOUNT_ID: &str = "guest";
const INDEX_FILE: &str = "accounts.json";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AccountSlotMeta {
    pub id: String,
    #[serde(default)]
    pub uid: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub avatar: String,
    #[serde(default)]
    pub vip: bool,
    #[serde(default)]
    pub last_used_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountsIndex {
    #[serde(default = "default_active_id")]
    active_id: String,
    #[serde(default)]
    slots: Vec<AccountSlotMeta>,
}

fn default_active_id() -> String {
    DEFAULT_ACCOUNT_ID.to_string()
}

impl Default for AccountsIndex {
    fn default() -> Self {
        Self {
            active_id: default_active_id(),
            slots: Vec::new(),
        }
    }
}

struct VaultInner {
    index: AccountsIndex,
    loaded: HashMap<String, Arc<Account>>,
}

pub struct AccountVault {
    base_dir: PathBuf,
    http: Client,
    devices: Arc<DeviceStore>,
    inner: Mutex<VaultInner>,
}

fn is_valid_slot_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl AccountVault {
    pub fn new(base_dir: PathBuf, http: Client, devices: Arc<DeviceStore>) -> Arc<Self> {
        let _ = std::fs::create_dir_all(&base_dir);
        let index_path = base_dir.join(INDEX_FILE);
        let mut index: AccountsIndex = std::fs::read_to_string(&index_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        if !is_valid_slot_id(&index.active_id) {
            index.active_id = DEFAULT_ACCOUNT_ID.to_string();
        }
        index.slots.retain(|s| is_valid_slot_id(&s.id) && s.id != GUEST_ACCOUNT_ID);

        let vault = Arc::new(Self {
            base_dir,
            http,
            devices,
            inner: Mutex::new(VaultInner {
                index,
                loaded: HashMap::new(),
            }),
        });

        // 兼容老版本单账号用户：若根目录已有登录态但索引里还没有 default 槽位，自动补录
        {
            let mut g = vault.inner.lock().unwrap();
            let def_acct = vault.load_slot_locked(&mut g, DEFAULT_ACCOUNT_ID);
            let mut dirty = false;
            if def_acct.user.logged_in()
                && !g.index.slots.iter().any(|s| s.id == DEFAULT_ACCOUNT_ID)
            {
                g.index.slots.push(AccountSlotMeta {
                    id: DEFAULT_ACCOUNT_ID.to_string(),
                    last_used_at: now_secs(),
                    ..Default::default()
                });
                dirty = true;
            }
            // 启动时按 uid 自动合并去重（清理历史版本或并发登录残留的重复槽位）
            let mut uid_groups: HashMap<String, Vec<AccountSlotMeta>> = HashMap::new();
            for s in &g.index.slots {
                let u = s.uid.trim();
                if !u.is_empty() {
                    uid_groups.entry(u.to_string()).or_default().push(s.clone());
                }
            }
            for (_uid, mut group) in uid_groups {
                if group.len() <= 1 {
                    continue;
                }
                // 优先保留最新登录/使用且有效的槽位里的 Cookie，但目标 ID 优先保留 default 槽位
                group.sort_by_key(|a| std::cmp::Reverse(a.last_used_at));
                let freshest = group
                    .iter()
                    .find(|s| vault.load_slot_locked(&mut g, &s.id).user.logged_in())
                    .cloned()
                    .unwrap_or_else(|| group[0].clone());
                let keep_id = if group.iter().any(|s| s.id == DEFAULT_ACCOUNT_ID) {
                    DEFAULT_ACCOUNT_ID.to_string()
                } else {
                    freshest.id.clone()
                };
                if freshest.id != keep_id {
                    let cookies = vault.load_slot_locked(&mut g, &freshest.id).user.snapshot();
                    if !cookies.is_empty() {
                        vault.load_slot_locked(&mut g, &keep_id).user.set(cookies);
                    }
                }
                if let Some(kept) = g.index.slots.iter_mut().find(|s| s.id == keep_id) {
                    if !freshest.name.is_empty() {
                        kept.name = freshest.name.clone();
                    }
                    if !freshest.avatar.is_empty() {
                        kept.avatar = freshest.avatar.clone();
                    }
                    kept.vip = freshest.vip;
                    kept.last_used_at = kept.last_used_at.max(freshest.last_used_at);
                }
                for dup in &group {
                    if dup.id == keep_id {
                        continue;
                    }
                    if g.index.active_id == dup.id {
                        g.index.active_id = keep_id.clone();
                    }
                    let dup_acct = vault.load_slot_locked(&mut g, &dup.id);
                    dup_acct.user.clear();
                    dup_acct.clear_local_library();
                    g.index.slots.retain(|s| s.id != dup.id);
                    if dup.id != DEFAULT_ACCOUNT_ID {
                        g.loaded.remove(&dup.id);
                        let _ = std::fs::remove_dir_all(vault.slot_dir(&dup.id));
                    }
                    dirty = true;
                }
            }
            // 确保当前 active_id 对应的 Account 已就绪
            let active = g.index.active_id.clone();
            let _ = vault.load_slot_locked(&mut g, &active);
            if dirty {
                vault.save_index_locked(&g.index);
            }
        }
        vault
    }

    fn slot_dir(&self, id: &str) -> PathBuf {
        if id == DEFAULT_ACCOUNT_ID {
            self.base_dir.clone()
        } else {
            self.base_dir.join("accounts").join(id)
        }
    }

    fn load_slot_locked(&self, g: &mut VaultInner, id: &str) -> Arc<Account> {
        if let Some(existing) = g.loaded.get(id) {
            return existing.clone();
        }
        let dir = self.slot_dir(id);
        let _ = std::fs::create_dir_all(&dir);
        #[cfg(unix)]
        if id != DEFAULT_ACCOUNT_ID {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let user = Arc::new(UserJar::new(&dir));
        let acct = Account::new(&dir, self.http.clone(), self.devices.clone(), user);
        g.loaded.insert(id.to_string(), acct.clone());
        acct
    }

    fn save_index_locked(&self, index: &AccountsIndex) {
        let path = self.base_dir.join(INDEX_FILE);
        let tmp = self.base_dir.join(format!("{INDEX_FILE}.tmp"));
        if let Ok(text) = serde_json::to_string_pretty(index) {
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }

    pub fn active_id(&self) -> String {
        self.inner.lock().unwrap().index.active_id.clone()
    }

    pub fn slot_meta(&self, id: &str) -> Option<AccountSlotMeta> {
        let g = self.inner.lock().unwrap();
        g.index.slots.iter().find(|s| s.id == id).cloned()
    }

    pub fn active_account(&self) -> Arc<Account> {
        let mut g = self.inner.lock().unwrap();
        let active = g.index.active_id.clone();
        self.load_slot_locked(&mut g, &active)
    }

    pub fn active_pair(&self) -> (String, Arc<Account>) {
        let mut g = self.inner.lock().unwrap();
        let active = g.index.active_id.clone();
        let acct = self.load_slot_locked(&mut g, &active);
        (active, acct)
    }

    /// 按指定槽位 ID 获取 Account（供调用级 `accountId` 参数覆盖使用）。
    pub fn account_by_id(&self, id: &str) -> Option<Arc<Account>> {
        if !is_valid_slot_id(id) {
            return None;
        }
        let mut g = self.inner.lock().unwrap();
        if id == DEFAULT_ACCOUNT_ID
            || id == g.index.active_id
            || g.index.slots.iter().any(|s| s.id == id)
        {
            Some(self.load_slot_locked(&mut g, id))
        } else {
            None
        }
    }

    /// 同步账号资料到索引文件，并按 uid 自动合并去重；返回合并后的规范槽位 ID。
    pub fn sync_profile(&self, slot_id: &str, profile: &Profile) -> String {
        if slot_id == GUEST_ACCOUNT_ID || !is_valid_slot_id(slot_id) {
            return slot_id.to_string();
        }
        let mut g = self.inner.lock().unwrap();
        let acct = self.load_slot_locked(&mut g, slot_id);
        if !acct.user.logged_in() {
            return slot_id.to_string();
        }
        let now = now_secs();
        let uid = profile.uid.trim();

        // 若同一 uid 已存在于其他槽位，则把最新 Cookie 合并到原槽位并清理重复槽位
        let dup_targets: Vec<String> = if !uid.is_empty() {
            g.index
                .slots
                .iter()
                .filter(|s| s.id != slot_id && s.uid.trim() == uid)
                .map(|s| s.id.clone())
                .collect()
        } else {
            Vec::new()
        };

        if !dup_targets.is_empty() {
            // 优先保留 default 槽位，否则保留最早存在的同 uid 槽位
            let keep_id = if slot_id == DEFAULT_ACCOUNT_ID
                || dup_targets.iter().any(|id| id == DEFAULT_ACCOUNT_ID)
            {
                DEFAULT_ACCOUNT_ID.to_string()
            } else {
                dup_targets[0].clone()
            };

            let fresh_cookies = acct.user.snapshot();
            if keep_id != slot_id && !fresh_cookies.is_empty() {
                let kept_acct = self.load_slot_locked(&mut g, &keep_id);
                kept_acct.user.set(fresh_cookies);
            }

            if let Some(slot) = g.index.slots.iter_mut().find(|s| s.id == keep_id) {
                slot.uid = uid.to_string();
                if !profile.name.is_empty() {
                    slot.name = profile.name.clone();
                }
                if !profile.avatar.is_empty() {
                    slot.avatar = profile.avatar.clone();
                }
                slot.vip = profile.vip;
                slot.last_used_at = now;
            }

            let mut to_remove = dup_targets;
            if keep_id != slot_id {
                to_remove.push(slot_id.to_string());
            }
            for rem_id in to_remove {
                if rem_id == keep_id {
                    continue;
                }
                if g.index.active_id == rem_id {
                    g.index.active_id = keep_id.clone();
                }
                let rem_acct = self.load_slot_locked(&mut g, &rem_id);
                rem_acct.user.clear();
                rem_acct.clear_local_library();
                g.index.slots.retain(|s| s.id != rem_id);
                if rem_id != DEFAULT_ACCOUNT_ID {
                    g.loaded.remove(&rem_id);
                    let _ = std::fs::remove_dir_all(self.slot_dir(&rem_id));
                }
            }
            self.save_index_locked(&g.index);
            return keep_id;
        }

        if let Some(slot) = g.index.slots.iter_mut().find(|s| s.id == slot_id) {
            if !uid.is_empty() {
                slot.uid = uid.to_string();
            }
            if !profile.name.is_empty() {
                slot.name = profile.name.clone();
            }
            if !profile.avatar.is_empty() {
                slot.avatar = profile.avatar.clone();
            }
            slot.vip = profile.vip;
            slot.last_used_at = now;
        } else {
            g.index.slots.push(AccountSlotMeta {
                id: slot_id.to_string(),
                uid: uid.to_string(),
                name: profile.name.clone(),
                avatar: profile.avatar.clone(),
                vip: profile.vip,
                last_used_at: now,
            });
        }
        self.save_index_locked(&g.index);
        slot_id.to_string()
    }

    /// 登录成功后提交 Cookie：
    /// - `add_account == false`：写入当前槽位（若当前处于 guest 态，优先复用空的 default 槽位，否则新建槽位）；
    /// - `add_account == true`：不覆盖原活跃账号；若新登录 uid 已存在于某槽位则更新并切过去，否则分配新槽位并切换。
    pub fn commit_login(
        &self,
        add_account: bool,
        cookies: HashMap<String, String>,
        profile: Option<&Profile>,
    ) -> (String, Arc<Account>) {
        let mut g = self.inner.lock().unwrap();
        let now = now_secs();
        let uid = profile.map(|p| p.uid.as_str()).unwrap_or("").trim();

        // 1) 若已知 uid 且已在某槽位保存，直接复用该槽位避免重复账号
        let existing_uid_slot = if !uid.is_empty() {
            g.index
                .slots
                .iter()
                .find(|s| s.uid == uid)
                .map(|s| s.id.clone())
        } else {
            None
        };

        let target_id = if let Some(id) = existing_uid_slot {
            id
        } else if add_account {
            let active = g.index.active_id.clone();
            let active_logged = self.load_slot_locked(&mut g, &active).user.logged_in();
            if !active_logged && active != GUEST_ACCOUNT_ID {
                active
            } else {
                let def_logged = self
                    .load_slot_locked(&mut g, DEFAULT_ACCOUNT_ID)
                    .user
                    .logged_in();
                if !def_logged {
                    DEFAULT_ACCOUNT_ID.to_string()
                } else {
                    format!("acc_{}", &Uuid::new_v4().simple().to_string()[..8])
                }
            }
        } else {
            let active = g.index.active_id.clone();
            if active == GUEST_ACCOUNT_ID {
                let def_logged = self
                    .load_slot_locked(&mut g, DEFAULT_ACCOUNT_ID)
                    .user
                    .logged_in();
                if !def_logged {
                    DEFAULT_ACCOUNT_ID.to_string()
                } else {
                    format!("acc_{}", &Uuid::new_v4().simple().to_string()[..8])
                }
            } else {
                active
            }
        };

        let acct = self.load_slot_locked(&mut g, &target_id);
        acct.user.set(cookies);
        g.index.active_id = target_id.clone();

        if let Some(slot) = g.index.slots.iter_mut().find(|s| s.id == target_id) {
            if let Some(p) = profile {
                if !p.uid.is_empty() {
                    slot.uid = p.uid.clone();
                }
                if !p.name.is_empty() {
                    slot.name = p.name.clone();
                }
                if !p.avatar.is_empty() {
                    slot.avatar = p.avatar.clone();
                }
                slot.vip = p.vip;
            }
            slot.last_used_at = now;
        } else {
            g.index.slots.push(AccountSlotMeta {
                id: target_id.clone(),
                uid: profile.map(|p| p.uid.clone()).unwrap_or_default(),
                name: profile.map(|p| p.name.clone()).unwrap_or_default(),
                avatar: profile.map(|p| p.avatar.clone()).unwrap_or_default(),
                vip: profile.map(|p| p.vip).unwrap_or(false),
                last_used_at: now,
            });
        }
        self.save_index_locked(&g.index);
        (target_id, acct)
    }

    /// 切换到指定已保存账号槽位，或切到 `guest` 游客槽位（保留所有已保存账号与登录态）。
    pub fn switch_to(&self, account_id: &str) -> Result<(String, Arc<Account>), String> {
        let id = account_id.trim();
        if !is_valid_slot_id(id) {
            return Err("账号标识无效".to_string());
        }
        let mut g = self.inner.lock().unwrap();
        if id == GUEST_ACCOUNT_ID {
            let acct = self.load_slot_locked(&mut g, GUEST_ACCOUNT_ID);
            g.index.active_id = GUEST_ACCOUNT_ID.to_string();
            self.save_index_locked(&g.index);
            return Ok((GUEST_ACCOUNT_ID.to_string(), acct));
        }
        let exists = g.index.slots.iter().any(|s| s.id == id);
        if !exists {
            return Err("目标账号不存在或已移除".to_string());
        }
        let acct = self.load_slot_locked(&mut g, id);
        if !acct.user.logged_in() {
            return Err("目标账号登录态已失效，请重新登录".to_string());
        }
        g.index.active_id = id.to_string();
        let now = now_secs();
        if let Some(slot) = g.index.slots.iter_mut().find(|s| s.id == id) {
            slot.last_used_at = now;
        }
        self.save_index_locked(&g.index);
        Ok((id.to_string(), acct))
    }

    /// 完成当前账号退出后的索引清理：保留其它已保存账号，当前切回游客态。
    pub fn finish_logout_slot(&self, slot_id: &str) {
        let mut g = self.inner.lock().unwrap();
        g.index.slots.retain(|s| s.id != slot_id);
        if slot_id != DEFAULT_ACCOUNT_ID && slot_id != GUEST_ACCOUNT_ID {
            g.loaded.remove(slot_id);
            let dir = self.slot_dir(slot_id);
            let _ = std::fs::remove_dir_all(&dir);
        }
        if g.index.active_id == slot_id {
            g.index.active_id = GUEST_ACCOUNT_ID.to_string();
        }
        self.save_index_locked(&g.index);
    }

    /// 移除指定已保存账号槽位（若移除的是当前活跃账号，切回游客态）。
    pub fn remove_slot(&self, account_id: &str) -> Result<(String, Arc<Account>), String> {
        let id = account_id.trim();
        if !is_valid_slot_id(id) || id == GUEST_ACCOUNT_ID {
            return Err("账号标识无效".to_string());
        }
        let mut g = self.inner.lock().unwrap();
        let acct = self.load_slot_locked(&mut g, id);
        acct.user.clear();
        acct.clear_local_library();
        g.index.slots.retain(|s| s.id != id);
        if id != DEFAULT_ACCOUNT_ID {
            g.loaded.remove(id);
            let dir = self.slot_dir(id);
            let _ = std::fs::remove_dir_all(&dir);
        }
        if g.index.active_id == id {
            g.index.active_id = GUEST_ACCOUNT_ID.to_string();
        }
        self.save_index_locked(&g.index);
        let active = g.index.active_id.clone();
        let active_acct = self.load_slot_locked(&mut g, &active);
        Ok((active, active_acct))
    }

    /// 返回全部有效已登录账号列表及当前活跃账号 ID。
    pub fn list_json(&self) -> Value {
        let mut g = self.inner.lock().unwrap();
        let active = g.index.active_id.clone();
        let mut items = Vec::new();
        let slots_snapshot = g.index.slots.clone();
        for s in slots_snapshot {
            let acct = self.load_slot_locked(&mut g, &s.id);
            if !acct.user.logged_in() {
                continue;
            }
            items.push(json!({
                "id": s.id,
                "uid": s.uid,
                "name": if s.name.is_empty() { "红果用户".to_string() } else { s.name },
                "avatar": s.avatar,
                "vip": s.vip,
                "loggedIn": true,
                "daysLeft": acct.user.days_left(),
                "active": s.id == active,
                "lastUsedAt": s.last_used_at,
            }));
        }
        items.sort_by(|a, b| {
            let a_act = a["active"].as_bool().unwrap_or(false);
            let b_act = b["active"].as_bool().unwrap_or(false);
            b_act.cmp(&a_act).then_with(|| {
                b["lastUsedAt"]
                    .as_i64()
                    .unwrap_or(0)
                    .cmp(&a["lastUsedAt"].as_i64().unwrap_or(0))
            })
        });
        let active_logged = self.load_slot_locked(&mut g, &active).user.logged_in();
        json!({
            "activeId": if active_logged { active } else { String::new() },
            "accounts": items,
        })
    }

    #[cfg(test)]
    pub fn base_dir(&self) -> &std::path::Path {
        &self.base_dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upstream::device::build_http_client;

    fn temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "lvguo_vault_test_{tag}_{}",
            Uuid::new_v4().simple()
        ));
        let _ = std::fs::create_dir_all(&p);
        p
    }

    fn fake_cookies(val: &str) -> HashMap<String, String> {
        let mut m = HashMap::new();
        m.insert("sessionid".to_string(), val.to_string());
        m
    }

    fn fake_profile(uid: &str, name: &str) -> Profile {
        Profile {
            uid: uid.to_string(),
            name: name.to_string(),
            avatar: format!("https://example.com/{uid}.png"),
            ..Default::default()
        }
    }

    #[test]
    fn single_account_legacy_migration_and_multi_switch() {
        let dir = temp_dir("multi");
        let http = build_http_client(10);
        let devices = Arc::new(DeviceStore::new(&dir, http.clone()));

        // 模拟老版本根目录已有 session.json
        let legacy_jar = UserJar::new(&dir);
        legacy_jar.set(fake_cookies("cookie_a"));

        let vault = AccountVault::new(dir.clone(), http.clone(), devices.clone());
        assert_eq!(vault.active_id(), DEFAULT_ACCOUNT_ID);
        assert!(vault.active_account().user.logged_in());

        // 同步 A 的资料
        let pa = fake_profile("1001", "账号A");
        vault.sync_profile(DEFAULT_ACCOUNT_ID, &pa);

        // 添加第二个账号 B（不覆盖 A）
        let pb = fake_profile("1002", "账号B");
        let (id_b, acct_b) = vault.commit_login(true, fake_cookies("cookie_b"), Some(&pb));
        assert_ne!(id_b, DEFAULT_ACCOUNT_ID);
        assert_eq!(vault.active_id(), id_b);
        assert!(acct_b.user.cookie_string().contains("cookie_b"));

        // 列表应包含 A 和 B，且 B 为 active
        let list = vault.list_json();
        assert_eq!(list["activeId"].as_str(), Some(id_b.as_str()));
        assert_eq!(list["accounts"].as_array().unwrap().len(), 2);

        // 切回 A，Cookie 应完全隔离
        let (switched_id, acct_a) = vault.switch_to(DEFAULT_ACCOUNT_ID).unwrap();
        assert_eq!(switched_id, DEFAULT_ACCOUNT_ID);
        assert!(acct_a.user.cookie_string().contains("cookie_a"));

        // 重复添加已存在的 uid 1002，应复用原槽位而不是新建第三个
        let (dedup_id, _) = vault.commit_login(true, fake_cookies("cookie_b_new"), Some(&pb));
        assert_eq!(dedup_id, id_b);
        assert_eq!(vault.list_json()["accounts"].as_array().unwrap().len(), 2);

        // 退出当前账号 B：应切回游客态，但账号 A 完好保留
        acct_b.user.clear();
        vault.finish_logout_slot(&id_b);
        assert!(!vault.active_account().user.logged_in());
        let after = vault.list_json();
        assert_eq!(after["activeId"].as_str(), Some(""));
        assert_eq!(after["accounts"].as_array().unwrap().len(), 1);
        assert_eq!(after["accounts"][0]["uid"].as_str(), Some("1001"));

        // 重启后重新加载 Vault，A 依然可一键切回
        let vault2 = AccountVault::new(dir.clone(), http, devices);
        assert_eq!(vault2.list_json()["accounts"].as_array().unwrap().len(), 1);
        let (_, restored_a) = vault2.switch_to(DEFAULT_ACCOUNT_ID).unwrap();
        assert!(restored_a.user.cookie_string().contains("cookie_a"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn logout_default_account_does_not_resurrect_after_restart() {
        // 回归：clear() 曾只删 session.json、漏删双写的 session.json.bak，
        // 冷启动从备份复活已退出的 default 账号（3.3.36）。
        let dir = temp_dir("logout_default");
        let http = build_http_client(10);
        let devices = Arc::new(DeviceStore::new(&dir, http.clone()));
        let jar = UserJar::new(&dir);
        jar.set(fake_cookies("cookie_a"));
        assert!(dir.join("session.json").exists());
        assert!(dir.join("session.json.bak").exists());

        let vault = AccountVault::new(dir.clone(), http.clone(), devices.clone());
        assert!(vault.active_account().user.logged_in());
        vault.active_account().user.clear();
        vault.finish_logout_slot(DEFAULT_ACCOUNT_ID);
        assert!(!dir.join("session.json").exists());
        assert!(!dir.join("session.json.bak").exists());
        // 在途请求的 Set-Cookie 不得把登录态写回
        assert!(!vault
            .active_account()
            .user
            .absorb(&["sessionid=cookie_a".to_string()]));
        assert!(!vault.active_account().user.logged_in());

        // 模拟杀进程冷启动：仍是游客，账号列表为空
        let vault2 = AccountVault::new(dir.clone(), http, devices);
        assert!(!vault2.active_account().user.logged_in());
        assert_eq!(vault2.list_json()["accounts"].as_array().unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn logout_default_does_not_restore_session_from_backup_on_restart() {
        let dir = temp_dir("logout_backup");
        let http = build_http_client(10);
        let devices = Arc::new(DeviceStore::new(&dir, http.clone()));
        let vault = AccountVault::new(dir.clone(), http.clone(), devices.clone());
        let (id, acct) = vault.commit_login(
            false,
            fake_cookies("cookie_a"),
            Some(&fake_profile("4001", "账号A")),
        );
        assert_eq!(id, DEFAULT_ACCOUNT_ID);
        assert!(acct.user.logged_in());
        assert!(dir.join("session.json").exists());
        assert!(dir.join("session.json.bak").exists());

        // 模拟 Core logout：清登录态、清本地库、移除槽位
        vault.active_account().user.clear();
        vault.active_account().clear_local_library();
        vault.finish_logout_slot(DEFAULT_ACCOUNT_ID);
        assert!(!vault.active_account().user.logged_in());
        assert!(!dir.join("session.json").exists());
        assert!(!dir.join("session.json.bak").exists());

        // 模拟冷启动/覆盖安装后重新加载同目录：不能从 .bak 恢复 default 账号
        let restarted = AccountVault::new(dir.clone(), http, devices);
        assert!(!restarted.active_account().user.logged_in());
        assert_eq!(restarted.list_json()["accounts"].as_array().unwrap().len(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dedups_same_uid_when_profile_synced_after_commit_login() {
        let dir = temp_dir("dedup_after_sync");
        let http = build_http_client(10);
        let devices = Arc::new(DeviceStore::new(&dir, http.clone()));
        let vault = AccountVault::new(dir.clone(), http.clone(), devices.clone());

        // 首次扫码登录（commit_login 时 profile=None，随后 sync_profile）
        let (id1, _) = vault.commit_login(false, fake_cookies("cookie_v1"), None);
        let p1 = fake_profile("88888", "同一账号");
        let canon1 = vault.sync_profile(&id1, &p1);
        assert_eq!(canon1, DEFAULT_ACCOUNT_ID);
        assert_eq!(vault.list_json()["accounts"].as_array().unwrap().len(), 1);

        // 点「添加账号」再次扫同一个红果账号（commit_login(true, ..., None) -> 随后 sync_profile）
        let (id2, _) = vault.commit_login(true, fake_cookies("cookie_v2"), None);
        assert_ne!(id2, DEFAULT_ACCOUNT_ID);
        let canon2 = vault.sync_profile(&id2, &p1);

        // 应自动合并回 default 槽位，更新为最新 Cookie，且总账号数仍为 1
        assert_eq!(canon2, DEFAULT_ACCOUNT_ID);
        assert_eq!(vault.active_id(), DEFAULT_ACCOUNT_ID);
        assert!(vault
            .active_account()
            .user
            .cookie_string()
            .contains("cookie_v2"));
        let list = vault.list_json();
        assert_eq!(list["accounts"].as_array().unwrap().len(), 1);
        assert_eq!(list["accounts"][0]["id"].as_str(), Some(DEFAULT_ACCOUNT_ID));
        // 临时生成的重复槽位目录应已被清理
        assert!(!dir.join("accounts").join(&id2).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn switch_to_guest_preserves_saved_accounts_and_can_switch_back() {
        let dir = temp_dir("guest");
        let http = build_http_client(10);
        let devices = Arc::new(DeviceStore::new(&dir, http.clone()));
        let vault = AccountVault::new(dir.clone(), http.clone(), devices.clone());
        let (id_a, _) = vault.commit_login(false, fake_cookies("cookie_a"), Some(&fake_profile("2001", "账号A")));
        let (id_b, _) = vault.commit_login(true, fake_cookies("cookie_b"), Some(&fake_profile("2002", "账号B")));
        assert_ne!(id_a, id_b);

        // 切到游客：保留已保存账号与 Cookie，仅切换到独立的 guest 槽位
        let (guest_id, guest) = vault.switch_to(GUEST_ACCOUNT_ID).unwrap();
        assert_eq!(guest_id, GUEST_ACCOUNT_ID);
        assert!(!guest.user.logged_in());
        assert_eq!(vault.active_id(), GUEST_ACCOUNT_ID);
        let list = vault.list_json();
        assert_eq!(list["accounts"].as_array().unwrap().len(), 2);
        assert!(list["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| !a["active"].as_bool().unwrap_or(true)));

        // 重启后仍停留在游客态，已保存账号完好
        let vault2 = AccountVault::new(dir.clone(), http.clone(), devices.clone());
        assert_eq!(vault2.active_id(), GUEST_ACCOUNT_ID);
        assert_eq!(vault2.list_json()["accounts"].as_array().unwrap().len(), 2);

        // 切回两个已保存账号都正常，Cookie 未丢失
        let (_, a) = vault.switch_to(id_a.as_str()).unwrap();
        assert!(a.user.cookie_string().contains("cookie_a"));
        let (_, b) = vault.switch_to(id_b.as_str()).unwrap();
        assert!(b.user.cookie_string().contains("cookie_b"));
        assert_eq!(vault.list_json()["accounts"].as_array().unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn logout_default_returns_to_guest_and_keeps_guest_data() {
        let dir = temp_dir("guest_logout");
        let http = build_http_client(10);
        let devices = Arc::new(DeviceStore::new(&dir, http.clone()));
        let vault = AccountVault::new(dir.clone(), http.clone(), devices);
        let (id_default, _) = vault.commit_login(false, fake_cookies("cookie_a"), Some(&fake_profile("3001", "账号A")));
        assert_eq!(id_default, DEFAULT_ACCOUNT_ID);
        let (id_b, _) = vault.commit_login(true, fake_cookies("cookie_b"), Some(&fake_profile("3002", "账号B")));

        // 游客本地数据落在独立 guest 目录
        vault.switch_to(GUEST_ACCOUNT_ID).unwrap();
        let guest_marker = dir.join("accounts").join(GUEST_ACCOUNT_ID).join("guest-keep.txt");
        std::fs::write(&guest_marker, b"keep").unwrap();

        // 切回 default 并模拟退出（清登录态/本地库 → finish_logout_slot）
        vault.switch_to(DEFAULT_ACCOUNT_ID).unwrap();
        vault.active_account().user.clear();
        vault.active_account().clear_local_library();
        vault.finish_logout_slot(DEFAULT_ACCOUNT_ID);

        // 退出后应落回真正游客槽位，游客数据目录与其他账号保留
        assert_eq!(vault.active_id(), GUEST_ACCOUNT_ID);
        assert!(!vault.active_account().user.logged_in());
        assert!(guest_marker.exists());
        let list = vault.list_json();
        assert_eq!(list["accounts"].as_array().unwrap().len(), 1);
        assert_eq!(list["accounts"][0]["id"].as_str(), Some(id_b.as_str()));
        let (_, b) = vault.switch_to(&id_b).unwrap();
        assert!(b.user.cookie_string().contains("cookie_b"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
