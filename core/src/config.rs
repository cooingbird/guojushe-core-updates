//! 核心内置基线配置与初始化参数定义。
//!
//! 所有接口基线与路由均编译内置在单个 core 二进制内部，不依赖外置配置文件即可独立运行。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// 对外稳定的 C-ABI 版本号；仅当导出函数签名产生破坏性变更时递增。
pub const CORE_ABI_VERSION: u32 = 1;

/// 当前 Core 版本号（默认来自 Cargo.toml，打 `core-v*` 标签时可通过 `LVGUO_CORE_VERSION` 覆盖）。
pub const CORE_VERSION: &str = match option_env!("LVGUO_CORE_VERSION") {
    Some(v) => {
        if v.is_empty() {
            env!("CARGO_PKG_VERSION")
        } else {
            v
        }
    }
    None => env!("CARGO_PKG_VERSION"),
};

/// 果剧社自有 Core 热更新 manifest 地址（单一可配置常量）。
/// 填入自有 GitHub 仓库的 manifest.json 地址（Release 资产或 raw 链接）后，
/// 热更新只从这里下载合并核心：manifest 含 version、双 ABI .so 下载地址、
/// SHA-256 与 capabilities 列表，下载后校验哈希+能力齐全才提示重启。
/// 留空 = 暂不联网检查（显示已是最新可用），绝不回退上游更新源，
/// 避免上游核心缺自有 action（calendar.list 等）造成下载-拒绝循环。
pub const OWN_CORE_MANIFEST_URL: &str = "https://raw.githubusercontent.com/cooingbird/guojushe-core-updates/main/manifest.json";

/// 上游官方 Core 更新源（仅保留常量备查，果剧社热更新不再使用）。
pub const DEFAULT_CORE_UPDATE_URL: &str = "https://update.pengfei.ink/api/v1/core/check";

/// 默认官方客户端安装包检查更新地址（Web/PC 桌面端）。
pub const DEFAULT_APP_UPDATE_URL: &str = "https://update.pengfei.ink/api/v1/desktop/check";

/// 默认播放链路端点常量（内置基线，无需外部 JSON）。
pub const LEGACY_MOBILE_ENDPOINT: &str =
    "https://api5-normal-sinfonlinea.fqnovel.com/novel/player/multi_video_model/v1/";
pub const DYNAMIC_MULTI_ENDPOINT_PREFIX: &str =
    "https://api5-normal-sinfonlinea.fqnovel.com/novel/player/multi_video_model";
pub const MINI_REEL_SINGLE_ENDPOINT: &str =
    "https://api5-normal-sinfonlinea.fqnovel.com/novel/player/video_model/v1/";
pub const VIDEO_TAB_SINGLE_ENDPOINT: &str =
    "https://api5-normal-sinfonlinea.fqnovel.com/reading/bookapi/video_tab/video_model/v1/";

/// 更新渠道插槽模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannelMode {
    /// 默认接入官方更新服务。
    #[default]
    Default,
    /// 自建更新源：只要返回符合 UPDATE_SPEC 规范的 JSON 即可完成单文件热更。
    Custom,
    /// 完全关闭网络更新，纯离线独立运行。
    Disabled,
}

/// HEVC 编码等级修正模式（用于应对上游虚标 Level 6.2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum HevcLevelPatchMode {
    /// 默认：保持现行行为（对虚标 Level 做 hvcC + SPS 修正，兼容 Android Media3）。
    #[default]
    Auto,
    /// 始终执行 HEVC 等级修正。
    Always,
    /// 跳过 HEVC 等级修正（适合 Apple VideoToolbox / 原样透传场景）。
    Never,
}

impl HevcLevelPatchMode {
    pub fn should_patch(self) -> bool {
        !matches!(self, Self::Never)
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "default" => Some(Self::Auto),
            "always" | "on" | "true" | "1" => Some(Self::Always),
            "never" | "off" | "false" | "0" | "skip" => Some(Self::Never),
            _ => None,
        }
    }
}

/// 搜索联想来源策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SuggestMode {
    /// 默认：并发融合 App 签名联想与官网公开联想。
    #[default]
    Fused,
    /// 仅走 App 签名联想接口。
    App,
    /// 仅走官网公开联想接口。
    Web,
}

impl SuggestMode {
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fused" | "both" | "default" => Some(Self::Fused),
            "app" | "app_only" => Some(Self::App),
            "web" | "web_only" => Some(Self::Web),
            _ => None,
        }
    }
}

/// 整剧剧评来源策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SeriesReviewsMode {
    /// 默认：优先官网公开实名剧评，失败或为空时自动回退 App 签名接口。
    #[default]
    Auto,
    /// 仅走官网公开实名剧评接口。
    Web,
    /// 仅走 App 签名剧评接口（`/reading/ugc/novel_comment/book/v1/`）。
    App,
}

impl SeriesReviewsMode {
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "default" | "both" => Some(Self::Auto),
            "web" | "web_only" | "pc" => Some(Self::Web),
            "app" | "app_only" => Some(Self::App),
            _ => None,
        }
    }
}

/// 可选设备画像局部覆盖（只填需要覆盖的字段，未填项沿用内置稳定基线）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceProfileOverride {
    #[serde(default)]
    pub version_code: Option<String>,
    #[serde(default)]
    pub version_name: Option<String>,
    #[serde(default)]
    pub device_brand: Option<String>,
    #[serde(default)]
    pub device_manufacturer: Option<String>,
    #[serde(default)]
    pub device_type: Option<String>,
    #[serde(default)]
    pub os_version: Option<String>,
    #[serde(default)]
    pub os_api: Option<String>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub resolution: Option<String>,
    #[serde(default)]
    pub dpi: Option<String>,
    #[serde(default)]
    pub rom_version: Option<String>,
    #[serde(default)]
    pub ua: Option<String>,
}

impl DeviceProfileOverride {
    pub fn apply_to(&self, base: &DeviceProfile) -> DeviceProfile {
        let mut out = base.clone();
        let pick = |dst: &mut String, opt: &Option<String>| {
            if let Some(v) = opt {
                let t = v.trim();
                if !t.is_empty() {
                    *dst = t.to_string();
                }
            }
        };
        pick(&mut out.version_code, &self.version_code);
        pick(&mut out.version_name, &self.version_name);
        pick(&mut out.device_brand, &self.device_brand);
        pick(&mut out.device_manufacturer, &self.device_manufacturer);
        pick(&mut out.device_type, &self.device_type);
        pick(&mut out.os_version, &self.os_version);
        pick(&mut out.os_api, &self.os_api);
        pick(&mut out.channel, &self.channel);
        pick(&mut out.resolution, &self.resolution);
        pick(&mut out.dpi, &self.dpi);
        pick(&mut out.rom_version, &self.rom_version);
        pick(&mut out.ua, &self.ua);
        out
    }
}

/// Core 可选策略参数（全部缺省即保持现行默认行为，支持下游按需定制而无需改 Core 源码）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CoreOptions {
    /// HEVC Level 修正策略：auto（默认）/ always / never。
    #[serde(default)]
    pub hevc_level_patch: HevcLevelPatchMode,
    /// 分类页单次请求最多串行翻页轮次（默认 4，手机端可设为 1 实现首轮秒返；范围 1..=8）。
    #[serde(default)]
    pub category_max_rounds: Option<u8>,
    /// 搜索联想来源策略：fused（默认）/ app / web。
    #[serde(default)]
    pub suggest_mode: SuggestMode,
    /// 官网联想接口独立超时毫秒数（默认 1500；范围 300..=10000）。
    #[serde(default)]
    pub suggest_web_timeout_ms: Option<u64>,
    /// 搜索联想内存缓存 TTL 秒数（默认 120；0 表示禁用缓存；范围 0..=3600）。
    #[serde(default)]
    pub suggest_cache_ttl_secs: Option<u64>,
    /// 弹幕内存缓存 TTL 秒数（默认 600；0 表示禁用缓存；范围 0..=3600）。
    #[serde(default)]
    pub danmaku_cache_ttl_secs: Option<u64>,
    /// 详情 / 季列表 / 演员表 / 创作者信息内存缓存 TTL 秒数（默认 600；0 表示禁用缓存；范围 0..=3600）。
    #[serde(default)]
    pub detail_cache_ttl_secs: Option<u64>,
    /// 推荐流分页内存缓存 TTL 秒数（默认 180；0 表示禁用缓存；范围 0..=3600）。
    #[serde(default)]
    pub feed_cache_ttl_secs: Option<u64>,
    /// 频道列表内存缓存 TTL 秒数（默认 1800；0 表示禁用缓存；范围 0..=86400）。
    #[serde(default)]
    pub channels_cache_ttl_secs: Option<u64>,
    /// 整剧剧评来源策略：auto（默认，优先官网并自动回退 App）/ web / app。
    #[serde(default)]
    pub series_reviews_mode: SeriesReviewsMode,
    /// 官网整剧剧评与回复内存缓存 TTL 秒数（默认 120；0 表示禁用缓存；范围 0..=3600）。
    #[serde(default)]
    pub series_reviews_cache_ttl_secs: Option<u64>,
    /// 官网整剧剧评请求超时毫秒数（默认 10000；范围 1000..=30000）。
    #[serde(default)]
    pub series_reviews_timeout_ms: Option<u64>,
    /// 官网整剧剧评接口基址覆盖（默认 `"https://hongguoduanju.com"`，支持自建反代）。
    #[serde(default)]
    pub series_reviews_base_url: Option<String>,
    /// 原著资料与同 IP 相关作品内存缓存 TTL 秒数（默认 600；0 表示禁用缓存；范围 0..=3600）。
    #[serde(default)]
    pub related_works_cache_ttl_secs: Option<u64>,
    /// 发现类接口（热搜/热标/搜索热词/热搜榜/分类日榜/偏好标签）内存缓存 TTL 秒数（默认 300；0 表示禁用缓存；范围 0..=3600）。
    #[serde(default)]
    pub discovery_cache_ttl_secs: Option<u64>,
    /// 演员/明星列表与用户资料内存缓存 TTL 秒数（默认 600；0 表示禁用缓存；范围 0..=3600）。
    #[serde(default)]
    pub celebrity_cache_ttl_secs: Option<u64>,
    /// 原著目录/批量详情/详情榜/看剧推书/扩展信息内存缓存 TTL 秒数（默认 600；0 表示禁用缓存；范围 0..=3600）。
    #[serde(default)]
    pub book_directory_cache_ttl_secs: Option<u64>,
    /// 搜索发现默认频道 Tab（默认 2=短剧/视频，范围 0..=20；宿主未传 tab 时生效）。
    #[serde(default)]
    pub search_bookstore_tab: Option<i32>,
    /// 热搜/热标/搜索热词默认返回条数（默认 20；范围 1..=50）。
    #[serde(default)]
    pub search_hot_limit: Option<usize>,
    /// 演员列表与用户搜索默认分页条数（默认 20；范围 1..=50）。
    #[serde(default)]
    pub celebrity_page_size: Option<usize>,
    /// 生成分享短链时拼装默认详情页 URL 的基址（默认 `"https://novelquickapp.com"`）。
    #[serde(default)]
    pub share_base_url: Option<String>,
    /// 互动/通知消息列表默认分页条数（默认 20；范围 1..=50）。
    #[serde(default)]
    pub msg_page_size: Option<usize>,
    /// FastDNS 模式覆盖：auto / on / off（未填时沿用环境变量或默认策略）。
    #[serde(default)]
    pub fast_dns: Option<String>,
    /// 自定义 FastDNS 上游 DNS 服务器列表（例如 `["223.5.5.5:53", "1.1.1.1:53"]`，省略端口默认 `:53`）。
    #[serde(default)]
    pub fast_dns_servers: Option<Vec<String>>,
    /// 上游 HTTP 客户端请求超时秒数（默认 30；范围 5..=120）。
    #[serde(default)]
    pub http_timeout_secs: Option<u64>,
    /// 可选上游 HTTP/SOCKS 代理 URL（例如 `http://127.0.0.1:7890`）。
    #[serde(default)]
    pub proxy_url: Option<String>,
    /// 是否启用本地流式媒体代理服务（默认 true；纯接口/自解密宿主可设为 false 省端口与线程）。
    #[serde(default)]
    pub media_server_enabled: Option<bool>,
    /// 本地流式媒体服务绑定地址（默认 `"127.0.0.1:0"`）。
    #[serde(default)]
    pub media_server_bind: Option<String>,
    /// 本地流式媒体服务索引缓存 TTL 秒数（默认 90；范围 10..=600）。
    #[serde(default)]
    pub media_meta_ttl_secs: Option<u64>,
    /// 本地流式媒体服务索引缓存最大条目数（默认 16；范围 4..=128）。
    #[serde(default)]
    pub media_meta_max_entries: Option<usize>,
    /// 流式媒体上游连接超时秒数（默认 10；范围 3..=60）。
    #[serde(default)]
    pub media_connect_timeout_secs: Option<u64>,
    /// 流式媒体单块读取超时秒数（默认 25；范围 5..=120）。
    #[serde(default)]
    pub media_chunk_timeout_secs: Option<u64>,
    /// 弹幕单集最大翻页数（默认 40；范围 1..=100）。
    #[serde(default)]
    pub danmaku_max_pages: Option<usize>,
    /// 弹幕单集最大条数上限（默认 10000；范围 50..=50000）。
    #[serde(default)]
    pub danmaku_max_items: Option<usize>,
    /// 默认下载保存目录（仅初始化且未保存过用户设置时作为默认目录，或由宿主显式覆盖）。
    #[serde(default)]
    pub download_dir: Option<String>,
    /// 默认同时下载任务数上限（范围 1..=8）。
    #[serde(default)]
    pub download_concurrency: Option<u32>,
    /// 默认单任务并发分片线程数（范围 1..=16）。
    #[serde(default)]
    pub download_threads_per_task: Option<u32>,
    /// 下载器单次 HTTP 请求超时秒数（默认 60；范围 10..=300）。
    #[serde(default)]
    pub download_timeout_secs: Option<u64>,
    /// 手机号登录未填国际区号时的默认国码（默认 `"+86"`，海外定制端可设为 `"+886"` / `"+852"` 等）。
    #[serde(default)]
    pub default_country_code: Option<String>,
    /// 自建统一更新服务基址（例如 `"https://update.example.com"`；自动推导 `/api/v1/core/check` 与 `/api/v1/desktop/check`）。
    #[serde(default)]
    pub update_base_url: Option<String>,
    /// 可选设备画像局部覆盖。
    #[serde(default)]
    pub device_profile: Option<DeviceProfileOverride>,
    /// 推荐流账号级偏好透传参数（对应上游 `video_type_preferences_str`，缺省 `"[]"`）。
    #[serde(default)]
    pub video_type_preferences: Option<String>,
}

impl CoreOptions {
    pub const SUPPORTED_OPTION_NAMES: &'static [&'static str] = &[
        "hevcLevelPatch",
        "categoryMaxRounds",
        "suggestMode",
        "suggestWebTimeoutMs",
        "suggestCacheTtlSecs",
        "danmakuCacheTtlSecs",
        "detailCacheTtlSecs",
        "feedCacheTtlSecs",
        "channelsCacheTtlSecs",
        "seriesReviewsMode",
        "seriesReviewsCacheTtlSecs",
        "seriesReviewsTimeoutMs",
        "seriesReviewsBaseUrl",
        "relatedWorksCacheTtlSecs",
        "discoveryCacheTtlSecs",
        "celebrityCacheTtlSecs",
        "bookDirectoryCacheTtlSecs",
        "searchBookstoreTab",
        "searchHotLimit",
        "celebrityPageSize",
        "shareBaseUrl",
        "msgPageSize",
        "fastDns",
        "fastDnsServers",
        "httpTimeoutSecs",
        "proxyUrl",
        "mediaServerEnabled",
        "mediaServerBind",
        "mediaMetaTtlSecs",
        "mediaMetaMaxEntries",
        "mediaConnectTimeoutSecs",
        "mediaChunkTimeoutSecs",
        "danmakuMaxPages",
        "danmakuMaxItems",
        "downloadDir",
        "downloadConcurrency",
        "downloadThreadsPerTask",
        "downloadTimeoutSecs",
        "defaultCountryCode",
        "updateBaseUrl",
        "deviceProfile",
        "videoTypePreferences",
    ];

    pub fn effective_category_max_rounds(&self) -> usize {
        self.category_max_rounds.unwrap_or(4).clamp(1, 8) as usize
    }

    pub fn effective_suggest_web_timeout_ms(&self) -> u64 {
        self.suggest_web_timeout_ms.unwrap_or(1500).clamp(300, 10_000)
    }

    pub fn effective_suggest_cache_ttl_secs(&self) -> u64 {
        self.suggest_cache_ttl_secs.unwrap_or(120).min(3600)
    }

    pub fn effective_danmaku_cache_ttl_secs(&self) -> u64 {
        self.danmaku_cache_ttl_secs.unwrap_or(600).min(3600)
    }

    pub fn effective_detail_cache_ttl_secs(&self) -> u64 {
        self.detail_cache_ttl_secs.unwrap_or(600).min(3600)
    }

    pub fn effective_feed_cache_ttl_secs(&self) -> u64 {
        self.feed_cache_ttl_secs.unwrap_or(180).min(3600)
    }

    pub fn effective_channels_cache_ttl_secs(&self) -> u64 {
        self.channels_cache_ttl_secs.unwrap_or(1800).min(86_400)
    }

    pub fn effective_series_reviews_cache_ttl_secs(&self) -> u64 {
        self.series_reviews_cache_ttl_secs.unwrap_or(120).min(3600)
    }

    pub fn effective_series_reviews_timeout_ms(&self) -> u64 {
        self.series_reviews_timeout_ms
            .unwrap_or(10_000)
            .clamp(1000, 30_000)
    }

    pub fn effective_series_reviews_base_url(&self) -> String {
        self.series_reviews_base_url
            .as_deref()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| is_safe_public_http_url(s))
            .unwrap_or_else(|| "https://hongguoduanju.com".to_string())
    }

    pub fn effective_related_works_cache_ttl_secs(&self) -> u64 {
        self.related_works_cache_ttl_secs.unwrap_or(600).min(3600)
    }

    pub fn effective_discovery_cache_ttl_secs(&self) -> u64 {
        self.discovery_cache_ttl_secs.unwrap_or(300).min(3600)
    }

    pub fn effective_celebrity_cache_ttl_secs(&self) -> u64 {
        self.celebrity_cache_ttl_secs.unwrap_or(600).min(3600)
    }

    pub fn effective_book_directory_cache_ttl_secs(&self) -> u64 {
        self.book_directory_cache_ttl_secs.unwrap_or(600).min(3600)
    }

    pub fn effective_search_bookstore_tab(&self) -> i32 {
        self.search_bookstore_tab.unwrap_or(2).clamp(0, 20)
    }

    pub fn effective_search_hot_limit(&self) -> usize {
        self.search_hot_limit.unwrap_or(20).clamp(1, 50)
    }

    pub fn effective_celebrity_page_size(&self) -> usize {
        self.celebrity_page_size.unwrap_or(20).clamp(1, 50)
    }

    pub fn effective_share_base_url(&self) -> String {
        self.share_base_url
            .as_deref()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| is_safe_public_http_url(s))
            .unwrap_or_else(|| "https://novelquickapp.com".to_string())
    }

    pub fn effective_msg_page_size(&self) -> usize {
        self.msg_page_size.unwrap_or(20).clamp(1, 50)
    }

    pub fn effective_http_timeout_secs(&self) -> u64 {
        self.http_timeout_secs.unwrap_or(30).clamp(5, 120)
    }

    pub fn effective_media_server_enabled(&self) -> bool {
        self.media_server_enabled.unwrap_or(true)
    }

    pub fn effective_media_server_bind(&self) -> &str {
        self.media_server_bind
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("127.0.0.1:0")
    }

    pub fn effective_media_meta_ttl_secs(&self) -> u64 {
        self.media_meta_ttl_secs.unwrap_or(90).clamp(10, 600)
    }

    pub fn effective_media_meta_max_entries(&self) -> usize {
        self.media_meta_max_entries.unwrap_or(16).clamp(4, 128)
    }

    pub fn effective_media_connect_timeout_secs(&self) -> u64 {
        self.media_connect_timeout_secs.unwrap_or(10).clamp(3, 60)
    }

    pub fn effective_media_chunk_timeout_secs(&self) -> u64 {
        self.media_chunk_timeout_secs.unwrap_or(25).clamp(5, 120)
    }

    pub fn effective_danmaku_max_pages(&self) -> usize {
        self.danmaku_max_pages.unwrap_or(40).clamp(1, 100)
    }

    pub fn effective_danmaku_max_items(&self) -> usize {
        self.danmaku_max_items.unwrap_or(10_000).clamp(50, 50_000)
    }

    pub fn effective_download_timeout_secs(&self) -> u64 {
        self.download_timeout_secs.unwrap_or(60).clamp(10, 300)
    }

    pub fn effective_default_country_code(&self) -> String {
        let raw = self.default_country_code.as_deref().unwrap_or("+86").trim();
        let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() || digits.len() > 4 {
            "+86".to_string()
        } else {
            format!("+{digits}")
        }
    }

    pub fn effective_update_base_url(&self) -> Option<String> {
        self.update_base_url
            .as_deref()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| is_safe_public_http_url(s))
    }

    pub fn effective_proxy_url(&self) -> Option<&str> {
        self.proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn effective_video_type_preferences(&self) -> String {
        normalize_video_type_preferences_str(self.video_type_preferences.as_deref())
            .unwrap_or_else(|| "[]".to_string())
    }

    /// 合并运行时动态更新的 JSON 补丁，返回 `(已实时生效字段列表, 需重启生效字段列表)`。
    pub fn apply_patch(&mut self, patch: &serde_json::Value) -> (Vec<String>, Vec<String>) {
        let mut live = Vec::new();
        let mut restart = Vec::new();
        let Some(obj) = patch.as_object() else {
            return (live, restart);
        };
        if let Some(v) = obj.get("hevcLevelPatch").and_then(|v| v.as_str()) {
            if let Some(m) = HevcLevelPatchMode::parse_str(v) {
                self.hevc_level_patch = m;
                live.push("hevcLevelPatch".into());
            }
        }
        if let Some(v) = obj.get("categoryMaxRounds").and_then(|v| v.as_u64()) {
            self.category_max_rounds = Some(v.clamp(1, 8) as u8);
            live.push("categoryMaxRounds".into());
        }
        if let Some(v) = obj.get("suggestMode").and_then(|v| v.as_str()) {
            if let Some(m) = SuggestMode::parse_str(v) {
                self.suggest_mode = m;
                live.push("suggestMode".into());
            }
        }
        if let Some(v) = obj.get("suggestWebTimeoutMs").and_then(|v| v.as_u64()) {
            self.suggest_web_timeout_ms = Some(v.clamp(300, 10_000));
            live.push("suggestWebTimeoutMs".into());
        }
        if let Some(v) = obj.get("suggestCacheTtlSecs").and_then(|v| v.as_u64()) {
            self.suggest_cache_ttl_secs = Some(v.min(3600));
            live.push("suggestCacheTtlSecs".into());
        }
        if let Some(v) = obj.get("danmakuCacheTtlSecs").and_then(|v| v.as_u64()) {
            self.danmaku_cache_ttl_secs = Some(v.min(3600));
            live.push("danmakuCacheTtlSecs".into());
        }
        if let Some(v) = obj.get("detailCacheTtlSecs").and_then(|v| v.as_u64()) {
            self.detail_cache_ttl_secs = Some(v.min(3600));
            live.push("detailCacheTtlSecs".into());
        }
        if let Some(v) = obj.get("feedCacheTtlSecs").and_then(|v| v.as_u64()) {
            self.feed_cache_ttl_secs = Some(v.min(3600));
            live.push("feedCacheTtlSecs".into());
        }
        if let Some(v) = obj.get("channelsCacheTtlSecs").and_then(|v| v.as_u64()) {
            self.channels_cache_ttl_secs = Some(v.min(86_400));
            live.push("channelsCacheTtlSecs".into());
        }
        if let Some(v) = obj.get("seriesReviewsMode").and_then(|v| v.as_str()) {
            if let Some(m) = SeriesReviewsMode::parse_str(v) {
                self.series_reviews_mode = m;
                live.push("seriesReviewsMode".into());
            }
        }
        if let Some(v) = obj.get("seriesReviewsCacheTtlSecs").and_then(|v| v.as_u64()) {
            self.series_reviews_cache_ttl_secs = Some(v.min(3600));
            live.push("seriesReviewsCacheTtlSecs".into());
        }
        if let Some(v) = obj.get("seriesReviewsTimeoutMs").and_then(|v| v.as_u64()) {
            self.series_reviews_timeout_ms = Some(v.clamp(1000, 30_000));
            live.push("seriesReviewsTimeoutMs".into());
        }
        if let Some(v) = obj.get("seriesReviewsBaseUrl") {
            if v.is_null() {
                self.series_reviews_base_url = None;
                live.push("seriesReviewsBaseUrl".into());
            } else if let Some(s) = v.as_str() {
                let t = s.trim().trim_end_matches('/').to_string();
                if t.is_empty() {
                    self.series_reviews_base_url = None;
                    live.push("seriesReviewsBaseUrl".into());
                } else if is_safe_public_http_url(&t) {
                    self.series_reviews_base_url = Some(t);
                    live.push("seriesReviewsBaseUrl".into());
                }
            }
        }
        if let Some(v) = obj.get("relatedWorksCacheTtlSecs").and_then(|v| v.as_u64()) {
            self.related_works_cache_ttl_secs = Some(v.min(3600));
            live.push("relatedWorksCacheTtlSecs".into());
        }
        if let Some(v) = obj.get("discoveryCacheTtlSecs").and_then(|v| v.as_u64()) {
            self.discovery_cache_ttl_secs = Some(v.min(3600));
            live.push("discoveryCacheTtlSecs".into());
        }
        if let Some(v) = obj.get("celebrityCacheTtlSecs").and_then(|v| v.as_u64()) {
            self.celebrity_cache_ttl_secs = Some(v.min(3600));
            live.push("celebrityCacheTtlSecs".into());
        }
        if let Some(v) = obj.get("bookDirectoryCacheTtlSecs").and_then(|v| v.as_u64()) {
            self.book_directory_cache_ttl_secs = Some(v.min(3600));
            live.push("bookDirectoryCacheTtlSecs".into());
        }
        if let Some(v) = obj.get("searchBookstoreTab").and_then(|v| v.as_i64()) {
            self.search_bookstore_tab = Some(v.clamp(0, 20) as i32);
            live.push("searchBookstoreTab".into());
        }
        if let Some(v) = obj.get("searchHotLimit").and_then(|v| v.as_u64()) {
            self.search_hot_limit = Some((v as usize).clamp(1, 50));
            live.push("searchHotLimit".into());
        }
        if let Some(v) = obj.get("celebrityPageSize").and_then(|v| v.as_u64()) {
            self.celebrity_page_size = Some((v as usize).clamp(1, 50));
            live.push("celebrityPageSize".into());
        }
        if let Some(v) = obj.get("shareBaseUrl") {
            if v.is_null() {
                self.share_base_url = None;
                live.push("shareBaseUrl".into());
            } else if let Some(s) = v.as_str() {
                let t = s.trim().trim_end_matches('/').to_string();
                if t.is_empty() {
                    self.share_base_url = None;
                    live.push("shareBaseUrl".into());
                } else if is_safe_public_http_url(&t) {
                    self.share_base_url = Some(t);
                    live.push("shareBaseUrl".into());
                }
            }
        }
        if let Some(v) = obj.get("msgPageSize").and_then(|v| v.as_u64()) {
            self.msg_page_size = Some((v as usize).clamp(1, 50));
            live.push("msgPageSize".into());
        }
        if let Some(v) = obj.get("fastDns").and_then(|v| v.as_str()) {
            self.fast_dns = Some(v.trim().to_string());
            live.push("fastDns".into());
        }
        if let Some(v) = obj.get("fastDnsServers") {
            if v.is_null() {
                self.fast_dns_servers = None;
                live.push("fastDnsServers".into());
            } else if let Some(arr) = v.as_array() {
                let list: Vec<String> = arr
                    .iter()
                    .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect();
                self.fast_dns_servers = if list.is_empty() { None } else { Some(list) };
                live.push("fastDnsServers".into());
            }
        }
        if let Some(v) = obj.get("mediaMetaTtlSecs").and_then(|v| v.as_u64()) {
            self.media_meta_ttl_secs = Some(v.clamp(10, 600));
            live.push("mediaMetaTtlSecs".into());
        }
        if let Some(v) = obj.get("mediaMetaMaxEntries").and_then(|v| v.as_u64()) {
            self.media_meta_max_entries = Some((v as usize).clamp(4, 128));
            live.push("mediaMetaMaxEntries".into());
        }
        if let Some(v) = obj.get("danmakuMaxPages").and_then(|v| v.as_u64()) {
            self.danmaku_max_pages = Some((v as usize).clamp(1, 100));
            live.push("danmakuMaxPages".into());
        }
        if let Some(v) = obj.get("danmakuMaxItems").and_then(|v| v.as_u64()) {
            self.danmaku_max_items = Some((v as usize).clamp(50, 50_000));
            live.push("danmakuMaxItems".into());
        }
        if let Some(v) = obj.get("defaultCountryCode").and_then(|v| v.as_str()) {
            self.default_country_code = Some(v.trim().to_string());
            live.push("defaultCountryCode".into());
        }
        if let Some(v) = obj.get("updateBaseUrl") {
            if v.is_null() {
                self.update_base_url = None;
                live.push("updateBaseUrl".into());
            } else if let Some(s) = v.as_str() {
                let t = s.trim().trim_end_matches('/').to_string();
                if t.is_empty() {
                    self.update_base_url = None;
                    live.push("updateBaseUrl".into());
                } else if is_safe_public_http_url(&t) {
                    self.update_base_url = Some(t);
                    live.push("updateBaseUrl".into());
                }
            }
        }
        if let Some(v) = obj.get("videoTypePreferences") {
            if v.is_null() {
                self.video_type_preferences = None;
                live.push("videoTypePreferences".into());
            } else if let Some(norm) = normalize_video_type_preferences_value(v) {
                self.video_type_preferences = if norm == "[]" { None } else { Some(norm) };
                live.push("videoTypePreferences".into());
            }
        }
        if let Some(v) = obj.get("httpTimeoutSecs").and_then(|v| v.as_u64()) {
            self.http_timeout_secs = Some(v.clamp(5, 120));
            restart.push("httpTimeoutSecs".into());
        }
        if let Some(v) = obj.get("proxyUrl") {
            if v.is_null() {
                self.proxy_url = None;
                restart.push("proxyUrl".into());
            } else if let Some(s) = v.as_str() {
                let t = s.trim().to_string();
                self.proxy_url = if t.is_empty() { None } else { Some(t) };
                restart.push("proxyUrl".into());
            }
        }
        if let Some(v) = obj.get("mediaServerEnabled").and_then(|v| v.as_bool()) {
            self.media_server_enabled = Some(v);
            restart.push("mediaServerEnabled".into());
        }
        if let Some(v) = obj.get("mediaServerBind").and_then(|v| v.as_str()) {
            self.media_server_bind = Some(v.trim().to_string());
            restart.push("mediaServerBind".into());
        }
        if let Some(v) = obj.get("mediaConnectTimeoutSecs").and_then(|v| v.as_u64()) {
            self.media_connect_timeout_secs = Some(v.clamp(3, 60));
            restart.push("mediaConnectTimeoutSecs".into());
        }
        if let Some(v) = obj.get("mediaChunkTimeoutSecs").and_then(|v| v.as_u64()) {
            self.media_chunk_timeout_secs = Some(v.clamp(5, 120));
            live.push("mediaChunkTimeoutSecs".into());
        }
        if let Some(v) = obj.get("downloadTimeoutSecs").and_then(|v| v.as_u64()) {
            self.download_timeout_secs = Some(v.clamp(10, 300));
            restart.push("downloadTimeoutSecs".into());
        }
        if let Some(v) = obj.get("downloadDir").and_then(|v| v.as_str()) {
            self.download_dir = Some(v.trim().to_string());
            live.push("downloadDir".into());
        }
        if let Some(v) = obj.get("downloadConcurrency").and_then(|v| v.as_u64()) {
            self.download_concurrency = Some((v as u32).clamp(1, 8));
            live.push("downloadConcurrency".into());
        }
        if let Some(v) = obj.get("downloadThreadsPerTask").and_then(|v| v.as_u64()) {
            self.download_threads_per_task = Some((v as u32).clamp(1, 16));
            live.push("downloadThreadsPerTask".into());
        }
        if let Some(v) = obj.get("deviceProfile") {
            if let Ok(ov) = serde_json::from_value::<DeviceProfileOverride>(v.clone()) {
                self.device_profile = Some(ov);
                restart.push("deviceProfile".into());
            }
        }
        (live, restart)
    }
}

/// Core 初始化配置（由宿主在调用 lvguo_init 时以 JSON 传入，可全部省略走默认值）。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreInitConfig {
    /// 本地数据目录（设备注册信息、登录凭证、本地历史与热更 core 缓存所在目录）。
    #[serde(default)]
    pub data_dir: String,
    /// 宿主类型标识（web / pc / android-tv / custom），用于状态展示与运行时线程调优。
    #[serde(default)]
    pub host_kind: String,
    /// 更新渠道模式：default / custom / disabled。
    #[serde(default)]
    pub update_mode: Option<UpdateChannelMode>,
    /// 自建更新源 URL（仅 update_mode = custom 时生效）。
    #[serde(default)]
    pub custom_update_url: String,
    /// 是否允许低功耗模式（Android TV 默认更节省内存与线程）。
    #[serde(default)]
    pub low_memory: bool,
    /// 宿主客户端版本号（如 `1.0.0`，用于检查客户端安装包更新）。
    #[serde(default)]
    pub app_version: String,
    /// 自定义客户端安装包更新检查地址（留空使用官方默认地址或由 updateBaseUrl 推导）。
    #[serde(default)]
    pub app_update_url: String,
    /// 自建统一更新服务基址（例如 `https://update.example.com`；自动推导 Core 与客户端检查地址并启用 custom 模式）。
    #[serde(default)]
    pub update_base_url: String,
    /// 可选策略参数（省略即保持现行默认行为）。
    #[serde(default)]
    pub options: CoreOptions,
}

/// 统一的设备画像配置（注册、v5 Query、UA、x-medusa、x-argus 共用同一份画像）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceProfile {
    pub version_code: String,
    pub version_name: String,
    pub device_brand: String,
    pub device_manufacturer: String,
    pub device_type: String,
    pub os_version: String,
    pub os_api: String,
    pub channel: String,
    pub resolution: String,
    pub dpi: String,
    pub rom_version: String,
    pub ua: String,
}

impl DeviceProfile {
    /// 将 `1920*1080` 规范化为设备注册体使用的 `1920x1080`。
    pub fn resolution_x(&self) -> String {
        self.resolution.replace('*', "x")
    }
}

/// 生成内置默认统一设备画像。
pub fn default_device_profile() -> DeviceProfile {
    DeviceProfile {
        version_code: "74332".into(),
        version_name: "7.4.3.32".into(),
        device_brand: "HONOR".into(),
        device_manufacturer: "HONOR".into(),
        device_type: "PGT-AN10".into(),
        os_version: "12".into(),
        os_api: "31".into(),
        channel: "vivo_8662_64".into(),
        resolution: "1920*1080".into(),
        dpi: "280".into(),
        rom_version: "V417IR+release-keys".into(),
        ua: "com.phoenix.read/74332 (Linux; U; Android 12; zh_CN_#Hans; PGT-AN10; Build/V417IR;tt-ok/3.12.13.20)".into(),
    }
}

/// 单个播放路由的参数配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackRouteConfig {
    pub endpoint: String,
    #[serde(default)]
    pub dr_scene: String,
    #[serde(default)]
    pub device_level: i32,
    #[serde(default)]
    pub video_platform: i32,
    #[serde(default)]
    pub need_all: Option<bool>,
}

/// 上游内容接口配置描述。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiEndpointConfig {
    pub method: String,
    pub host: String,
    #[serde(default)]
    pub backup_host: String,
    pub path: String,
    #[serde(default)]
    pub sign: String,
    #[serde(default)]
    pub query: HashMap<String, String>,
    #[serde(default)]
    pub body: Option<serde_json::Value>,
}

/// 内置完整播放与接口策略表。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackConfig {
    pub routes: Vec<String>,
    pub videotab: PlaybackRouteConfig,
    pub single: PlaybackRouteConfig,
    pub dynamic: PlaybackRouteConfig,
    pub legacy: PlaybackRouteConfig,
    #[serde(default = "default_device_profile")]
    pub device_profile: DeviceProfile,
    pub apis: HashMap<String, ApiEndpointConfig>,
}

/// 编译期内置的默认接口表（不依赖任何外部配置服务）。
pub fn default_api_configs() -> HashMap<String, ApiEndpointConfig> {
    let primary = "api5-normal-sinfonlinea.fqnovel.com".to_string();
    let backup = "api3-normal-sinfonlinea.fqnovel.com".to_string();
    let mut m = HashMap::new();

    m.insert(
        "detail".into(),
        ApiEndpointConfig {
            method: "POST".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/novel/player/video_detail/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: Some(serde_json::json!({
                "biz_param": {
                    "caller_scene": "single_col",
                    "detail_page_version": 0,
                    "from_video_id": "",
                    "need_all_video_definition": false,
                    "need_mp4_align": false,
                    "source": 4,
                    "video_id_type": 1
                }
            })),
        },
    );

    m.insert(
        "detail_batch".into(),
        ApiEndpointConfig {
            method: "POST".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/novel/player/multi_video_detail/player/v1".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: Some(serde_json::json!({
                "dr_scene": "player",
                "biz_param": {
                    "detail_page_version": 0,
                    "need_all_video_definition": false,
                    "need_mp4_align": false,
                    "source": 7,
                    "use_os_player": false,
                    "use_server_dns": false
                }
            })),
        },
    );

    let mut rank_q = HashMap::new();
    rank_q.insert("tab_type".into(), "26".into());
    rank_q.insert("client_req_type".into(), "2".into());
    rank_q.insert("client_template".into(), "2".into());
    rank_q.insert("screen_width_px".into(), "1350".into());
    m.insert(
        "rank".into(),
        ApiEndpointConfig {
            method: "GET".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/reading/bookapi/bookmall/cell/change/v1/".into(),
            sign: "v5".into(),
            query: rank_q,
            body: None,
        },
    );

    m.insert(
        "landpage".into(),
        ApiEndpointConfig {
            method: "POST".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/reading/distribution/category/landpage/v".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: None,
        },
    );

    m.insert(
        "album_videos".into(),
        ApiEndpointConfig {
            method: "GET".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/api/novel/origin/album/get_video_list/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: None,
        },
    );

    // 官方 book_data：用于原著页封面/简介/字数/章节数/完结状态。
    // 查询参数由 Content::book_info 动态拼接。
    m.insert(
        "book_info".into(),
        ApiEndpointConfig {
            method: "GET".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/reading/bookapi/plan/v".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: None,
        },
    );

    // 官方相关作品：同系列季 + 同 IP 其它剧集。
    // 查询参数由 Content::related_works 动态拼接。
    m.insert(
        "related_works".into(),
        ApiEndpointConfig {
            method: "GET".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/reading/bookapi/plan/v:version/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: None,
        },
    );

    m.insert(
        "comments_book".into(),
        ApiEndpointConfig {
            method: "GET".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/reading/ugc/novel_comment/book/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: None,
        },
    );

    m.insert(
        "comments_item".into(),
        ApiEndpointConfig {
            method: "GET".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/reading/ugc/novel_comment/item/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: None,
        },
    );

    m.insert(
        "danmaku_list".into(),
        ApiEndpointConfig {
            method: "POST".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/novel/commentapi/comment/list/{ep}/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: Some(serde_json::json!({
                "aid": 8662,
                "comment_source": 601,
                "server_channel": 1000,
                "comment_type": 20,
                "compliance_status": 0,
                "group_type": 30,
                "sort": 1
            })),
        },
    );

    m.insert(
        "danmaku_action".into(),
        ApiEndpointConfig {
            method: "POST".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/novel/commentapi/comment/do_action/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: Some(serde_json::json!({
                "comment_type": 20,
                "object_type": 2,
                "business_param": {}
            })),
        },
    );

    m.insert(
        "danmaku_add".into(),
        ApiEndpointConfig {
            method: "POST".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/novel/commentapi/comment/add/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: Some(serde_json::json!({
                "aid": 8662,
                "comment_source": 601,
                "server_channel": 1000,
                "comment_type": 20,
                "commit_source": 1500,
                "data_type": 20,
                "group_type": 30,
                "rich_text": []
            })),
        },
    );

    // ---------------- 评论区（与弹幕分开的独立形态） ----------------
    m.insert(
        "comment_list".into(),
        ApiEndpointConfig {
            method: "POST".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/novel/commentapi/comment/list/{group}/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: Some(serde_json::json!({
                "aid": 8662,
                "comment_source": 4,
                "comment_type": 4,
                "compliance_status": 0,
                "group_type": 30,
                "server_channel": 18,
                "count": 20,
                "cursor": "",
                "sort": 1
            })),
        },
    );

    m.insert(
        "comment_add".into(),
        ApiEndpointConfig {
            method: "POST".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/novel/commentapi/comment/add/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: Some(serde_json::json!({
                "aid": 8662,
                "commit_source": 3,
                "data_type": 4,
                "group_type": 30,
                "rich_text": [],
                "image_data": []
            })),
        },
    );

    m.insert(
        "comment_action".into(),
        ApiEndpointConfig {
            method: "POST".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/novel/commentapi/comment/do_action/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: Some(serde_json::json!({
                "action_type": 8,
                "comment_type": 4,
                "object_type": 8,
                "business_param": {}
            })),
        },
    );

    m.insert(
        "comment_del".into(),
        ApiEndpointConfig {
            method: "POST".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/novel/commentapi/comment/del/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: Some(serde_json::json!({
                "data_type": 9,
                "service_id": 4
            })),
        },
    );

    m.insert(
        "comment_reply_add".into(),
        ApiEndpointConfig {
            method: "POST".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/novel/commentapi/reply/add/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: Some(serde_json::json!({
                "aid": 8662,
                "commit_source": 9,
                "data_type": 4,
                "group_type": 30,
                "rich_text": [],
                "image_data": []
            })),
        },
    );

    m.insert(
        "search_tab".into(),
        ApiEndpointConfig {
            method: "GET".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/reading/bookapi/search/tab/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: None,
        },
    );

    m.insert(
        "search_suggest".into(),
        ApiEndpointConfig {
            method: "GET".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/reading/bookapi/search/suggest/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: None,
        },
    );

    m.insert(
        "comment_reply_list".into(),
        ApiEndpointConfig {
            method: "POST".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/novel/commentapi/reply/list/{comment}/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: Some(serde_json::json!({
                "aid": 8662,
                "comment_source": 504,
                "comment_type": 4,
                "group_type": 30,
                "count": 10,
                "cursor": ""
            })),
        },
    );

    m.insert(
        "celebrity_list".into(),
        ApiEndpointConfig {
            method: "GET".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/reading/user/celebrity/list/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: None,
        },
    );

    m.insert(
        "celebrity_homepage".into(),
        ApiEndpointConfig {
            method: "GET".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/reading/user/celebrity/homepage/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: None,
        },
    );

    m.insert(
        "celebrity_works".into(),
        ApiEndpointConfig {
            method: "GET".into(),
            host: primary.clone(),
            backup_host: backup.clone(),
            path: "/reading/user/celebrity/works/v1/".into(),
            sign: "v5".into(),
            query: HashMap::new(),
            body: None,
        },
    );

    m
}

/// 生成内置默认播放配置。
pub fn default_playback_config() -> PlaybackConfig {
    PlaybackConfig {
        routes: vec![
            "videotab".into(),
            "single".into(),
            "dynamic".into(),
            "legacy".into(),
        ],
        videotab: PlaybackRouteConfig {
            endpoint: VIDEO_TAB_SINGLE_ENDPOINT.into(),
            dr_scene: String::new(),
            device_level: 1,
            video_platform: 1024,
            need_all: Some(true),
        },
        single: PlaybackRouteConfig {
            endpoint: MINI_REEL_SINGLE_ENDPOINT.into(),
            dr_scene: String::new(),
            device_level: 1,
            video_platform: 3,
            need_all: Some(true),
        },
        dynamic: PlaybackRouteConfig {
            endpoint: DYNAMIC_MULTI_ENDPOINT_PREFIX.into(),
            dr_scene: "player".into(),
            device_level: 1,
            video_platform: 1024,
            need_all: Some(true),
        },
        legacy: PlaybackRouteConfig {
            endpoint: LEGACY_MOBILE_ENDPOINT.into(),
            dr_scene: String::new(),
            device_level: 1,
            video_platform: 1024,
            need_all: Some(true),
        },
        device_profile: default_device_profile(),
        apis: default_api_configs(),
    }
}

/// 当前编译目标的标准化平台标识，供单文件更新清单匹配对应产物的唯一键。
pub fn current_target_id() -> &'static str {
    #[cfg(all(target_os = "android", target_arch = "aarch64"))]
    {
        "android-arm64-v8a"
    }
    #[cfg(all(target_os = "android", target_arch = "arm"))]
    {
        "android-armeabi-v7a"
    }
    #[cfg(all(target_env = "ohos", target_arch = "aarch64"))]
    {
        "ohos-arm64-v8a"
    }
    #[cfg(all(target_env = "ohos", target_arch = "x86_64"))]
    {
        "ohos-x86_64"
    }
    #[cfg(all(target_os = "ios", target_arch = "aarch64", not(target_abi = "sim")))]
    {
        "ios-aarch64"
    }
    #[cfg(all(target_os = "ios", target_arch = "aarch64", target_abi = "sim"))]
    {
        "ios-aarch64-sim"
    }
    #[cfg(all(target_os = "ios", target_arch = "x86_64"))]
    {
        "ios-x86_64-sim"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x86_64"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86"))]
    {
        "windows-x86"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-aarch64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "macos-x86_64"
    }
    #[cfg(all(target_os = "linux", not(target_env = "ohos"), target_arch = "x86_64"))]
    {
        "linux-x86_64"
    }
    #[cfg(all(target_os = "linux", not(target_env = "ohos"), target_arch = "x86"))]
    {
        "linux-x86"
    }
    #[cfg(all(target_os = "linux", not(target_env = "ohos"), target_arch = "aarch64"))]
    {
        "linux-aarch64"
    }
    #[cfg(all(target_os = "linux", not(target_env = "ohos"), target_arch = "arm"))]
    {
        "linux-armv7"
    }
    #[cfg(not(any(
        all(target_os = "android", target_arch = "aarch64"),
        all(target_os = "android", target_arch = "arm"),
        all(target_env = "ohos", target_arch = "aarch64"),
        all(target_env = "ohos", target_arch = "x86_64"),
        all(target_os = "ios", target_arch = "aarch64"),
        all(target_os = "ios", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", not(target_env = "ohos"), target_arch = "x86_64"),
        all(target_os = "linux", not(target_env = "ohos"), target_arch = "x86"),
        all(target_os = "linux", not(target_env = "ohos"), target_arch = "aarch64"),
        all(target_os = "linux", not(target_env = "ohos"), target_arch = "arm"),
    )))]
    {
        "unknown"
    }
}

/// 当前平台对应的单文件动态库（或 iOS 静态库）标准文件名。
pub fn core_library_filename() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "lvguo_core.dll"
    }
    #[cfg(target_os = "macos")]
    {
        "liblvguo_core.dylib"
    }
    #[cfg(target_os = "ios")]
    {
        "liblvguo_core.a"
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "ios")))]
    {
        "liblvguo_core.so"
    }
}

fn is_safe_public_ipv4(v4: std::net::Ipv4Addr) -> bool {
    let o = v4.octets();
    let is_this_network = o[0] == 0; // 0.0.0.0/8 (routes to loopback on Linux)
    let is_cgnat = o[0] == 100 && (o[1] & 0xc0) == 64; // 100.64.0.0/10 (incl. Alibaba metadata 100.100.100.200)
    let is_benchmark = o[0] == 198 && (o[1] & 0xfe) == 18; // 198.18.0.0/15
    let is_reserved = o[0] >= 240; // 240.0.0.0/4
    !is_this_network
        && !v4.is_private()
        && !v4.is_loopback()
        && !v4.is_link_local()
        && !v4.is_multicast()
        && !v4.is_broadcast()
        && !v4.is_documentation()
        && !v4.is_unspecified()
        && !is_cgnat
        && !is_benchmark
        && !is_reserved
}

/// 规范化推荐偏好字符串（支持上游 JSON 字符串；空串返回 None）。
pub fn normalize_video_type_preferences_str(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    Some(s.to_string())
}

/// 规范化 JSON 值形式的推荐偏好（支持数组/对象直接序列化或透传原始字符串）。
pub fn normalize_video_type_preferences_value(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            serde_json::to_string(val).ok()
        }
        _ => None,
    }
}

/// 校验用户/配置传入的外部 HTTP(S) 基址，阻断回环、内网、链路本地与非 HTTP(S) 协议（防 SSRF）。
pub fn is_safe_public_http_url(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(s) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
    {
        return false;
    }
    match url.host() {
        Some(url::Host::Ipv4(v4)) => is_safe_public_ipv4(v4),
        Some(url::Host::Ipv6(v6)) => {
            let segs = v6.segments();
            let is_ula = (segs[0] & 0xfe00) == 0xfc00;
            let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
            let is_site_local = (segs[0] & 0xffc0) == 0xfec0; // fec0::/10
            let is_nat64 = segs[0] == 0x0064 && segs[1] == 0xff9b; // 64:ff9b::/96 & 64:ff9b:1::/48
            if v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_ula
                || is_link_local
                || is_site_local
                || is_nat64
            {
                return false;
            }
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_safe_public_ipv4(mapped);
            }
            if let Some(compat) = v6.to_ipv4() {
                return is_safe_public_ipv4(compat);
            }
            true
        }
        Some(url::Host::Domain(_)) => true,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_device_profile_is_internally_consistent() {
        let p = default_device_profile();
        assert!(p.ua.contains(&p.version_code));
        assert!(p.ua.contains(&p.device_type));
        assert!(p.ua.contains(&format!("Android {}", p.os_version)));
        assert_eq!(p.resolution_x(), "1920x1080");
    }

    #[test]
    fn core_options_defaults_match_legacy_behavior() {
        let cfg: CoreInitConfig = serde_json::from_str("{}").unwrap();
        let opt = cfg.options;
        assert_eq!(opt.hevc_level_patch, HevcLevelPatchMode::Auto);
        assert!(opt.hevc_level_patch.should_patch());
        assert_eq!(opt.effective_category_max_rounds(), 4);
        assert_eq!(opt.suggest_mode, SuggestMode::Fused);
        assert_eq!(opt.effective_suggest_web_timeout_ms(), 1500);
        assert_eq!(opt.effective_suggest_cache_ttl_secs(), 120);
        assert_eq!(opt.effective_danmaku_cache_ttl_secs(), 600);
        assert_eq!(opt.effective_http_timeout_secs(), 30);
        assert_eq!(opt.effective_media_meta_ttl_secs(), 90);
        assert_eq!(opt.effective_proxy_url(), None);
        assert_eq!(opt.fast_dns, None);
    }

    #[test]
    fn core_options_custom_values_clamp_and_ignore_unknown_fields() {
        let raw = r#"{
            "dataDir": "/tmp/x",
            "hostKind": "ios",
            "unknownFutureTopField": 123,
            "options": {
                "hevcLevelPatch": "never",
                "categoryMaxRounds": 1,
                "suggestMode": "app",
                "suggestWebTimeoutMs": 50,
                "suggestCacheTtlSecs": 0,
                "danmakuCacheTtlSecs": 99999,
                "fastDns": "off",
                "httpTimeoutSecs": 2,
                "proxyUrl": " http://127.0.0.1:7890 ",
                "mediaMetaTtlSecs": 5,
                "unknownFutureOption": true,
                "deviceProfile": {
                    "deviceBrand": "APPLE_TEST",
                    "osVersion": "14"
                }
            }
        }"#;
        let cfg: CoreInitConfig = serde_json::from_str(raw).unwrap();
        let opt = cfg.options;
        assert_eq!(opt.hevc_level_patch, HevcLevelPatchMode::Never);
        assert!(!opt.hevc_level_patch.should_patch());
        assert_eq!(opt.effective_category_max_rounds(), 1);
        assert_eq!(opt.suggest_mode, SuggestMode::App);
        assert_eq!(opt.effective_suggest_web_timeout_ms(), 300);
        assert_eq!(opt.effective_suggest_cache_ttl_secs(), 0);
        assert_eq!(opt.effective_danmaku_cache_ttl_secs(), 3600);
        assert_eq!(opt.fast_dns.as_deref(), Some("off"));
        assert_eq!(opt.effective_http_timeout_secs(), 5);
        assert_eq!(opt.effective_proxy_url(), Some("http://127.0.0.1:7890"));
        assert_eq!(opt.effective_media_meta_ttl_secs(), 10);

        let merged = opt
            .device_profile
            .as_ref()
            .unwrap()
            .apply_to(&default_device_profile());
        assert_eq!(merged.device_brand, "APPLE_TEST");
        assert_eq!(merged.os_version, "14");
        assert_eq!(merged.device_type, default_device_profile().device_type);
    }

    #[test]
    fn is_safe_public_http_url_blocks_ssrf_edge_cases() {
        for bad in [
            "http://0.0.0.0/",
            "http://0.0.0.1/",
            "http://127.0.0.1/",
            "http://100.100.100.200/latest/meta-data",
            "http://169.254.169.254/latest/meta-data",
            "http://198.18.0.1/",
            "http://240.0.0.1/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::127.0.0.1]/",
            "http://[::169.254.169.254]/",
            "http://[64:ff9b::127.0.0.1]/",
            "http://[fec0::1]/",
            "http://localhost:8080/",
            "file:///etc/passwd",
        ] {
            assert!(!is_safe_public_http_url(bad), "should reject {bad}");
        }
        for good in [
            "https://update.pengfei.ink/api/v1/core/check",
            "https://example.com:8443/api/v1/core/check",
            "http://8.8.8.8/",
        ] {
            assert!(is_safe_public_http_url(good), "should allow {good}");
        }
    }
}
