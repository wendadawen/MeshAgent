//! 一次性配对码（含首次配对码）、Link 凭证签发与配对校验。所有 Link 一律平等，没有本机特权身份。

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mesh_protocol::LinkInfo;
use mesh_transport::{NoiseKeypair, PairingPayload, sanitize_relay_url_for_pairing};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;
use tokio::sync::{Mutex, RwLock, broadcast};
use uuid::Uuid;

use crate::ServerError;
use crate::storage::secrets::{ensure_private_dir, tighten_private_file, write_private_atomic};
use crate::storage::{Store, StoreError, StoredLink};

const PAIRING_TTL_SECS: i64 = 600;
const PAIRING_LIMIT: usize = 16;
const LINK_NAME_MAX_CHARS: usize = 32;
/// 单来源 60 秒滑窗内允许的鉴权/配对码失败上限，按来源隔离防单个异常端连坐正常设备。
const AUTH_FAIL_WINDOW: Duration = Duration::from_secs(60);
const AUTH_FAIL_LIMIT: usize = 24;
const AUTH_FAIL_MAX_BUCKETS: usize = 256;
/// 首次配对码文件（Hub 还没有任何 Link 时生成，仅本机用户可读）。
pub const FIRST_PAIRING_FILE: &str = "pairing.code";
const NOISE_KEY_REL_PATH: &str = "secrets/noise.key";

/// 当前连接的已认证身份。
#[derive(Debug, Clone)]
pub struct Principal {
    pub link_id: String,
}

/// 配对与鉴权错误。
#[derive(Debug, Error)]
pub enum AuthError {
    #[error("配对码无效或已使用")]
    PairingInvalid,
    #[error("配对码已过期")]
    PairingExpired,
    #[error("待使用的配对码已达上限")]
    PairingLimit,
    #[error("认证失败次数过多，请稍后再试")]
    RateLimited,
    #[error("{0}")]
    Invalid(String),
    #[error("凭证无效或已被撤销")]
    Unauthorized,
    #[error("不能踢掉当前正在使用的 Link")]
    SelfRevoke,
    #[error("{0}")]
    Storage(String),
}

impl From<StoreError> for AuthError {
    fn from(err: StoreError) -> Self {
        Self::Storage(err.to_string())
    }
}

struct PendingCode {
    secret: String,
    expires_at: i64,
}

/// 节点身份、静态 Noise 密钥对、一次性配对码与 Link 凭证。
pub struct AuthService {
    store: Arc<dyn Store>,
    node_id: String,
    keypair: NoiseKeypair,
    first_code_path: PathBuf,
    pending: Mutex<VecDeque<PendingCode>>,
    auth_failures: Mutex<HashMap<String, VecDeque<Instant>>>,
    valid_token_hashes: RwLock<(u64, HashSet<String>)>,
    /// 已配对 Link 内存缓存与失活代次，避免每条 RPC 回表查 SQLite 并防并发撤销/改名回填脏数据。
    links_cache: RwLock<(u64, HashMap<String, LinkInfo>)>,
    write_lock: Mutex<()>,
    revoked_tx: broadcast::Sender<String>,
}

impl AuthService {
    /// 读取或创建 `node_id` 与持久化 Curve25519 静态密钥对（私钥独立落盘于 `secrets/noise.key`，`0o600`）。
    pub async fn open(store: Arc<dyn Store>, data_dir: &Path) -> Result<Self, ServerError> {
        ensure_private_dir(data_dir).map_err(store_err)?;
        let node_id = match store.get_meta("node_id").await.map_err(store_err)? {
            Some(id) if !id.is_empty() => id,
            _ => {
                let id = Uuid::new_v4().to_string();
                store.set_meta("node_id", &id).await.map_err(store_err)?;
                id
            }
        };
        let key_path = data_dir.join(NOISE_KEY_REL_PATH);
        let keypair = load_or_create_keypair(&key_path)?;
        let (revoked_tx, _) = broadcast::channel(64);
        Ok(Self {
            store,
            node_id,
            keypair,
            first_code_path: data_dir.join(FIRST_PAIRING_FILE),
            pending: Mutex::new(VecDeque::new()),
            auth_failures: Mutex::new(HashMap::new()),
            valid_token_hashes: RwLock::new((0, HashSet::new())),
            links_cache: RwLock::new((0, HashMap::new())),
            write_lock: Mutex::new(()),
            revoked_tx,
        })
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    pub fn keypair(&self) -> &NoiseKeypair {
        &self.keypair
    }

    pub fn pub_key_base64(&self) -> String {
        self.keypair.public_base64()
    }

    /// Hub 还没有任何 Link 时生成不过期的首次配对码写入首次配对码文件；已有 Link 则清掉残留文件。
    pub async fn issue_first_code(
        &self,
        hub_name: &str,
        lan_addrs: &[String],
        relay_url: Option<&str>,
    ) -> Result<(), ServerError> {
        if !self.store.list_links().await.map_err(store_err)?.is_empty() {
            remove_quietly(&self.first_code_path);
            return Ok(());
        }
        let code = self
            .issue(hub_name, lan_addrs, relay_url, i64::MAX)
            .await
            .map_err(|err| ServerError::Runtime(err.to_string()))?;
        write_private_atomic(&self.first_code_path, code.as_bytes()).map_err(store_err)?;
        tracing::info!(
            path = %self.first_code_path.display(),
            "Hub 还没有任何 Link，已生成首次配对码"
        );
        Ok(())
    }

    /// 生成 10 分钟有效、最多 16 个待用的一次性配对码。
    pub async fn create_pairing_code(
        &self,
        hub_name: &str,
        lan_addrs: &[String],
        relay_url: Option<&str>,
    ) -> Result<(String, i64), AuthError> {
        let expires_at = now_secs() + PAIRING_TTL_SECS;
        let code = self
            .issue(hub_name, lan_addrs, relay_url, expires_at)
            .await?;
        Ok((code, expires_at))
    }

    async fn issue(
        &self,
        hub_name: &str,
        lan_addrs: &[String],
        relay_url: Option<&str>,
        expires_at: i64,
    ) -> Result<String, AuthError> {
        let now = now_secs();
        let mut pending = self.pending.lock().await;
        pending.retain(|item| item.expires_at > now);
        if pending.len() >= PAIRING_LIMIT {
            return Err(AuthError::PairingLimit);
        }
        let secret = random_token();
        let clean_relay = relay_url
            .map(sanitize_relay_url_for_pairing)
            .filter(|u| !u.is_empty());
        let code = PairingPayload {
            version: 1,
            node_id: self.node_id.clone(),
            name: hub_name.to_owned(),
            lan_addrs: lan_addrs.to_vec(),
            relay_url: clean_relay,
            hub_pub_key: self.pub_key_base64(),
            secret: secret.clone(),
            expires_at,
        }
        .encode()
        .map_err(|err| AuthError::Invalid(err.to_string()))?;
        pending.push_back(PendingCode { secret, expires_at });
        Ok(code)
    }

    /// 核销配对码并签发 Link 凭证。明文凭证只返回这一次，库中仅存哈希。
    ///
    /// 超限时无睡眠快拒非法请求，但仍允许核销内存中合法 244-bit 一次性配对码，
    /// 防止共享 `"pair:relay"` 桶被恶意探测永久锁死远端正常配对。
    pub async fn redeem_pairing_code(
        &self,
        peer: &str,
        code: &str,
        link_name: &str,
    ) -> Result<(LinkInfo, String), AuthError> {
        let bucket = format!("pair:{}", rate_limit_bucket(peer));
        let limited = self.check_rate_limit(&bucket).await.is_err();
        let link_name = valid_name(link_name)?;
        let payload = match PairingPayload::decode(code) {
            Ok(p) if p.node_id == self.node_id => p,
            _ => {
                self.record_auth_failure(&bucket).await;
                return Err(if limited {
                    AuthError::RateLimited
                } else {
                    AuthError::PairingInvalid
                });
            }
        };
        let now = now_secs();
        let consumed = {
            let mut pending = self.pending.lock().await;
            let index = pending
                .iter()
                .position(|item| ct_eq(&item.secret, &payload.secret));
            let Some(item) = index.and_then(|i| pending.remove(i)) else {
                drop(pending);
                self.record_auth_failure(&bucket).await;
                return Err(if limited {
                    AuthError::RateLimited
                } else {
                    AuthError::PairingInvalid
                });
            };
            if item.expires_at <= now {
                drop(pending);
                self.record_auth_failure(&bucket).await;
                return Err(if limited {
                    AuthError::RateLimited
                } else {
                    AuthError::PairingExpired
                });
            }
            item
        };
        let token = random_token();
        let seen = now_ms();
        let info = LinkInfo {
            id: Uuid::new_v4().to_string(),
            name: link_name,
            last_seen_at: seen,
        };
        let hash = token_hash(&token);
        if let Err(err) = self
            .store
            .save_link(&StoredLink {
                info: info.clone(),
                token_hash: hash.clone(),
                paired_at: seen,
            })
            .await
        {
            // 落盘失败时回滚待用配对码，避免一次性配对码被静默消耗。
            self.pending.lock().await.push_front(consumed);
            return Err(err.into());
        }
        self.valid_token_hashes.write().await.1.insert(hash);
        self.links_cache
            .write()
            .await
            .1
            .insert(info.id.clone(), info.clone());
        remove_quietly(&self.first_code_path);
        Ok((info, token))
    }

    /// 按凭证哈希查找已配对 Link：
    /// - 先做 64 位十六进制格式校验（零 SHA-256 / 零 SQLite 拦截任意畸形大串）；
    /// - 命中内存有效哈希集合的合法设备永远直通；
    /// - 未命中且限流桶已满时无睡眠快速拒绝，避免 SQLite 洪水或阻塞握手并发槽。
    pub async fn authenticate(&self, peer: &str, token: &str) -> Result<Principal, AuthError> {
        let bucket = format!("auth:{}", rate_limit_bucket(peer));
        let valid_shape = token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit());
        if !valid_shape {
            let limited = self.check_rate_limit(&bucket).await.is_err();
            self.record_auth_failure(&bucket).await;
            return Err(if limited {
                AuthError::RateLimited
            } else {
                AuthError::Unauthorized
            });
        }
        let hash = token_hash(token);
        let (epoch, in_cache) = {
            let guard = self.valid_token_hashes.read().await;
            (guard.0, guard.1.contains(&hash))
        };
        if !in_cache && self.check_rate_limit(&bucket).await.is_err() {
            return Err(AuthError::RateLimited);
        }
        if let Some(link) = self.store.find_link_by_token_hash(&hash).await? {
            if !in_cache {
                let mut guard = self.valid_token_hashes.write().await;
                if guard.0 == epoch {
                    guard.1.insert(hash);
                }
            }
            // 最近在线时间属于审计元信息，写盘瞬时失败仅告警，不得拒绝合法认证。
            if let Err(err) = self.store.touch_link(&link.info.id, now_ms()).await {
                tracing::warn!(
                    link_id = %link.info.id,
                    "更新 Link 最近在线时间失败，已放行合法认证: {err}"
                );
            }
            return Ok(Principal {
                link_id: link.info.id,
            });
        }
        if in_cache {
            self.valid_token_hashes.write().await.1.remove(&hash);
        }
        self.record_auth_failure(&bucket).await;
        Err(AuthError::Unauthorized)
    }

    async fn check_rate_limit(&self, bucket: &str) -> Result<(), AuthError> {
        let mut guard = self.auth_failures.lock().await;
        let now = Instant::now();
        prune_auth_failures(&mut guard, now);
        if guard
            .get(bucket)
            .is_some_and(|queue| queue.len() >= AUTH_FAIL_LIMIT)
        {
            return Err(AuthError::RateLimited);
        }
        Ok(())
    }

    async fn record_auth_failure(&self, bucket: &str) {
        let mut guard = self.auth_failures.lock().await;
        let now = Instant::now();
        prune_auth_failures(&mut guard, now);
        if !guard.contains_key(bucket) && guard.len() >= AUTH_FAIL_MAX_BUCKETS {
            // 优先驱逐未达限流阈值的低频试探桶，绝不让伪造源把正在被限流的活跃攻击桶挤出。
            let victim = guard
                .iter()
                .filter(|(_, q)| q.len() < AUTH_FAIL_LIMIT)
                .min_by_key(|(_, q)| (q.len(), q.back().copied().unwrap_or(now)))
                .or_else(|| {
                    guard
                        .iter()
                        .min_by_key(|(_, q)| q.back().copied().unwrap_or(now))
                })
                .map(|(k, _)| k.clone());
            if let Some(key) = victim {
                guard.remove(&key);
            }
        }
        let q = guard.entry(bucket.to_owned()).or_default();
        if q.len() < AUTH_FAIL_LIMIT {
            q.push_back(now);
        }
    }

    pub async fn list_links(&self) -> Result<Vec<LinkInfo>, AuthError> {
        Ok(self.store.list_links().await?)
    }

    pub async fn link(&self, link_id: &str) -> Result<LinkInfo, AuthError> {
        let epoch = {
            let guard = self.links_cache.read().await;
            if let Some(cached) = guard.1.get(link_id) {
                return Ok(cached.clone());
            }
            guard.0
        };
        let info = self
            .store
            .get_link(link_id)
            .await?
            .ok_or(AuthError::Unauthorized)?;
        self.cache_link_if_epoch(link_id, &info, epoch).await;
        Ok(info)
    }

    async fn cache_link_if_epoch(&self, link_id: &str, info: &LinkInfo, epoch: u64) {
        let mut guard = self.links_cache.write().await;
        if guard.0 == epoch {
            guard.1.insert(link_id.to_owned(), info.clone());
        }
    }

    async fn invalidate_link_cache(&self, link_id: &str) {
        let mut guard = self.links_cache.write().await;
        guard.0 = guard.0.wrapping_add(1);
        guard.1.remove(link_id);
    }

    pub async fn rename_link(&self, link_id: &str, name: &str) -> Result<LinkInfo, AuthError> {
        let name = valid_name(name)?;
        self.store.rename_link(link_id, &name).await?;
        self.invalidate_link_cache(link_id).await;
        self.link(link_id).await
    }

    /// 互撤时串行复核调用方。调用方仍有效且不能撤销自己，故至少保留一台设备。
    pub async fn revoke_link(
        &self,
        caller_link_id: &str,
        link_id: &str,
    ) -> Result<bool, AuthError> {
        if caller_link_id == link_id {
            return Err(AuthError::SelfRevoke);
        }
        let _guard = self.write_lock.lock().await;
        self.link(caller_link_id).await?;
        let removed = self.store.delete_link(link_id).await?;
        if removed {
            let mut guard = self.valid_token_hashes.write().await;
            guard.0 = guard.0.wrapping_add(1);
            guard.1.clear();
            self.invalidate_link_cache(link_id).await;
            let _ = self.revoked_tx.send(link_id.to_owned());
        }
        Ok(removed)
    }

    /// 订阅被撤销的 Link ID。
    pub fn subscribe_revocations(&self) -> broadcast::Receiver<String> {
        self.revoked_tx.subscribe()
    }
}

fn valid_name(name: &str) -> Result<String, AuthError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > LINK_NAME_MAX_CHARS {
        return Err(AuthError::Invalid(format!(
            "Link 名称需为 1–{LINK_NAME_MAX_CHARS} 个字符"
        )));
    }
    Ok(name.to_owned())
}

fn store_err(err: StoreError) -> ServerError {
    ServerError::Storage(err.to_string())
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn random_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn ct_eq(left: &str, right: &str) -> bool {
    bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

fn rate_limit_bucket(peer: &str) -> String {
    let trimmed = peer.trim();
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return sock.ip().to_string();
    }
    // 中继每次建连都会分配新的 `relay:<uuid>`，必须归一到固定中继桶防止无限换桶绕过限流。
    if trimmed.starts_with("relay:") {
        return "relay".to_owned();
    }
    if trimmed.is_empty() {
        "unknown".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn prune_auth_failures(buckets: &mut HashMap<String, VecDeque<Instant>>, now: Instant) {
    buckets.retain(|_, queue| {
        while queue
            .front()
            .is_some_and(|ts| now.duration_since(*ts) >= AUTH_FAIL_WINDOW)
        {
            queue.pop_front();
        }
        !queue.is_empty()
    });
}

/// 从 `secrets/noise.key` (`0o600`) 读取或首次生成静态 Noise 私钥。
fn load_or_create_keypair(key_path: &Path) -> Result<NoiseKeypair, ServerError> {
    match std::fs::read_to_string(key_path) {
        Ok(raw) if !raw.trim().is_empty() => {
            tighten_private_file(key_path).map_err(store_err)?;
            NoiseKeypair::from_private_base64(&raw)
                .map_err(|err| ServerError::Runtime(err.to_string()))
        }
        Ok(_) => Err(ServerError::Runtime("Hub Noise 私钥文件为空".into())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let kp = NoiseKeypair::generate().map_err(|e| ServerError::Runtime(e.to_string()))?;
            write_private_atomic(key_path, kp.private_base64().as_bytes()).map_err(store_err)?;
            Ok(kp)
        }
        Err(err) => Err(ServerError::Runtime(err.to_string())),
    }
}

/// 安静清理首次配对码文件（不存在时视为成功）。
fn remove_quietly(path: &Path) {
    if let Err(err) = std::fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("清理首次配对码文件失败: {err}");
    }
}

#[cfg(test)]
#[path = "auth_tests.rs"]
mod tests;
