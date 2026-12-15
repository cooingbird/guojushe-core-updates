//! 插槽式单文件 Core 自更新模块。
//!
//! 设计原则：
//! 1. **只更新单个 core 动态库文件**：下载校验仅针对当前平台对应的唯一 `.so` / `.dll` / `.dylib`，
//!    不下载也不生成任何外置配置文件（例如 JSON 策略或 DEX 模块）。
//! 2. **插槽式渠道切换**：通过 `UpdateProvider` 抽象提供三档策略：
//!    - `default`：接入官方更新服务；
//!    - `custom`：接入任意符合 `sdk/UPDATE_SPEC.md` 规范的自建更新清单 URL；
//!    - `disabled`：完全关闭更新检查，不发起任何外部请求，纯离线独立运行。
//! 3. **安全落地校验**：SHA-256 校验 + 二进制魔数校验（ELF / PE / Mach-O）+ 原子替换，
//!    防止残包或错误架构包破坏启动。

use crate::config::{
    core_library_filename, current_target_id, UpdateChannelMode, CORE_ABI_VERSION, CORE_VERSION,
    DEFAULT_APP_UPDATE_URL, OWN_CORE_MANIFEST_URL,
};
use crate::upstream::device::now_secs;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 热更目录名（位于 data_dir 下，仅存放单个最新 core 二进制文件与瞬态加载保护标记）。
pub const CORE_HOT_DIR: &str = "core_hot";

/// GitHub 下载三源（加速优先）：GH-Proxy 镜像 → GHFast 镜像 → GitHub 官方直连。
/// 清单与 .so 下载都按此顺序自动尝试，失败/超时自动切下一源；
/// 非 GitHub 地址不套镜像，只直连。
pub fn github_download_candidates(url: &str) -> Vec<(String, String)> {
    let u = url.trim();
    if u.contains("github.com") || u.contains("githubusercontent.com") {
        vec![
            ("GH-Proxy 镜像".into(), format!("https://gh-proxy.com/{u}")),
            ("GHFast 镜像".into(), format!("https://ghfast.top/{u}")),
            ("GitHub 官方".into(), u.to_string()),
        ]
    } else {
        vec![("直连".into(), u.to_string())]
    }
}

/// 不兼容核心黑名单文件名（位于 core_hot 下，每行 `版本 sha256`）。
const REJECTED_CORES_FILE: &str = "rejected_cores.txt";

/// 宿主 UI 依赖的必需 action：热更新 Core 缺一即不兼容，下载后、落盘前拦截，
/// 绝不先报「已更新」再在重启时被能力探针拒绝（那会形成下载-弹窗-拒绝死循环）。
/// 与宿主 CoreBridge.REQUIRED_ACTIONS + core.capabilities 保持一致。
pub const REQUIRED_ACTIONS: &[&str] = &[
    "accounts.list", "accounts.remove", "accounts.switch", "book.info", "calendar.list",
    "category.list", "category.options", "comments", "core.capabilities", "core.update.check",
    "core.update.status", "creator.works", "danmaku", "detail", "favorite.set",
    "favorites.list", "foryou", "history.delete", "history.list", "home", "login.phone.login",
    "login.phone.send", "login.phone.verify", "login.qr.poll", "login.qr.start", "logout",
    "me", "play", "progress.report", "rank", "related.works", "reservation.set",
    "reservations.list", "search", "seasons", "suggest",
];

/// 在动态库字节中找必需 action 字符串（只读扫描，不加载执行不可信 .so）。
/// 返回缺失的 action 列表；为空表示兼容。
pub fn missing_required_actions(bytes: &[u8]) -> Vec<&'static str> {
    REQUIRED_ACTIONS
        .iter()
        .copied()
        .filter(|a| !contains_subslice(bytes, a.as_bytes()))
        .collect()
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack.len() >= needle.len()
        && haystack.windows(needle.len()).any(|w| w == needle)
}

/// 清单声明的 action 表缺必需项时返回缺失列表；未声明（空表）返回 None，走下载后扫描。
fn manifest_missing_actions(manifest: &CoreManifest) -> Option<Vec<&'static str>> {
    let declared: Vec<&str> = manifest
        .actions
        .iter()
        .chain(manifest.capabilities.iter())
        .map(|s| s.as_str())
        .collect();
    if declared.is_empty() {
        return None;
    }
    Some(
        REQUIRED_ACTIONS
            .iter()
            .copied()
            .filter(|a| !declared.contains(a))
            .collect(),
    )
}

/// Windows 上正在运行的 DLL 无法被覆盖，热更新先落到 *.next.*，由宿主下次启动前替换。
fn staged_next_path(hot: &Path) -> PathBuf {
    let stem = hot.file_stem().and_then(|s| s.to_str()).unwrap_or("lvguo_core");
    let ext = hot.extension().and_then(|s| s.to_str()).unwrap_or("");
    let name = if ext.is_empty() {
        format!("{stem}.next")
    } else {
        format!("{stem}.next.{ext}")
    };
    hot.with_file_name(name)
}

/// 单个平台的 Core 产物描述。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreArtifactInfo {
    #[serde(default)]
    pub filename: String,
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
}

/// 公开更新清单结构（官方接口与第三方自建更新源共用同一协议）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreManifest {
    #[serde(default = "default_schema")]
    pub schema: i32,
    #[serde(default = "default_abi")]
    pub abi_version: u32,
    pub version: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub published_at: String,
    #[serde(default)]
    pub update: Option<bool>,
    #[serde(default)]
    pub artifact: Option<CoreArtifactInfo>,
    #[serde(default)]
    pub artifacts: HashMap<String, CoreArtifactInfo>,
    /// 清单可选声明的 action 能力表；声明了就先按表校验，不兼容不下载。
    #[serde(default)]
    pub actions: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

fn default_schema() -> i32 {
    1
}
fn default_abi() -> u32 {
    CORE_ABI_VERSION
}

/// 热更新运行状态快照（供各端设置页读取展示）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreUpdateStatus {
    pub mode: UpdateChannelMode,
    pub custom_url: String,
    pub default_url: String,
    pub effective_url: String,
    pub current_version: String,
    pub abi_version: u32,
    pub target: String,
    pub filename: String,
    pub hot_path: String,
    pub staged_exists: bool,
    pub staged_version: String,
    pub latest_version: String,
    pub latest_notes: String,
    pub update_available: bool,
    pub restart_required: bool,
    pub last_check_at: i64,
    pub last_error: String,
    /// 已被判定不兼容并忽略的远端核心版本（缺必需 action），为空表示无。
    pub incompatible_version: String,
    pub incompatible_ignored: bool,
}

/// 客户端软件更新检查结果（供 Web/PC 及自定义宿主检查软件本身升级）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppUpdateCheckResult {
    pub ok: bool,
    pub disabled: bool,
    pub has_update: bool,
    pub current_version: String,
    pub latest_version: String,
    pub notes: String,
    pub release_url: String,
    pub download_url: String,
    pub asset_name: String,
    pub asset_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChannelPrefs {
    mode: UpdateChannelMode,
    #[serde(default)]
    custom_url: String,
}

impl Default for ChannelPrefs {
    fn default() -> Self {
        Self {
            mode: UpdateChannelMode::Default,
            custom_url: String::new(),
        }
    }
}

/// 更新源插槽抽象：任何自定义更新器只需实现该接口即可替换默认更新源。
pub trait UpdateProvider: Send + Sync {
    fn mode(&self) -> UpdateChannelMode;
    fn effective_url(&self) -> String;
    fn fetch_manifest<'a>(
        &'a self,
        http: &'a Client,
        target: &'a str,
        current_version: &'a str,
        abi_version: u32,
    ) -> Pin<Box<dyn Future<Output = Result<Option<CoreManifest>, String>> + Send + 'a>>;
}

/// 标准 HTTP 清单更新源（服务于官方源与自建 JSON 源）。
pub struct HttpManifestProvider {
    mode: UpdateChannelMode,
    base_url: String,
}

impl HttpManifestProvider {
    pub fn new(mode: UpdateChannelMode, base_url: String) -> Self {
        Self { mode, base_url }
    }
}

impl UpdateProvider for HttpManifestProvider {
    fn mode(&self) -> UpdateChannelMode {
        self.mode
    }

    fn effective_url(&self) -> String {
        self.base_url.clone()
    }

    fn fetch_manifest<'a>(
        &'a self,
        http: &'a Client,
        target: &'a str,
        current_version: &'a str,
        abi_version: u32,
    ) -> Pin<Box<dyn Future<Output = Result<Option<CoreManifest>, String>> + Send + 'a>> {
        Box::pin(async move {
            let trimmed = self.base_url.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let sep = if trimmed.contains('?') { '&' } else { '?' };
            let url = format!(
                "{trimmed}{sep}target={}&version={}&abiVersion={abi_version}",
                url::form_urlencoded::byte_serialize(target.as_bytes()).collect::<String>(),
                url::form_urlencoded::byte_serialize(current_version.as_bytes()).collect::<String>(),
            );
            // 三源自动切换：GH-Proxy → GHFast → GitHub 官方，单源 12 秒超时。
            let mut last_err = String::new();
            for (source, cand) in github_download_candidates(&url) {
                let attempt = async {
                    let resp = http
                        .get(&cand)
                        .timeout(Duration::from_secs(12))
                        .send()
                        .await
                        .map_err(|e| format!("检查更新失败: {e}"))?;
                    if !resp.status().is_success() {
                        return Err(format!("更新服务返回异常状态: HTTP {}", resp.status()));
                    }
                    let bytes = resp
                        .bytes()
                        .await
                        .map_err(|e| format!("读取更新清单失败: {e}"))?;
                    if bytes.len() > 256 * 1024 {
                        return Err("更新清单体积超出限制".into());
                    }
                    serde_json::from_slice::<CoreManifest>(&bytes)
                        .map_err(|e| format!("解析更新清单失败: {e}"))
                }
                .await;
                match attempt {
                    Ok(manifest) => return Ok(Some(manifest)),
                    Err(e) => last_err = format!("{source}: {e}"),
                }
            }
            Err(last_err)
        })
    }
}

/// 离线独立模式插槽：不发起任何网络更新请求。
pub struct DisabledUpdateProvider;

impl UpdateProvider for DisabledUpdateProvider {
    fn mode(&self) -> UpdateChannelMode {
        UpdateChannelMode::Disabled
    }

    fn effective_url(&self) -> String {
        String::new()
    }

    fn fetch_manifest<'a>(
        &'a self,
        _http: &'a Client,
        _target: &'a str,
        _current_version: &'a str,
        _abi_version: u32,
    ) -> Pin<Box<dyn Future<Output = Result<Option<CoreManifest>, String>> + Send + 'a>> {
        Box::pin(async { Ok(None) })
    }
}

struct UpdaterState {
    prefs: ChannelPrefs,
    latest_version: String,
    latest_notes: String,
    staged_version: String,
    restart_required: bool,
    last_check_at: i64,
    last_error: String,
    incompatible_version: String,
}

/// Core 单文件自更新管理器。
pub struct CoreUpdater {
    data_dir: PathBuf,
    http: Client,
    prefs_path: PathBuf,
    state: Mutex<UpdaterState>,
    check_lock: tokio::sync::Mutex<()>,
}

impl CoreUpdater {
    /// 创建更新管理器；若初始化参数显式指定了更新模式，则优先生效。
    pub fn new(
        data_dir: &Path,
        http: Client,
        init_mode: Option<UpdateChannelMode>,
        init_custom_url: &str,
    ) -> Arc<Self> {
        let prefs_path = data_dir.join("core_channel.json");
        let mut prefs = std::fs::read_to_string(&prefs_path)
            .ok()
            .and_then(|s| serde_json::from_str::<ChannelPrefs>(&s).ok())
            .unwrap_or_default();
        if let Some(m) = init_mode {
            prefs.mode = m;
        }
        if !init_custom_url.trim().is_empty() {
            prefs.custom_url = init_custom_url.trim().to_string();
        }
        let updater = Arc::new(Self {
            data_dir: data_dir.to_path_buf(),
            http,
            prefs_path,
            state: Mutex::new(UpdaterState {
                prefs,
                latest_version: String::new(),
                latest_notes: String::new(),
                staged_version: String::new(),
                restart_required: false,
                last_check_at: 0,
                last_error: String::new(),
                incompatible_version: String::new(),
            }),
            check_lock: tokio::sync::Mutex::new(()),
        });
        // 升级后清掉存量待生效的不兼容热更包（如缺 calendar.list 的上游核心），
        // 并记入黑名单，避免再下载、再弹窗、再被拒的循环。
        updater.cleanup_pending_incompatible();
        updater
    }

    fn rejected_cores_path(&self) -> PathBuf {
        self.data_dir.join(CORE_HOT_DIR).join(REJECTED_CORES_FILE)
    }

    /// 黑名单记录：(版本, sha256)，sha 可为空（只按版本拉黑）。
    fn rejected_cores(&self) -> Vec<(String, String)> {
        std::fs::read_to_string(self.rejected_cores_path())
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let mut it = l.split_whitespace();
                let v = it.next()?.trim().to_string();
                if v.is_empty() {
                    return None;
                }
                Some((v, it.next().unwrap_or("").trim().to_ascii_lowercase()))
            })
            .collect()
    }

    fn is_rejected(&self, version: &str, sha256: &str) -> bool {
        let sha = sha256.trim().to_ascii_lowercase();
        self.rejected_cores().iter().any(|(v, s)| {
            v == version && (s.is_empty() || sha.is_empty() || *s == sha)
        })
    }

    fn record_rejected(&self, version: &str, sha256: &str) {
        if version.trim().is_empty() || self.is_rejected(version, sha256) {
            return;
        }
        let path = self.rejected_cores_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut text = std::fs::read_to_string(&path).unwrap_or_default();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("{} {}\n", version.trim(), sha256.trim().to_ascii_lowercase()));
        let _ = std::fs::write(&path, text);
    }

    /// 标记某远端版本不兼容：记黑名单 + 状态供宿主如实展示，不报错误、不需重启。
    fn mark_incompatible(&self, version: &str, sha256: &str) {
        self.record_rejected(version, sha256);
        let mut st = self.state.lock().unwrap();
        st.incompatible_version = version.to_string();
        st.staged_version.clear();
        st.restart_required = false;
        st.last_error.clear();
    }

    /// 清理已下载待生效但缺必需 action 的热更包（只读扫描，不加载它）。
    fn cleanup_pending_incompatible(&self) {
        let hot = self.hot_library_path();
        let Ok(bytes) = std::fs::read(&hot) else { return };
        if bytes.len() < 4096 || missing_required_actions(&bytes).is_empty() {
            return;
        }
        let version = std::fs::read_to_string(hot.with_file_name("version.txt"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let sha = hex::encode(Sha256::digest(&bytes));
        let _ = std::fs::remove_file(&hot);
        let _ = std::fs::remove_file(hot.with_file_name("version.txt"));
        let _ = std::fs::remove_file(hot.with_file_name(".attempt"));
        if !version.is_empty() {
            self.mark_incompatible(&version, &sha);
        }
    }

    /// 构造当前生效的更新源插槽实现。
    pub fn active_provider(&self) -> Box<dyn UpdateProvider> {
        let prefs = self.state.lock().unwrap_or_else(|e| e.into_inner()).prefs.clone();
        match prefs.mode {
            // 果剧社热更新只走自有 manifest；地址未填时不联网检查，
            // 绝不回退上游源（上游核心缺自有 action 会下载-拒绝循环）。
            UpdateChannelMode::Default => {
                if valid_update_url(OWN_CORE_MANIFEST_URL) {
                    Box::new(HttpManifestProvider::new(
                        UpdateChannelMode::Default,
                        OWN_CORE_MANIFEST_URL.to_string(),
                    ))
                } else {
                    Box::new(DisabledUpdateProvider)
                }
            }
            UpdateChannelMode::Custom => {
                if valid_update_url(&prefs.custom_url) {
                    Box::new(HttpManifestProvider::new(
                        UpdateChannelMode::Custom,
                        prefs.custom_url,
                    ))
                } else {
                    Box::new(DisabledUpdateProvider)
                }
            }
            UpdateChannelMode::Disabled => Box::new(DisabledUpdateProvider),
        }
    }

    /// 单文件热更新目标落盘路径（`<data_dir>/core_hot/<core_filename>`）。
    pub fn hot_library_path(&self) -> PathBuf {
        self.data_dir
            .join(CORE_HOT_DIR)
            .join(core_library_filename())
    }

    pub fn current_mode(&self) -> UpdateChannelMode {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .prefs
            .mode
    }

    /// 仅更新已保存的 custom_url（不改变当前更新渠道模式），用于离线模式下同步自建地址。
    pub fn set_custom_url_keep_mode(&self, custom_url: &str) -> Result<(), String> {
        let u = custom_url.trim().to_string();
        if !u.is_empty() && !valid_update_url(&u) {
            return Err("自建更新地址必须为合法的公网 http/https URL".into());
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.prefs.custom_url = u;
        st.last_error.clear();
        let serialized = serde_json::to_string_pretty(&st.prefs).map_err(|e| e.to_string())?;
        let tmp = self.prefs_path.with_extension("tmp");
        std::fs::write(&tmp, serialized).map_err(|e| e.to_string())?;
        let _ = std::fs::rename(&tmp, &self.prefs_path);
        Ok(())
    }

    /// 切换更新渠道模式与自建更新 URL，并持久化渠道偏好。
    pub fn set_channel(
        &self,
        mode: UpdateChannelMode,
        custom_url: Option<&str>,
    ) -> Result<CoreUpdateStatus, String> {
        let clean_url = custom_url.map(|s| s.trim().to_string());
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if mode == UpdateChannelMode::Custom {
                let effective = match clean_url.as_deref() {
                    Some(u) => u,
                    None => st.prefs.custom_url.trim(),
                };
                // 允许旧 PC 宿主先以空 URL 切换到 Custom 模式展开输入框；非空时仍严格校验公网 URL
                if !effective.is_empty() && !valid_update_url(effective) {
                    return Err("自建更新地址必须为合法的公网 http/https URL".into());
                }
            } else if let Some(u) = clean_url.as_deref() {
                if !u.is_empty() && !valid_update_url(u) {
                    return Err("自建更新地址必须为合法的公网 http/https URL".into());
                }
            }
            st.prefs.mode = mode;
            if let Some(u) = clean_url {
                st.prefs.custom_url = u;
            }
            st.last_error.clear();
            let serialized = serde_json::to_string_pretty(&st.prefs).map_err(|e| e.to_string())?;
            let tmp = self.prefs_path.with_extension("tmp");
            std::fs::write(&tmp, serialized).map_err(|e| e.to_string())?;
            let _ = std::fs::rename(&tmp, &self.prefs_path);
        }
        Ok(self.status())
    }

    /// 清理已下载的热更 core 文件，下次启动自动回到宿主内置基线库。
    pub fn rollback_hot_core(&self) -> CoreUpdateStatus {
        let hot = self.hot_library_path();
        let _ = std::fs::remove_file(&hot);
        let _ = std::fs::remove_file(hot.with_extension("attempt"));
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.staged_version.clear();
            st.restart_required = false;
            st.last_error.clear();
        }
        self.status()
    }

    /// 在后台启动一次性自检（不阻塞宿主启动首帧）。
    pub fn start_background(self: &Arc<Self>, rt: &tokio::runtime::Handle) {
        let this = self.clone();
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let _ = this.check_and_download(true).await;
        });
    }

    /// 检查更新；当 `auto_download = true` 且发现兼容 ABI 的新版时自动下载单个 core 文件。
    pub async fn check_and_download(&self, auto_download: bool) -> Result<CoreUpdateStatus, String> {
        let _guard = self.check_lock.lock().await;
        let provider = self.active_provider();
        if provider.mode() == UpdateChannelMode::Disabled {
            return Ok(self.status());
        }
        if provider.effective_url().is_empty() {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.last_error = "自定义更新源地址未配置或无效".into();
            return Err(st.last_error.clone());
        }

        let target = current_target_id();
        let manifest_opt = match provider
            .fetch_manifest(&self.http, target, CORE_VERSION, CORE_ABI_VERSION)
            .await
        {
            Ok(m) => m,
            Err(e) => {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.last_check_at = now_secs();
                st.last_error = e.clone();
                return Err(e);
            }
        };

        let Some(manifest) = manifest_opt else {
            return Ok(self.status());
        };

        // 严格校验 ABI 兼容性，避免主版本号不匹配导致宿主符号缺失崩溃
        if manifest.abi_version != CORE_ABI_VERSION {
            let msg = format!(
                "远端核心 ABI v{} 与当前宿主期待 ABI v{} 不兼容，请升级宿主安装包",
                manifest.abi_version, CORE_ABI_VERSION
            );
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.last_check_at = now_secs();
            st.latest_version = manifest.version;
            st.latest_notes = manifest.notes;
            st.last_error = msg.clone();
            return Err(msg);
        }

        let artifact = manifest
            .artifact
            .clone()
            .or_else(|| manifest.artifacts.get(target).cloned());

        let newer = is_newer_version(&manifest.version, CORE_VERSION)
            && manifest.update.unwrap_or(true);
        let already_staged = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            !st.staged_version.is_empty() && !is_newer_version(&manifest.version, &st.staged_version)
        };

        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.last_check_at = now_secs();
            st.latest_version = manifest.version.clone();
            st.latest_notes = manifest.notes.clone();
            st.last_error.clear();
        }

        if newer {
            // 黑名单/清单能力表先行：不兼容版本不下载、不弹窗、不报已更新。
            let art_sha = artifact.as_ref().map(|a| a.sha256.clone()).unwrap_or_default();
            let declared_missing = manifest_missing_actions(&manifest)
                .map(|m| !m.is_empty())
                .unwrap_or(false);
            if declared_missing || self.is_rejected(&manifest.version, &art_sha) {
                self.mark_incompatible(&manifest.version, &art_sha);
                return Ok(self.status());
            }
        }

        if auto_download && newer && !already_staged {
            if let Some(art) = artifact {
                if let Err(e) = self.download_single_core(&manifest.version, &art).await {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.last_error = e.clone();
                    return Err(e);
                }
            }
        }

        Ok(self.status())
    }

    async fn download_single_core(
        &self,
        next_version: &str,
        art: &CoreArtifactInfo,
    ) -> Result<(), String> {
        if !valid_update_url(&art.url) {
            return Err("核心下载地址协议无效".into());
        }
        let expected_sha = art.sha256.trim().to_ascii_lowercase();
        if expected_sha.len() != 64 || !expected_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("核心产物 SHA-256 校验摘要格式无效".into());
        }

        // 三源自动切换下载：GH-Proxy → GHFast → GitHub 官方；
        // 单源 60 秒超时，任一源下载/校验失败自动换下一源，
        // 只有三源全失败才报错（镜像坏包不会误拉黑版本）。
        let mut bytes: Vec<u8> = Vec::new();
        let mut actual_sha = String::new();
        let mut last_err = String::new();
        for (source, cand) in github_download_candidates(&art.url) {
            let attempt = async {
                let resp = self
                    .http
                    .get(&cand)
                    .timeout(Duration::from_secs(60))
                    .send()
                    .await
                    .map_err(|e| format!("下载核心更新失败: {e}"))?;
                if !resp.status().is_success() {
                    return Err(format!("下载核心失败: HTTP {}", resp.status()));
                }
                let b = resp.bytes().await.map_err(|e| format!("读取核心文件失败: {e}"))?;
                if b.len() < 4096 || b.len() > 64 * 1024 * 1024 {
                    return Err("下载的核心文件大小异常".into());
                }
                if art.size > 0 && b.len() as u64 != art.size {
                    return Err("下载的核心文件字节数不匹配".into());
                }
                if !verify_binary_magic(&b) {
                    return Err("下载的文件不是当前平台合法的动态库格式".into());
                }
                let sha = hex::encode(Sha256::digest(&b));
                if sha != expected_sha {
                    return Err("核心文件 SHA-256 校验失败".into());
                }
                Ok::<(Vec<u8>, String), String>((b.to_vec(), sha))
            }
            .await;
            match attempt {
                Ok((b, sha)) => {
                    bytes = b;
                    actual_sha = sha;
                    break;
                }
                Err(e) => last_err = format!("{source}: {e}"),
            }
        }
        if bytes.is_empty() {
            return Err(last_err);
        }

        // 能力校验在落盘/报「已更新」之前：只读扫描必需 action 字符串，
        // 不加载执行下载的 .so。缺项（如上游核心没有 calendar.list）直接
        // 丢弃并拉黑该版本+哈希，状态如实显示已忽略，永不弹窗重启。
        if !missing_required_actions(&bytes).is_empty() {
            self.mark_incompatible(next_version, &actual_sha);
            return Ok(());
        }

        let hot_path = self.hot_library_path();
        if let Some(parent) = hot_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建热更目录失败: {e}"))?;
        }
        #[cfg(windows)]
        let target_path = if hot_path.is_file() { staged_next_path(&hot_path) } else { hot_path.clone() };
        #[cfg(not(windows))]
        let target_path = hot_path.clone();
        let part = target_path.with_extension("part");
        std::fs::write(&part, &bytes).map_err(|e| format!("写入核心文件失败: {e}"))?;

        // Android 14+ 要求动态加载的原生库为只读，否则可能被系统拒绝加载
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o444));
            if target_path.exists() {
                let _ = std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o644));
            }
        }
        std::fs::rename(&part, &target_path).map_err(|e| format!("切换核心文件失败: {e}"))?;
        let _ = std::fs::remove_file(target_path.with_extension("attempt"));

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.staged_version = next_version.to_string();
        st.restart_required = true;
        st.last_error.clear();
        st.incompatible_version.clear();
        Ok(())
    }

    /// 返回当前更新状态快照。
    pub fn status(&self) -> CoreUpdateStatus {
        let provider = self.active_provider();
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let hot = self.hot_library_path();
        let staged_exists = hot.is_file() || staged_next_path(&hot).is_file();
        let update_available = !st.latest_version.is_empty()
            && is_newer_version(&st.latest_version, CORE_VERSION)
            && st.incompatible_version != st.latest_version;
        CoreUpdateStatus {
            mode: st.prefs.mode,
            custom_url: st.prefs.custom_url.clone(),
            default_url: OWN_CORE_MANIFEST_URL.to_string(),
            effective_url: provider.effective_url(),
            current_version: CORE_VERSION.to_string(),
            abi_version: CORE_ABI_VERSION,
            target: current_target_id().to_string(),
            filename: core_library_filename().to_string(),
            hot_path: hot.to_string_lossy().to_string(),
            staged_exists,
            staged_version: st.staged_version.clone(),
            latest_version: st.latest_version.clone(),
            latest_notes: st.latest_notes.clone(),
            update_available,
            restart_required: st.restart_required,
            last_check_at: st.last_check_at,
            last_error: st.last_error.clone(),
            incompatible_ignored: !st.incompatible_version.is_empty()
                && st.incompatible_version == st.latest_version,
            incompatible_version: st.incompatible_version.clone(),
        }
    }

    /// 检查宿主软件本身（EXE/AppImage/DMG）是否有新版本发布；禁用更新通道时纯离线返回。
    pub async fn check_app_update(
        &self,
        app_version: &str,
        app_update_url: &str,
    ) -> Result<AppUpdateCheckResult, String> {
        let cur_ver = if app_version.trim().is_empty() {
            CORE_VERSION
        } else {
            app_version.trim()
        };
        if self.active_provider().mode() == UpdateChannelMode::Disabled {
            return Ok(AppUpdateCheckResult {
                ok: true,
                disabled: true,
                has_update: false,
                current_version: cur_ver.to_string(),
                latest_version: String::new(),
                notes: String::new(),
                release_url: String::new(),
                download_url: String::new(),
                asset_name: String::new(),
                asset_size: 0,
            });
        }
        let custom_app_base = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.prefs.mode == UpdateChannelMode::Custom {
                let raw = st.prefs.custom_url.trim();
                if let Ok(u) = reqwest::Url::parse(raw) {
                    if !u.path().ends_with(".json") {
                        let host = u.host_str().unwrap_or_default();
                        let authority = match u.port() {
                            Some(p) => format!("{host}:{p}"),
                            None => host.to_string(),
                        };
                        Some(format!("{}://{}/api/v1/desktop/check", u.scheme(), authority))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        let base = if !app_update_url.trim().is_empty() {
            app_update_url.trim().to_string()
        } else if let Some(derived) = custom_app_base {
            derived
        } else {
            DEFAULT_APP_UPDATE_URL.to_string()
        };
        if !crate::config::is_safe_public_http_url(&base) {
            return Err("软件更新地址必须为合法的公网 http/https URL".into());
        }
        let os_key = match std::env::consts::OS {
            "windows" => "windows",
            "macos" => "macos",
            _ => "linux",
        };
        let arch_key = match std::env::consts::ARCH {
            "x86_64" => "x86_64",
            "x86" => "x86",
            "aarch64" => "aarch64",
            "arm" => "armv7",
            other => other,
        };
        let sep = if base.contains('?') { '&' } else { '?' };
        let url = format!(
            "{base}{sep}version={}&os={os_key}&arch={arch_key}",
            url::form_urlencoded::byte_serialize(cur_ver.as_bytes()).collect::<String>()
        );
        let resp = self
            .http
            .get(&url)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| format!("检查软件更新失败: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("软件更新服务返回异常状态: HTTP {}", resp.status()));
        }
        let v: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("解析软件更新响应失败: {e}"))?;
        let latest = v["latestVersion"].as_str().unwrap_or("").to_string();
        let has_update = v["hasUpdate"]
            .as_bool()
            .unwrap_or_else(|| !latest.is_empty() && is_newer_version(&latest, cur_ver));
        Ok(AppUpdateCheckResult {
            ok: true,
            disabled: false,
            has_update,
            current_version: cur_ver.to_string(),
            latest_version: latest,
            notes: v["notes"].as_str().unwrap_or("").to_string(),
            release_url: v["releaseUrl"].as_str().unwrap_or("").to_string(),
            download_url: v["downloadUrl"].as_str().unwrap_or("").to_string(),
            asset_name: v["assetName"].as_str().unwrap_or("").to_string(),
            asset_size: v["assetSize"].as_u64().unwrap_or(0),
        })
    }

    /// 下载新版 PC 客户端安装程序到 `<data_dir>/updates/<fileName>`，供宿主关闭自身后直接拉起安装。
    pub async fn download_app_installer(
        &self,
        url: &str,
        asset_name: &str,
    ) -> Result<serde_json::Value, String> {
        let url = url.trim();
        if !crate::config::is_safe_public_http_url(url) {
            return Err("无效的安装包下载地址".into());
        }
        let raw_name = if !asset_name.trim().is_empty() {
            asset_name.trim().to_string()
        } else {
            reqwest::Url::parse(url)
                .ok()
                .and_then(|u| u.path_segments().and_then(|mut s| s.next_back()).map(|s| s.to_string()))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if cfg!(target_os = "windows") {
                        "lvguo-pc-setup.exe".into()
                    } else if cfg!(target_os = "macos") {
                        "lvguo-pc.dmg".into()
                    } else {
                        "lvguo-pc-update".into()
                    }
                })
        };
        let safe_name: String = raw_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let safe_name = safe_name.trim_start_matches('.').to_string();
        if safe_name.is_empty() {
            return Err("安装包文件名无效".into());
        }

        let updates_dir = self.data_dir.join("updates");
        std::fs::create_dir_all(&updates_dir)
            .map_err(|e| format!("创建更新目录失败: {e}"))?;
        let final_path = updates_dir.join(&safe_name);
        let part_path = updates_dir.join(format!("{safe_name}.part"));

        let mut resp = self
            .http
            .get(url)
            .timeout(Duration::from_secs(300))
            .send()
            .await
            .map_err(|e| format!("下载安装包失败: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("下载安装包失败（HTTP {}）", resp.status().as_u16()));
        }
        let mut file = std::fs::File::create(&part_path)
            .map_err(|e| format!("创建临时安装包失败: {e}"))?;
        let mut total: u64 = 0;
        use std::io::Write;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("读取安装包数据失败: {e}"))?
        {
            file.write_all(&chunk)
                .map_err(|e| format!("写入安装包失败: {e}"))?;
            total += chunk.len() as u64;
            if total > 512 * 1024 * 1024 {
                drop(file);
                let _ = std::fs::remove_file(&part_path);
                return Err("安装包体积超出限制".into());
            }
        }
        file.flush().map_err(|e| format!("保存安装包失败: {e}"))?;
        drop(file);
        if total < 1024 {
            let _ = std::fs::remove_file(&part_path);
            return Err("下载的安装包文件不完整".into());
        }
        if final_path.exists() {
            let _ = std::fs::remove_file(&final_path);
        }
        std::fs::rename(&part_path, &final_path)
            .map_err(|e| format!("保存安装包失败: {e}"))?;

        #[cfg(unix)]
        {
            let lower = safe_name.to_ascii_lowercase();
            if lower.ends_with(".appimage") || lower.ends_with(".sh") || lower.ends_with(".run") {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = std::fs::metadata(&final_path) {
                    let mut perm = meta.permissions();
                    perm.set_mode(0o755);
                    let _ = std::fs::set_permissions(&final_path, perm);
                }
            }
        }

        let canonical = final_path
            .canonicalize()
            .unwrap_or_else(|_| final_path.clone());
        Ok(serde_json::json!({
            "ok": true,
            "path": canonical.to_string_lossy().to_string(),
            "fileName": safe_name,
            "size": total,
        }))
    }
}

fn valid_update_url(raw: &str) -> bool {
    crate::config::is_safe_public_http_url(raw)
}

fn verify_binary_magic(bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        return false;
    }
    #[cfg(target_os = "windows")]
    {
        bytes[0] == b'M' && bytes[1] == b'Z'
    }
    #[cfg(target_os = "macos")]
    {
        let magic = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        matches!(
            magic,
            0xFEED_FACE | 0xCEFA_EDFE | 0xFEED_FACF | 0xCFFA_EDFE | 0xCAFE_BABE | 0xBEBA_FECA
        )
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        bytes[0..4] == [0x7F, b'E', b'L', b'F']
    }
}

/// 语义化版本号对比：判断 `candidate` 是否严格高于 `current`。
pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        s.trim()
            .trim_start_matches(['v', 'V'])
            .split(['-', '+'])
            .next()
            .unwrap_or("")
            .split('.')
            .filter_map(|p| p.parse::<u64>().ok())
            .collect()
    };
    let a = parse(candidate);
    let b = parse(current);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let len = a.len().max(b.len());
    for i in 0..len {
        let av = *a.get(i).unwrap_or(&0);
        let bv = *b.get(i).unwrap_or(&0);
        if av != bv {
            return av > bv;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_candidates_accelerators_first() {
        let c = github_download_candidates(
            "https://github.com/cooingbird/guojushe-core-updates/releases/download/core-v1.4.2/liblvguo_core.so",
        );
        assert_eq!(c.len(), 3);
        assert!(c[0].1.starts_with("https://gh-proxy.com/https://github.com/"));
        assert!(c[1].1.starts_with("https://ghfast.top/https://github.com/"));
        assert!(c[2].1.starts_with("https://github.com/"));
        let raw = github_download_candidates(
            "https://raw.githubusercontent.com/cooingbird/guojushe-core-updates/main/manifest.json",
        );
        assert_eq!(raw.len(), 3);
        let other = github_download_candidates("https://example.com/core.so");
        assert_eq!(other.len(), 1);
    }

    #[test]
    fn version_compare_works() {
        assert!(is_newer_version("1.0.1", "1.0.0"));
        assert!(is_newer_version("v1.1.0", "1.0.9"));
        assert!(!is_newer_version("1.0.0", "1.0.0"));
        assert!(!is_newer_version("0.9.9", "1.0.0"));
    }

    #[test]
    fn channel_state_machine_compat_ssrf_and_disabled() {
        let dir = std::env::temp_dir().join(format!(
            "lvguo_updater_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let http = Client::new();
        let upd = CoreUpdater::new(&dir, http, None, "");

        // 1. 兼容旧 PC 前端两步式切换：允许 Custom + 空 URL 展开输入框
        let st = upd.set_channel(UpdateChannelMode::Custom, Some("")).unwrap();
        assert_eq!(st.mode, UpdateChannelMode::Custom);
        assert!(st.custom_url.is_empty());

        // 2. 拦截内网 SSRF 地址
        assert!(upd
            .set_channel(UpdateChannelMode::Custom, Some("http://127.0.0.1/check"))
            .is_err());

        // 3. Disabled 离线模式下同步 custom_url 不切回联网态
        upd.set_channel(UpdateChannelMode::Disabled, None).unwrap();
        assert_eq!(upd.current_mode(), UpdateChannelMode::Disabled);
        upd.set_custom_url_keep_mode("https://example.com:8443/api/v1/core/check")
            .unwrap();
        assert_eq!(upd.current_mode(), UpdateChannelMode::Disabled);

        // 4. 切回 Custom 时自动沿用已保存的合法地址
        let st2 = upd.set_channel(UpdateChannelMode::Custom, None).unwrap();
        assert_eq!(st2.mode, UpdateChannelMode::Custom);
        assert_eq!(st2.custom_url, "https://example.com:8443/api/v1/core/check");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_actions_detects_incompatible_core() {
        // 上游核心形态：有通用 action、缺自有 calendar.list/core.capabilities。
        let upstream = b"home search detail core.update.check reservations.list";
        let missing = missing_required_actions(upstream);
        assert!(missing.contains(&"calendar.list"));
        assert!(missing.contains(&"core.capabilities"));
        // 兼容核心：必需 action 字符串齐全。
        let ours = REQUIRED_ACTIONS.join("\0");
        assert!(missing_required_actions(ours.as_bytes()).is_empty());
    }
}
