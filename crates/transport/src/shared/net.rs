//! IP 归一化、URL 百分比解码与重连退避抖动工具。

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::watch;

#[cfg(feature = "full")]
use std::collections::hash_map::RandomState;
#[cfg(feature = "full")]
use std::hash::{BuildHasher, Hasher};
#[cfg(feature = "full")]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "full")]
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MAX_RELAY_ID_LEN: usize = 128;

/// 校验中继节点/连接编号：长度在 `1..=128` 字节且全部为 ASCII 可见字符。
pub fn is_valid_relay_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_RELAY_ID_LEN && id.bytes().all(|b| b.is_ascii_graphic())
}

/// 将 IPv4-mapped IPv6 地址还原为纯 IPv4，其余地址保持不变。
pub fn unmap_ipv4(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// 归一化限流 IP 键：IPv4-mapped IPv6 还原为 IPv4，IPv6 按 `/64` 网段聚合以防 `/128` 轮换绕过。
pub fn normalize_ip(ip: IpAddr) -> IpAddr {
    match unmap_ipv4(ip) {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
    }
}

/// 百分比解码查询参数片段（兼容 `%XX` 十六进制字节，非法 UTF-8 替换为 U+FFFD）。
pub fn percent_decode(raw: &str) -> String {
    String::from_utf8_lossy(&percent_decode_bytes(raw)).into_owned()
}

/// 严格百分比解码：遇到非法 UTF-8 字节序列（如 `%FF%FE`）立即返回错误，避免有损替换放行脏输入。
pub fn percent_decode_strict(raw: &str) -> Result<String, &'static str> {
    String::from_utf8(percent_decode_bytes(raw)).map_err(|_| "包含非法 UTF-8 百分比编码")
}

fn percent_decode_bytes(raw: &str) -> Vec<u8> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 等待 `watch::Receiver<bool>` 变为 `true`；收到 `true` 返回 `true`，发送端关闭返回 `false`。
pub async fn wait_watch_true(rx: &mut watch::Receiver<bool>) -> bool {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            return false;
        }
    }
    true
}

/// 按归一化 IP 统计并发活跃计数的轻量化限额表（无 `.await` 短锁，配对 RAII 租约自动清理归零项）。
#[derive(Clone, Default)]
pub struct PerIpCounter {
    counts: Arc<StdMutex<HashMap<IpAddr, usize>>>,
}

/// `PerIpCounter` 颁发的单连接并发计数租约：析构时自动扣减并在归零后移除表项。
pub struct PerIpPermit {
    ip: IpAddr,
    counts: Arc<StdMutex<HashMap<IpAddr, usize>>>,
}

impl Drop for PerIpPermit {
    fn drop(&mut self) {
        let mut map = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = map.get_mut(&self.ip) {
            if *count <= 1 {
                map.remove(&self.ip);
            } else {
                *count -= 1;
            }
        }
    }
}

impl PerIpCounter {
    /// 创建空的单 IP 并发计数表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 按归一化 IP 申请并发名额：当前计数达到 `limit` 时返回 `None`，否则加一并返回 RAII 租约。
    pub fn try_acquire(&self, raw_ip: IpAddr, limit: usize) -> Option<PerIpPermit> {
        let ip = normalize_ip(raw_ip);
        let mut map = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(ip).or_insert(0);
        if *entry >= limit {
            return None;
        }
        *entry += 1;
        Some(PerIpPermit {
            ip,
            counts: Arc::clone(&self.counts),
        })
    }

    /// 仅对非回环地址执行单 IP 并发限制：回环地址直接豁免返回 `Ok(None)`，超限返回 `Err`。
    pub fn try_acquire_non_loopback(
        &self,
        raw_ip: IpAddr,
        limit: usize,
    ) -> Result<Option<PerIpPermit>, &'static str> {
        if unmap_ipv4(raw_ip).is_loopback() {
            return Ok(None);
        }
        self.try_acquire(raw_ip, limit)
            .map(Some)
            .ok_or("too many concurrent connections")
    }
}

/// 抖动下限（千分比）：`0.75 * base`。
#[cfg(feature = "full")]
const JITTER_MIN_PERMILLE: u64 = 750;
/// 抖动区间宽度（千分比）：覆盖 `750..=1250`，即 `±25%`。
#[cfg(feature = "full")]
const JITTER_SPAN_PERMILLE: u64 = 501;
/// 递增序号确保同一纳秒内的连续采样依然分散。
#[cfg(feature = "full")]
static JITTER_SEQ: AtomicU64 = AtomicU64::new(0);

/// 对重连基准退避时长施加 `±25%` 随机抖动，结果严格限制在 `[0, max]` 内，防止断网恢复惊群。
#[cfg(feature = "full")]
pub fn jitter_backoff(base: Duration, max: Duration) -> Duration {
    let mut hasher = RandomState::new().build_hasher();
    let seq = JITTER_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    hasher.write_u64(seq);
    hasher.write_u128(nanos);
    jitter_backoff_with_sample(base, max, hasher.finish())
}

#[cfg(feature = "full")]
fn jitter_backoff_with_sample(base: Duration, max: Duration, sample: u64) -> Duration {
    if base.is_zero() || max.is_zero() {
        return Duration::ZERO;
    }
    let clamped = base.min(max);
    let factor = JITTER_MIN_PERMILLE + (sample % JITTER_SPAN_PERMILLE);
    let jittered_nanos = clamped.as_nanos().saturating_mul(u128::from(factor)) / 1000;
    let final_nanos = jittered_nanos.min(max.as_nanos());
    let secs = u64::try_from(final_nanos / 1_000_000_000).unwrap_or(u64::MAX);
    let subsec = u32::try_from(final_nanos % 1_000_000_000).unwrap_or(0);
    Duration::new(secs, subsec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn ip_normalization_unmaps_v4_and_aggregates_v6_prefix() {
        let mapped: IpAddr = "::ffff:192.168.1.9".parse().expect("mapped v6");
        let v4 = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 9));
        assert_eq!(unmap_ipv4(mapped), v4);
        assert_eq!(normalize_ip(mapped), v4);

        let v6: IpAddr = "2001:db8:abcd:0012:dead:beef:1:2".parse().expect("v6");
        let expected_v6: IpAddr = "2001:db8:abcd:0012::".parse().expect("v6 /64");
        assert_eq!(normalize_ip(v6), expected_v6);
    }

    #[test]
    fn percent_decode_decodes_hex_and_preserves_invalid_escapes() {
        assert_eq!(percent_decode("hub%2D1%20test"), "hub-1 test");
        assert_eq!(percent_decode("%74oken"), "token");
        assert_eq!(percent_decode("bad%ZZ%2"), "bad%ZZ%2");
        assert_eq!(percent_decode_strict("%74oken"), Ok("token".to_owned()));
        assert!(percent_decode_strict("%FF%FE").is_err());
    }

    #[test]
    fn relay_id_validation_enforces_length_and_ascii_graphic() {
        assert!(is_valid_relay_id("hub-1"));
        assert!(is_valid_relay_id(&"a".repeat(MAX_RELAY_ID_LEN)));
        assert!(!is_valid_relay_id(""));
        assert!(!is_valid_relay_id("hub 1"));
        assert!(!is_valid_relay_id("hub\n1"));
        assert!(!is_valid_relay_id("节点"));
        assert!(!is_valid_relay_id(&"a".repeat(MAX_RELAY_ID_LEN + 1)));
    }

    #[test]
    fn per_ip_counter_enforces_limit_normalizes_ipv6_and_exempts_loopback() {
        let counter = PerIpCounter::new();
        for lo in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            "::ffff:127.0.0.1".parse().expect("mapped lo"),
            "::1".parse().expect("v6 lo"),
        ] {
            assert!(
                counter
                    .try_acquire_non_loopback(lo, 1)
                    .expect("loopback exempt")
                    .is_none()
            );
        }

        let ip1: IpAddr = "2001:db8:abcd:0012::1".parse().expect("v6 1");
        let ip2: IpAddr = "2001:db8:abcd:0012::2".parse().expect("v6 2");
        let p1 = counter.try_acquire(ip1, 2).expect("p1");
        let p2 = counter.try_acquire(ip2, 2).expect("p2");
        assert!(counter.try_acquire(ip1, 2).is_none());
        drop(p1);
        let p3 = counter.try_acquire(ip2, 2).expect("p3 after drop");
        drop(p2);
        drop(p3);
        assert!(counter.counts.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn wait_watch_true_handles_true_and_closed_sender() {
        let (tx, mut rx) = watch::channel(false);
        let task = tokio::spawn(async move { wait_watch_true(&mut rx).await });
        tx.send_replace(true);
        assert!(task.await.expect("join"));

        let (tx2, mut rx2) = watch::channel(false);
        let task2 = tokio::spawn(async move { wait_watch_true(&mut rx2).await });
        drop(tx2);
        assert!(!task2.await.expect("join"));
    }

    #[cfg(feature = "full")]
    #[test]
    fn jitter_backoff_stays_within_bounds_and_varies() {
        let max = Duration::from_secs(30);
        let base = Duration::from_secs(4);
        assert_eq!(
            jitter_backoff_with_sample(base, max, 0),
            Duration::from_secs(3)
        );
        assert_eq!(
            jitter_backoff_with_sample(base, max, 250),
            Duration::from_secs(4)
        );
        assert_eq!(
            jitter_backoff_with_sample(base, max, 500),
            Duration::from_secs(5)
        );
        assert_eq!(
            jitter_backoff_with_sample(max, max, 0),
            Duration::from_millis(22_500)
        );
        assert_eq!(jitter_backoff_with_sample(max, max, 500), max);
        assert_eq!(jitter_backoff(Duration::ZERO, max), Duration::ZERO);
        assert_eq!(jitter_backoff(base, Duration::ZERO), Duration::ZERO);

        let mut min_d = Duration::MAX;
        let mut max_d = Duration::ZERO;
        for _ in 0..64 {
            let d = jitter_backoff(Duration::from_secs(10), max);
            assert!(d >= Duration::from_millis(7_500) && d <= Duration::from_millis(12_500));
            min_d = min_d.min(d);
            max_d = max_d.max(d);
        }
        assert!(max_d > min_d, "连续采样应产生分散抖动区间");
    }
}
