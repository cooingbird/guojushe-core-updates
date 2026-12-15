//! 快速 DNS 并发汇总解析与多 IP 延迟优选。
//!
//! 为避免单一国外公共 DNS（如 8.8.8.8）抢答导致 CDN 调度跨网偏航：
//! 1. 优先并发查询国内公共 DNS（阿里 223.5.5.5 / 腾讯 119.29.29.29 / 百度 180.76.76.76），
//!    首包到达后额外等待短暂汇总窗口（150ms）收集去重候选 IP 池；仅当国内全超时才回退海外公共 DNS；
//! 2. 对汇总得到的多个 IPv4 节点并发做 TCP 443 握手测速，将低延迟节点排在前面并按 TTL 缓存；
//! 3. 均失败时自动退回系统 DNS 解析。

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const PRIMARY_SERVERS: &[&str] = &["223.5.5.5:53", "119.29.29.29:53", "180.76.76.76:53"];
const FALLBACK_SERVERS: &[&str] = &["8.8.8.8:53", "1.1.1.1:53"];
const QUERY_TIMEOUT: Duration = Duration::from_millis(2500);
const AGGREGATE_WINDOW: Duration = Duration::from_millis(150);
const TCP_PROBE_TIMEOUT: Duration = Duration::from_millis(1200);
const MIN_TTL: u64 = 60;
const MAX_TTL: u64 = 600;
const MAX_PROBE_IPS: usize = 8;

const MODE_AUTO: u8 = 0;
const MODE_ON: u8 = 1;
const MODE_OFF: u8 = 2;

static DNS_MODE: OnceLock<AtomicU8> = OnceLock::new();

type CacheMap = HashMap<String, (Vec<Ipv4Addr>, Instant)>;

fn mode_cell() -> &'static AtomicU8 {
    DNS_MODE.get_or_init(|| {
        let initial = match std::env::var("LVGUO_FAST_DNS")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "on" | "1" | "true" | "force" => MODE_ON,
            "off" | "0" | "false" | "disabled" => MODE_OFF,
            _ => MODE_AUTO,
        };
        AtomicU8::new(initial)
    })
}

/// 解析模式：`auto`（Android/鸿蒙默认启用，桌面/iOS 尊重系统代理 DNS）、`on`（强制启用）、`off`（强制关闭）。
pub fn set_mode(mode: &str) -> &'static str {
    let val = match mode.trim().to_ascii_lowercase().as_str() {
        "on" | "1" | "true" | "force" => MODE_ON,
        "off" | "0" | "false" | "disabled" => MODE_OFF,
        _ => MODE_AUTO,
    };
    mode_cell().store(val, Ordering::Relaxed);
    get_mode()
}

pub fn get_mode() -> &'static str {
    match mode_cell().load(Ordering::Relaxed) {
        MODE_ON => "on",
        MODE_OFF => "off",
        _ => "auto",
    }
}

pub fn is_active() -> bool {
    match mode_cell().load(Ordering::Relaxed) {
        MODE_ON => true,
        MODE_OFF => false,
        _ => cfg!(any(target_os = "android", target_env = "ohos")),
    }
}

fn cache() -> &'static Mutex<CacheMap> {
    static C: OnceLock<Mutex<CacheMap>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn custom_servers_cell() -> &'static Mutex<Vec<String>> {
    static S: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Vec::new()))
}

/// 设置自定义 FastDNS 上游 DNS 服务器列表（传 `None` 或空数组恢复内置默认梯队）。
pub fn set_custom_servers(servers: Option<&[String]>) {
    let normalized: Vec<String> = servers
        .unwrap_or(&[])
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.contains(':') {
                s.to_string()
            } else {
                format!("{s}:53")
            }
        })
        .collect();
    if let Ok(mut g) = custom_servers_cell().lock() {
        *g = normalized;
    }
    clear_cache();
}

pub fn get_custom_servers() -> Vec<String> {
    custom_servers_cell()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

pub fn clear_cache() {
    if let Ok(mut g) = cache().lock() {
        g.clear();
    }
}

#[derive(Clone, Default)]
pub struct FastResolver;

pub fn resolver() -> Arc<FastResolver> {
    Arc::new(FastResolver)
}

impl Resolve for FastResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            if !is_active() {
                let addrs: Vec<SocketAddr> =
                    tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
                let it: Addrs = Box::new(addrs.into_iter());
                return Ok(it);
            }
            let ips = lookup(&host).await?;
            let addrs: Addrs = Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
            Ok(addrs)
        })
    }
}

async fn resolve_with_tiers(host: &str) -> Option<(Vec<Ipv4Addr>, u64, Vec<String>)> {
    let custom = get_custom_servers();
    if !custom.is_empty() {
        let refs: Vec<&str> = custom.iter().map(String::as_str).collect();
        if let Some(hit) = udp_lookup_pool(host, &refs).await {
            return Some(hit);
        }
    }
    if let Some(hit) = udp_lookup_pool(host, PRIMARY_SERVERS).await {
        return Some(hit);
    }
    udp_lookup_pool(host, FALLBACK_SERVERS).await
}

async fn lookup(host: &str) -> Result<Vec<IpAddr>, Box<dyn std::error::Error + Send + Sync>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![ip]);
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    }
    if let Some((ips, exp)) = cache().lock().unwrap().get(host).cloned() {
        if exp > Instant::now() {
            return Ok(ips.into_iter().map(IpAddr::V4).collect());
        }
    }
    if let Some((ips, ttl, _servers)) = resolve_with_tiers(host).await {
        let ranked = if ips.len() > 1 {
            rank_ips_by_tcp_443(&ips)
                .await
                .into_iter()
                .map(|(ip, _)| ip)
                .collect::<Vec<_>>()
        } else {
            ips
        };
        let ttl = ttl.clamp(MIN_TTL, MAX_TTL);
        cache().lock().unwrap().insert(
            host.to_string(),
            (ranked.clone(), Instant::now() + Duration::from_secs(ttl)),
        );
        return Ok(ranked.into_iter().map(IpAddr::V4).collect());
    }
    let addrs: Vec<IpAddr> = tokio::net::lookup_host((host, 0))
        .await?
        .map(|a| a.ip())
        .collect();
    if addrs.is_empty() {
        return Err(format!("无法解析 {host}").into());
    }
    Ok(addrs)
}

/// 对指定域名执行一次分梯队并发 DNS 汇总 + TCP 443 延迟排序测速并返回明细。
pub async fn probe_host(host: &str) -> Result<Value, String> {
    let clean = host
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .trim();
    if clean.is_empty() {
        return Err("域名不能为空".into());
    }

    let (ips, ttl, servers) = if let Ok(ip) = clean.parse::<Ipv4Addr>() {
        (vec![ip], 0, vec!["literal".to_string()])
    } else if let Some((ips, ttl, srvs)) = resolve_with_tiers(clean).await {
        (ips, ttl.clamp(MIN_TTL, MAX_TTL), srvs)
    } else {
        let sys = tokio::net::lookup_host((clean, 443))
            .await
            .map_err(|e| format!("DNS 解析失败: {e}"))?;
        let mut v4 = Vec::new();
        for addr in sys {
            if let IpAddr::V4(ip) = addr.ip() {
                if !v4.contains(&ip) {
                    v4.push(ip);
                }
            }
        }
        if v4.is_empty() {
            return Err(format!("未能解析出 {clean} 的 IPv4 地址"));
        }
        (v4, MIN_TTL, vec!["system".to_string()])
    };

    let ranked = rank_ips_by_tcp_443(&ips).await;
    if clean.parse::<Ipv4Addr>().is_err() && servers.first().map(String::as_str) != Some("system") {
        let ordered_ips: Vec<Ipv4Addr> = ranked.iter().map(|(ip, _)| *ip).collect();
        cache().lock().unwrap().insert(
            clean.to_string(),
            (ordered_ips, Instant::now() + Duration::from_secs(ttl)),
        );
    }

    let results: Vec<Value> = ranked
        .iter()
        .map(|(ip, lat)| {
            json!({
                "ip": ip.to_string(),
                "latencyMs": lat,
            })
        })
        .collect();
    Ok(json!({
        "host": clean,
        "mode": get_mode(),
        "active": is_active(),
        "server": servers.first().cloned().unwrap_or_default(),
        "servers": servers,
        "ttl": ttl,
        "bestIp": ranked.first().map(|(ip, _)| ip.to_string()).unwrap_or_default(),
        "results": results,
    }))
}

async fn rank_ips_by_tcp_443(ips: &[Ipv4Addr]) -> Vec<(Ipv4Addr, Option<u64>)> {
    let mut uniq = Vec::new();
    for &ip in ips {
        if !uniq.contains(&ip) {
            uniq.push(ip);
        }
        if uniq.len() >= MAX_PROBE_IPS {
            break;
        }
    }
    let mut set = tokio::task::JoinSet::new();
    for (idx, ip) in uniq.iter().copied().enumerate() {
        set.spawn(async move {
            let t0 = Instant::now();
            let res =
                tokio::time::timeout(TCP_PROBE_TIMEOUT, tokio::net::TcpStream::connect((ip, 443)))
                    .await;
            let lat = match res {
                Ok(Ok(_stream)) => Some(t0.elapsed().as_millis() as u64),
                _ => None,
            };
            (idx, ip, lat)
        });
    }
    let mut out = Vec::with_capacity(uniq.len());
    while let Some(res) = set.join_next().await {
        if let Ok(item) = res {
            out.push(item);
        }
    }
    out.sort_by_key(|(idx, _, lat)| match lat {
        Some(ms) => (0u8, *ms, *idx),
        None => (1u8, u64::MAX, *idx),
    });
    out.into_iter().map(|(_, ip, lat)| (ip, lat)).collect()
}

async fn udp_lookup_pool(host: &str, servers: &[&str]) -> Option<(Vec<Ipv4Addr>, u64, Vec<String>)> {
    let query = build_query(host)?;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(Vec<Ipv4Addr>, u64, String)>(servers.len());
    for server in servers {
        let q = query.clone();
        let tx = tx.clone();
        let server = server.to_string();
        tokio::spawn(async move {
            let fut = async {
                let sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await.ok()?;
                sock.send_to(&q, &server).await.ok()?;
                let mut buf = [0u8; 1500];
                loop {
                    let n = sock.recv(&mut buf).await.ok()?;
                    if n >= 2 && buf[0..2] == q[0..2] {
                        return parse_answer(&buf[..n]).map(|(ips, ttl)| (ips, ttl, server.clone()));
                    }
                }
            };
            if let Ok(Some(r)) = tokio::time::timeout(QUERY_TIMEOUT, fut).await {
                let _ = tx.send(r).await;
            }
        });
    }
    drop(tx);

    let first = tokio::time::timeout(QUERY_TIMEOUT + Duration::from_millis(100), rx.recv())
        .await
        .ok()
        .flatten()?;

    let mut merged_ips = Vec::new();
    let mut min_ttl = first.1;
    let mut responding_servers = Vec::new();

    merge_dns_batch(first.0, first.1, first.2, &mut merged_ips, &mut min_ttl, &mut responding_servers);

    // 首包到达后，给同梯队其它节点短暂汇聚窗口，收集去重更多就近 CDN 候选 IP
    let deadline = Instant::now() + AGGREGATE_WINDOW;
    while responding_servers.len() < servers.len() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        match tokio::time::timeout(rem, rx.recv()).await {
            Ok(Some((ips, ttl, srv))) => {
                merge_dns_batch(ips, ttl, srv, &mut merged_ips, &mut min_ttl, &mut responding_servers);
            }
            _ => break,
        }
    }

    if merged_ips.is_empty() {
        None
    } else {
        Some((merged_ips, min_ttl, responding_servers))
    }
}

fn merge_dns_batch(
    ips: Vec<Ipv4Addr>,
    ttl: u64,
    srv: String,
    merged_ips: &mut Vec<Ipv4Addr>,
    min_ttl: &mut u64,
    responding_servers: &mut Vec<String>,
) {
    for ip in ips {
        if !merged_ips.contains(&ip) {
            merged_ips.push(ip);
        }
    }
    *min_ttl = (*min_ttl).min(ttl);
    if !responding_servers.contains(&srv) {
        responding_servers.push(srv);
    }
}

fn build_query(host: &str) -> Option<Vec<u8>> {
    let id: u16 =
        (Instant::now().elapsed().as_nanos() as u16) ^ (std::process::id() as u16) ^ rand_u16();
    let mut q = Vec::with_capacity(32 + host.len());
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in host.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 1, 0, 1]);
    Some(q)
}

fn rand_u16() -> u16 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0),
    );
    h.finish() as u16
}

fn skip_name(b: &[u8], mut i: usize) -> Option<usize> {
    loop {
        let l = *b.get(i)? as usize;
        if l == 0 {
            return Some(i + 1);
        }
        if l & 0xC0 == 0xC0 {
            return Some(i + 2);
        }
        i += 1 + l;
    }
}

fn parse_answer(b: &[u8]) -> Option<(Vec<Ipv4Addr>, u64)> {
    if b.len() < 12 || b[3] & 0x0F != 0 {
        return None;
    }
    let qd = u16::from_be_bytes([b[4], b[5]]) as usize;
    let an = u16::from_be_bytes([b[6], b[7]]) as usize;
    let mut i = 12;
    for _ in 0..qd {
        i = skip_name(b, i)? + 4;
    }
    let mut ips = Vec::new();
    let mut ttl = MAX_TTL;
    for _ in 0..an {
        i = skip_name(b, i)?;
        let h = b.get(i..i + 10)?;
        let typ = u16::from_be_bytes([h[0], h[1]]);
        let t = u32::from_be_bytes([h[4], h[5], h[6], h[7]]) as u64;
        let len = u16::from_be_bytes([h[8], h[9]]) as usize;
        i += 10;
        let data = b.get(i..i + len)?;
        if typ == 1 && len == 4 {
            ips.push(Ipv4Addr::new(data[0], data[1], data[2], data[3]));
            ttl = ttl.min(t);
        }
        i += len;
    }
    if ips.is_empty() {
        None
    } else {
        Some((ips, ttl))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_query_encodes_labels_correctly() {
        let q = build_query("example.fqnovel.com").expect("valid query");
        assert_eq!(&q[2..12], &[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(q[12], 7);
        assert_eq!(&q[13..20], b"example");
        assert_eq!(q[20], 7);
        assert_eq!(&q[21..28], b"fqnovel");
        assert_eq!(q[28], 3);
        assert_eq!(&q[29..32], b"com");
        assert_eq!(&q[32..37], &[0, 0, 1, 0, 1]);
    }

    #[test]
    fn parse_answer_extracts_ipv4_and_min_ttl() {
        let pkt = vec![
            0x12, 0x34, 0x81, 0x80, 0x00, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00,
            0x01, b'a', 0x01, b'b', 0x00, 0x00, 0x01, 0x00, 0x01,
            0xC0, 0x0C, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 180, 0x00, 0x04, 1, 2, 3, 4,
            0xC0, 0x0C, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 90, 0x00, 0x04, 5, 6, 7, 8,
        ];
        let (ips, ttl) = parse_answer(&pkt).expect("valid dns answer");
        assert_eq!(ips, vec![Ipv4Addr::new(1, 2, 3, 4), Ipv4Addr::new(5, 6, 7, 8)]);
        assert_eq!(ttl, 90);
    }

    #[test]
    fn mode_roundtrip() {
        let prev = get_mode();
        assert_eq!(set_mode("on"), "on");
        assert!(is_active());
        assert_eq!(set_mode("off"), "off");
        assert!(!is_active());
        set_mode(prev);
    }
}
