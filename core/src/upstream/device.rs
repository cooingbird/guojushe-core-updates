use crate::config::{default_device_profile, DeviceProfile};
use crate::sign::md5_bytes;
use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
use aes::Aes128;
use flate2::write::GzEncoder;
use flate2::Compression;
use rand::RngCore;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, SET_COOKIE};
use reqwest::{Client, Method};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

type Aes128CbcEnc = cbc::Encryptor<Aes128>;

pub const CONTENT_HOST: &str = "api5-normal-sinfonlinea.fqnovel.com";
pub const CONTENT_HOST2: &str = "api3-normal-sinfonlinea.fqnovel.com";
pub const APP_HOST: &str = "https://api5-normal-sinfonlinea.fqnovel.com";
const DEVICE_REGISTER_URL: &str = "https://log5-applog-lf.fqnovel.com/service/2/device_register/?tt_data=a&cronet_version=8d40f833_2026-03-03&ttnet_version=4.2.243.31-douyin&use_store_region_cookie=1";
const KDF_SALT_HEX: &str = "4dd4c2e6b83162090e52b3c7a6733ba41cb2462b829ab58a196b39db57177524f49baf7f08e8d68d26a72e37c1a95a2f1f05a51892aef2949732b62a38aadd58";
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(6 * 3600);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub iid: String,
    pub cdid: String,
    pub openudid: String,
    pub clientudid: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub egdi: String,
    #[serde(default)]
    pub last_config_time: i64,
}
#[derive(Debug, Clone)]
pub struct HttpResp {
    pub status: u16,
    pub body: Vec<u8>,
    pub cookies: Vec<String>,
    pub location: String,
}

impl HttpResp {
    pub fn json(&self) -> Result<serde_json::Value, String> {
        if self.body.iter().all(|b| b.is_ascii_whitespace()) {
            return Err("empty body".to_string());
        }
        serde_json::from_slice(&self.body).map_err(|e| e.to_string())
    }
}

pub fn build_http_client(timeout_secs: u64) -> Client {
    build_http_client_with_proxy(timeout_secs, None)
}

pub fn build_http_client_with_proxy(timeout_secs: u64, proxy_url: Option<&str>) -> Client {
    let mut builder = Client::builder()
        .dns_resolver(crate::fast_dns::resolver())
        .timeout(Duration::from_secs(timeout_secs))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(32);
    if let Some(raw) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(proxy) = reqwest::Proxy::all(raw) {
            builder = builder.proxy(proxy);
        }
    }
    builder.build().expect("upstream reqwest client")
}

/// 专用于更新检查与安装包下载的 HTTP 客户端：继承代理与 FastDNS 配置，并对每一跳 3xx 重定向做公网地址 SSRF 校验。
pub fn build_safe_update_http_client(timeout_secs: u64, proxy_url: Option<&str>) -> Client {
    let mut builder = Client::builder()
        .dns_resolver(crate::fast_dns::resolver())
        .timeout(Duration::from_secs(timeout_secs))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                return attempt.error("重定向次数过多");
            }
            if !crate::config::is_safe_public_http_url(attempt.url().as_str()) {
                return attempt.error("重定向目标不是合法的公网 http/https 地址");
            }
            attempt.follow()
        }))
        .pool_max_idle_per_host(8);
    if let Some(raw) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(proxy) = reqwest::Proxy::all(raw) {
            builder = builder.proxy(proxy);
        }
    }
    builder.build().expect("updater reqwest client")
}

pub async fn do_request(
    client: &Client,
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
) -> Result<HttpResp, String> {
    let m = match method.to_uppercase().as_str() {
        "POST" => Method::POST,
        "PUT" => Method::PUT,
        "DELETE" => Method::DELETE,
        _ => Method::GET,
    };
    let mut builder = client.request(m, url);
    let mut hmap = HeaderMap::new();
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("Host") {
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            hmap.insert(hn, hv);
        }
    }
    builder = builder.headers(hmap);
    if let Some(b) = body {
        builder = builder.body(b.to_vec());
    }
    let res = builder.send().await.map_err(|e| format!("网络请求失败: {e}"))?;
    let status = res.status().as_u16();
    let location = res
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let cookies: Vec<String> = res
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(|s| s.to_string()))
        .collect();
    let data = res.bytes().await.map_err(|e| format!("读取响应失败: {e}"))?;
    Ok(HttpResp {
        status,
        body: data.to_vec(),
        cookies,
        location,
    })
}

pub fn tt_encrypt(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut rnd = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut rnd);
    let s1 = Sha512::digest(rnd);
    let salt = hex::decode(KDF_SALT_HEX).map_err(|e| e.to_string())?;
    let mut k_in = Vec::with_capacity(64 + salt.len());
    k_in.extend_from_slice(&s1);
    k_in.extend_from_slice(&salt);
    let derived = Sha512::digest(&k_in);

    let dh = Sha512::digest(data);
    let msg_len = 64 + data.len();
    let mut buf = vec![0u8; msg_len + 16];
    buf[..64].copy_from_slice(&dh);
    buf[64..msg_len].copy_from_slice(data);

    let enc = Aes128CbcEnc::new_from_slices(&derived[..16], &derived[16..32])
        .map_err(|e| e.to_string())?
        .encrypt_padded_mut::<Pkcs7>(&mut buf, msg_len)
        .map_err(|e| e.to_string())?;

    let mut out = Vec::with_capacity(6 + 32 + enc.len());
    out.extend_from_slice(&[0x74, 0x63, 0x05, 0x10, 0x00, 0x00]);
    out.extend_from_slice(&rnd);
    out.extend_from_slice(enc);
    Ok(out)
}

pub fn passport_tt_encrypt(plain: &[u8], seed: &[u8; 32]) -> Result<Vec<u8>, String> {
    let mut gz = GzEncoder::new(Vec::new(), Compression::best());
    gz.write_all(plain).map_err(|e| e.to_string())?;
    let mut z = gz.finish().map_err(|e| e.to_string())?;
    if z.len() >= 10 {
        z[..10].copy_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0]);
    }
    let s1 = Sha512::digest(seed);
    let salt = hex::decode(KDF_SALT_HEX).map_err(|e| e.to_string())?;
    let mut k_in = Vec::with_capacity(64 + salt.len());
    k_in.extend_from_slice(&s1);
    k_in.extend_from_slice(&salt);
    let derived = Sha512::digest(&k_in);

    let hash = Sha512::digest(&z);
    let msg_len = 64 + z.len();
    let mut buf = vec![0u8; msg_len + 16];
    buf[..64].copy_from_slice(&hash);
    buf[64..msg_len].copy_from_slice(&z);
    let enc = Aes128CbcEnc::new_from_slices(&derived[..16], &derived[16..32])
        .map_err(|e| e.to_string())?
        .encrypt_padded_mut::<Pkcs7>(&mut buf, msg_len)
        .map_err(|e| e.to_string())?;

    let mut out = Vec::with_capacity(6 + 32 + enc.len());
    out.extend_from_slice(&[0x74, 0x63, 5, 0x10, 0, 0]);
    out.extend_from_slice(seed);
    out.extend_from_slice(enc);
    Ok(out)
}

pub fn passport_tt_decrypt(b: &[u8]) -> Result<Vec<u8>, String> {
    use aes::cipher::{BlockDecryptMut, KeyIvInit as _};
    type Aes128CbcDec = cbc::Decryptor<Aes128>;
    if b.len() < 38 + 80 || b[..6] != [0x74, 0x63, 5, 0x10, 0, 0] || !(b.len() - 38).is_multiple_of(16) {
        return Err("设备注册加密响应无效".to_string());
    }
    let seed = &b[6..38];
    let s1 = Sha512::digest(seed);
    let salt = hex::decode(KDF_SALT_HEX).map_err(|e| e.to_string())?;
    let mut k_in = Vec::with_capacity(64 + salt.len());
    k_in.extend_from_slice(&s1);
    k_in.extend_from_slice(&salt);
    let derived = Sha512::digest(&k_in);

    let mut buf = b[38..].to_vec();
    let p = Aes128CbcDec::new_from_slices(&derived[..16], &derived[16..32])
        .map_err(|e| e.to_string())?
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|_| "设备注册加密响应无效".to_string())?;
    if p.len() < 64 {
        return Err("设备注册加密响应无效".to_string());
    }
    let hash = Sha512::digest(&p[64..]);
    if hash.as_slice() != &p[..64] {
        return Err("设备注册响应校验失败".to_string());
    }
    let mut dec = flate2::read::GzDecoder::new(&p[64..]);
    let mut out = Vec::new();
    std::io::Read::read_to_end(&mut dec, &mut out)
        .map_err(|_| "设备注册响应解压失败".to_string())?;
    Ok(out)
}

struct DeviceState {
    dev: Device,
    last: Option<Instant>,
    fail: Option<Instant>,
}

pub struct DeviceStore {
    path: PathBuf,
    http: Client,
    profile: DeviceProfile,
    state: tokio::sync::Mutex<DeviceState>,
}

impl DeviceStore {
    /// 数据目录（device.json 所在目录），供运行期需要落盘的身份/缓存状态复用。
    pub fn dir(&self) -> PathBuf {
        self.path.parent().map(Path::to_path_buf).unwrap_or_default()
    }

    pub fn new(dir: &Path, http: Client) -> Self {
        Self::new_with_profile(dir, http, default_device_profile())
    }

    pub fn new_with_profile(dir: &Path, http: Client, profile: DeviceProfile) -> Self {
        let path = dir.join("device.json");
        let mut dev = Device::default();
        let mut last = None;
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(d) = serde_json::from_str::<Device>(&raw) {
                if !d.id.is_empty()
                    && !d.iid.is_empty()
                    && d.id != d.iid
                    && !d.cdid.is_empty()
                    && !d.openudid.is_empty()
                    && !d.clientudid.is_empty()
                {
                    if d.last_config_time > 0 {
                        let age = (now_secs() - d.last_config_time).max(0) as u64;
                        last = Instant::now().checked_sub(Duration::from_secs(age));
                    }
                    dev = d;
                }
            }
        }
        Self {
            path,
            http,
            profile,
            state: tokio::sync::Mutex::new(DeviceState {
                dev,
                last,
                fail: None,
            }),
        }
    }

    pub fn profile(&self) -> &DeviceProfile {
        &self.profile
    }

    pub async fn get(&self) -> Result<Device, String> {
        let mut st = self.state.lock().await;
        if st.dev.id.is_empty() {
            if let Some(f) = st.fail {
                if f.elapsed() < Duration::from_secs(30) {
                    return Err("设备注册暂不可用，请稍后重试".to_string());
                }
            }
            match register_device_with_profile(&self.http, None, &self.profile).await {
                Ok(d) => {
                    st.fail = None;
                    st.last = Some(Instant::now());
                    st.dev = d.clone();
                    self.save(&st.dev);
                    return Ok(d);
                }
                Err(e) => {
                    st.fail = Some(Instant::now());
                    return Err(e);
                }
            }
        }
        let need_hb = (st.dev.egdi.is_empty()
            || st.last.map(|l| l.elapsed() >= HEARTBEAT_INTERVAL).unwrap_or(true))
            && st
                .fail
                .map(|f| f.elapsed() >= Duration::from_secs(1800))
                .unwrap_or(true);
        if need_hb {
            if let Ok(d) = register_device_with_profile(&self.http, Some(&st.dev), &self.profile).await {
                if d.id == st.dev.id && d.iid == st.dev.iid {
                    if !d.egdi.is_empty() {
                        st.dev.egdi = d.egdi;
                    }
                    if !d.region.is_empty() {
                        st.dev.region = d.region;
                    }
                    st.fail = None;
                    st.last = Some(Instant::now());
                    st.dev.last_config_time = now_secs();
                    self.save(&st.dev);
                } else {
                    st.fail = Some(Instant::now());
                }
            } else {
                st.fail = Some(Instant::now());
            }
        }
        Ok(st.dev.clone())
    }

    pub async fn refresh(&self) -> bool {
        let mut st = self.state.lock().await;
        if st.dev.id.is_empty()
            || st.last.map(|l| l.elapsed() < HEARTBEAT_INTERVAL).unwrap_or(false)
        {
            return false;
        }
        match register_device_with_profile(&self.http, Some(&st.dev), &self.profile).await {
            Ok(d) if d.id == st.dev.id && d.iid == st.dev.iid => {
                if !d.egdi.is_empty() {
                    st.dev.egdi = d.egdi;
                }
                if !d.region.is_empty() {
                    st.dev.region = d.region;
                }
                st.fail = None;
                st.last = Some(Instant::now());
                st.dev.last_config_time = now_secs();
                self.save(&st.dev);
                true
            }
            _ => {
                st.fail = Some(Instant::now());
                false
            }
        }
    }

    pub async fn adopt(&self, mut dev: Device) {
        if dev.id.is_empty() || dev.iid.is_empty() {
            return;
        }
        let mut st = self.state.lock().await;
        if dev.region.is_empty() {
            dev.region = st.dev.region.clone();
        }
        dev.last_config_time = now_secs();
        st.dev = dev.clone();
        st.last = Some(Instant::now());
        st.fail = None;
        self.save(&st.dev);
    }

    pub async fn reset(&self) {
        let mut st = self.state.lock().await;
        st.dev = Device::default();
        st.last = None;
        st.fail = None;
        let _ = std::fs::remove_file(&self.path);
    }

    fn save(&self, d: &Device) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(d) {
            let tmp = PathBuf::from(format!("{}.tmp", self.path.to_string_lossy()));
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &self.path);
            }
        }
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub async fn register_device(http: &Client, prev: Option<&Device>) -> Result<Device, String> {
    register_device_with_profile(http, prev, &default_device_profile()).await
}

pub async fn register_device_with_profile(
    http: &Client,
    prev: Option<&Device>,
    profile: &DeviceProfile,
) -> Result<Device, String> {
    let now = now_ms();
    let version_code = profile
        .version_code
        .parse::<i64>()
        .map_err(|_| "设备画像版本号无效".to_string())?;
    let os_api = profile
        .os_api
        .parse::<i64>()
        .map_err(|_| "设备画像系统 API 版本无效".to_string())?;
    let density_dpi = profile
        .dpi
        .parse::<i64>()
        .map_err(|_| "设备画像 DPI 无效".to_string())?;
    let display_density = match density_dpi {
        0..=180 => "mdpi",
        181..=260 => "hdpi",
        261..=360 => "xhdpi",
        361..=540 => "xxhdpi",
        _ => "xxxhdpi",
    };
    let (cdid, openudid, clientudid) = match prev {
        Some(p) => (p.cdid.clone(), p.openudid.clone(), p.clientudid.clone()),
        None => (
            Uuid::new_v4().to_string(),
            Uuid::new_v4().simple().to_string()[..16].to_string(),
            Uuid::new_v4().to_string(),
        ),
    };
    let mut header = serde_json::json!({
        "display_name": "红果免费短剧", "update_version_code": version_code, "manifest_version_code": version_code,
        "app_version_minor": "", "aid": 8662, "channel": profile.channel, "package": "com.phoenix.read",
        "app_version": profile.version_name, "version_code": version_code, "sdk_version": "3.7.0-rc.34-fanqie-xiaoshuo",
        "sdk_target_version": 29, "git_hash": "3a88f4e", "os": "Android", "os_version": profile.os_version, "os_api": os_api,
        "device_model": profile.device_type, "device_brand": profile.device_brand, "device_manufacturer": profile.device_manufacturer, "cpu_abi": "arm64-v8a",
        "release_build": "b5e187f", "density_dpi": density_dpi, "display_density": display_density, "resolution": profile.resolution_x(),
        "language": "zh", "timezone": 8, "access": "wifi", "not_request_sender": 0, "carrier": "CHINA MOBILE",
        "mcc_mnc": "46000", "rom": profile.rom_version, "rom_version": profile.rom_version,
        "cdid": cdid, "sig_hash": "56a962410c494bbaf0b58dba20cae56f",
        "openudid": openudid, "clientudid": clientudid, "ipv6_list": [],
        "region": "CN", "tz_name": "Asia/Shanghai", "tz_offset": 28800, "sim_region": "cn",
        "sim_serial_number": [], "oaid_may_support": false, "req_id": Uuid::new_v4().to_string(), "device_platform": "android",
        "custom": {"account_region_src": "fallback", "host_bit": 64, "account_region": "cn", "dragon_device_type": "phone"},
        "pre_installed_channel": "", "apk_first_install_time": now, "is_system_app": 0, "sdk_flavor": "china", "guest_mode": 0,
    });
    if let Some(p) = prev {
        header["device_id"] = serde_json::Value::String(p.id.clone());
        header["install_id"] = serde_json::Value::String(p.iid.clone());
    }
    let payload = serde_json::to_vec(&serde_json::json!({
        "magic_tag": "ss_app_log",
        "header": header,
        "_gen_time": now,
    }))
    .map_err(|e| e.to_string())?;

    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&payload).map_err(|e| e.to_string())?;
    let gz_bytes = gz.finish().map_err(|e| e.to_string())?;
    let body = tt_encrypt(&gz_bytes)?;

    let headers = vec![
        ("User-Agent".into(), profile.ua.clone()),
        ("Content-Type".into(), "application/octet-stream;tt-data=a".into()),
        ("log-encode-type".into(), "gzip".into()),
        ("x-ss-dp".into(), "8662".into()),
        ("x-ss-req-ticket".into(), now.to_string()),
        ("x-vc-bdturing-sdk-version".into(), "4.0.3.cn".into()),
        ("lc".into(), "101".into()),
        ("sdk-version".into(), "2".into()),
        ("passport-sdk-version".into(), "5051452".into()),
        ("x-neptune".into(), "-8|50:51:59:30:40:47:49:39".into()),
        ("x-ss-stub".into(), hex::encode_upper(md5_bytes(&body))),
    ];

    let r = do_request(http, "POST", DEVICE_REGISTER_URL, &headers, Some(&body)).await?;
    let m = r.json().map_err(|_| "设备注册被拒绝".to_string())?;
    let dev = first_str(&m, &["device_id_str", "device_id"]);
    let iid = first_str(&m, &["install_id_str", "install_id"]);
    if dev.is_empty() || iid.is_empty() || dev == "0" {
        return Err("设备注册被拒绝".to_string());
    }
    let mut region = String::new();
    for c in &r.cookies {
        if let Some(rest) = c.split(';').next() {
            if let Some(val) = rest.strip_prefix("store-region=") {
                region = val.to_string();
            }
        }
    }
    let egdi = first_str(&m, &["klink_egdi", "egdi"]);
    activate_registered_device(http, &dev, &iid, profile).await;
    Ok(Device {
        id: dev,
        iid,
        cdid,
        openudid,
        clientudid,
        region,
        egdi,
        last_config_time: now_secs(),
    })
}

async fn activate_registered_device(http: &Client, did: &str, iid: &str, profile: &DeviceProfile) {
    if did.is_empty() || iid.is_empty() {
        return;
    }
    let query = {
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        serializer
            .append_pair("aid", "8662")
            .append_pair("app_name", "novelread")
            .append_pair("channel", &profile.channel)
            .append_pair("device_id", did)
            .append_pair("iid", iid)
            .append_pair("device_platform", "android")
            .append_pair("os", "android")
            .append_pair("version_code", &profile.version_code)
            .append_pair("version_name", &profile.version_name)
            .append_pair("_rticket", &now_ms().to_string());
        serializer.finish()
    };
    let u = format!("https://log5-applog-lf.fqnovel.com/service/2/app_alert_check/?{query}");
    let _ = do_request(http, "GET", &u, &[("User-Agent".into(), profile.ua.clone())], None).await;
}

pub fn jstr(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                n.to_string()
            }
        }
        serde_json::Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

pub fn jnum(v: &serde_json::Value) -> f64 {
    match v {
        serde_json::Value::Number(n) => n.as_f64().unwrap_or(0.0),
        serde_json::Value::String(s) => s.parse::<f64>().unwrap_or(0.0),
        serde_json::Value::Bool(true) => 1.0,
        _ => 0.0,
    }
}

pub fn first_str(m: &serde_json::Value, keys: &[&str]) -> String {
    for k in keys {
        let s = jstr(&m[*k]);
        if !s.is_empty() {
            return s;
        }
    }
    String::new()
}

pub fn nz(a: String, b: String) -> String {
    if !a.is_empty() {
        a
    } else {
        b
    }
}

pub fn img_url(in_url: &str) -> String {
    if in_url.is_empty() {
        return String::new();
    }
    let mut url_str = in_url.to_string();
    if url_str.starts_with("http://") {
        if let Ok(u) = url::Url::parse(&url_str) {
            if let Some(h) = u.host_str() {
                if h.ends_with(".fqnovelpic.com")
                    || h.ends_with(".byteimg.com")
                    || h.ends_with(".snssdk.com")
                    || h.ends_with(".pstatp.com")
                {
                    url_str = format!("https://{}", &url_str[7..]);
                }
            }
        }
    }
    if let Ok(u) = url::Url::parse(&url_str) {
        if let Some(h) = u.host_str() {
            if h.ends_with(".fqnovelpic.com") || h.ends_with(".byteimg.com") {
                for seg in ["/novel-pic/", "/novel-static/"] {
                    if let Some(i) = u.path().find(seg) {
                        let rest = &u.path()[i + seg.len()..];
                        if let Some(id) = rest.split(['~', '.']).next() {
                            if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
                                return format!(
                                    "https://p3-novel.byteimg.com/img{seg}{id}~tplv-noop.jpeg"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    url_str
}

pub fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

pub struct UserJar {
    path: PathBuf,
    jar: Mutex<HashMap<String, String>>,
    /// 退出后置位：拒绝在途请求的 Set-Cookie 把已清除的登录态写回，直到下次登录 set()。
    cleared: AtomicBool,
}

impl UserJar {
    pub fn new(data_dir: &Path) -> Self {
        let path = data_dir.join("session.json");
        // 登录态（上游 cookie）落盘加密；旧明文会在下次写入时自动迁移。
        let jar = crate::secret::read(&path)
            .and_then(|b| serde_json::from_slice::<HashMap<String, String>>(&b).ok())
            .or_else(|| {
                let bak = path.with_extension("json.bak");
                crate::secret::read(&bak)
                    .and_then(|b| serde_json::from_slice::<HashMap<String, String>>(&b).ok())
            })
            .unwrap_or_default();
        Self {
            path,
            jar: Mutex::new(jar),
            cleared: AtomicBool::new(false),
        }
    }

    pub fn logged_in(&self) -> bool {
        let g = self.jar.lock().unwrap();
        g.get("sessionid").map(|s| !s.is_empty()).unwrap_or(false)
            || g.get("sessionid_ss").map(|s| !s.is_empty()).unwrap_or(false)
    }

    /// 登录会话标识（仅用于缓存分桶，不外泄）：换账号/退出后缓存自动失效。
    pub fn session_key(&self) -> String {
        let g = self.jar.lock().unwrap();
        let v = g.get("sessionid").filter(|s| !s.is_empty())
            .or_else(|| g.get("sessionid_ss")).cloned().unwrap_or_default();
        if v.is_empty() { return String::new(); }
        // 简单哈希，避免把原始 session 存进缓存键日志/内存转储
        let mut h: u64 = 0xcbf29ce484222325;
        for b in v.bytes() { h ^= b as u64; h = h.wrapping_mul(0x100000001b3); }
        format!("{h:016x}")
    }

    pub fn cookie_string(&self) -> String {
        let g = self.jar.lock().unwrap();
        let mut keys: Vec<&String> = g.keys().collect();
        keys.sort();
        keys.into_iter()
            .map(|k| format!("{k}={}", g[k]))
            .collect::<Vec<_>>()
            .join("; ")
    }

    pub fn absorb(&self, set_cookies: &[String]) -> bool {
        if self.cleared.load(Ordering::SeqCst) {
            return false;
        }
        let mut changed = false;
        let mut g = self.jar.lock().unwrap();
        for c in set_cookies {
            if let Some(first) = c.split(';').next() {
                if let Some((k, v)) = first.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    if k.is_empty() || v.is_empty() || v.eq_ignore_ascii_case("deleted") {
                        continue;
                    }
                    if g.get(k).map(|x| x.as_str()) != Some(v) {
                        g.insert(k.to_string(), v.to_string());
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.save_locked(&g);
        }
        changed
    }

    pub fn set(&self, jar: HashMap<String, String>) {
        self.cleared.store(false, Ordering::SeqCst);
        let mut g = self.jar.lock().unwrap();
        *g = jar;
        self.save_locked(&g);
    }

    pub fn snapshot(&self) -> HashMap<String, String> {
        self.jar.lock().unwrap().clone()
    }

    pub fn clear(&self) {
        self.cleared.store(true, Ordering::SeqCst);
        let mut g = self.jar.lock().unwrap();
        g.clear();
        // 主文件与 .bak 双写同一份登录态，必须一起删；
        // 只删主文件时冷启动会从 .bak 复活已退出的账号（3.3.36 修复）。
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(self.path.with_extension("json.bak"));
        let _ = std::fs::remove_file(format!("{}.tmp", self.path.to_string_lossy()));
        let _ = std::fs::remove_file(format!(
            "{}.tmp",
            self.path.with_extension("json.bak").to_string_lossy()
        ));
    }

    pub fn days_left(&self) -> i32 {
        let g = self.jar.lock().unwrap();
        let raw = match g.get("sid_guard") {
            Some(s) => s.clone(),
            None => return -1,
        };
        drop(g);
        let decoded = url::form_urlencoded::parse(format!("x={raw}").as_bytes())
            .next()
            .map(|(_, v)| v.into_owned())
            .unwrap_or(raw);
        let parts: Vec<&str> = decoded.split('|').collect();
        if parts.len() >= 3 {
            if let (Ok(a), Ok(b)) = (parts[1].parse::<i64>(), parts[2].parse::<i64>()) {
                let rem = (a + b) - now_secs();
                return (rem / 86400) as i32;
            }
        }
        -1
    }

    fn save_locked(&self, g: &HashMap<String, String>) {
        if let Ok(json) = serde_json::to_vec(g) {
            let _ = crate::secret::write(&self.path, &json);
            let bak = self.path.with_extension("json.bak");
            let _ = crate::secret::write(&bak, &json);
        }
    }
}
