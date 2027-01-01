//! 一次性配对码（含首次配对码）、Link 凭证签发与配对校验。所有 Link 一律平等，没有本机特权身份。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mesh_protocol::LinkInfo;
use mesh_transport::{
    LINK_NAME_MAX_CHARS, NoiseKeypair, PairingPayload, sanitize_relay_url_for_pairing,
};
use subtle::ConstantTimeEq;
use thiserror::Error;
use tokio::sync::{Mutex, RwLock, broadcast};
use uuid::Uuid;

#[path = "auth_cache.rs"]
mod cache;
#[path = "auth_pending.rs"]
mod pending;
#[cfg(test)]
use cache::AUTH_FAIL_LIMIT;
use cache::{FailureLimiter, TokenHashIndex, rate_limit_bucket};
#[cfg(test)]
use pending::NOISE_KEY_REL_PATH;
use pending::{
    PAIRING_LIMIT, PendingCode, PendingCodes, fs_err, load_or_create_keypair, remove_quietly,
    write_local_pair_secret,
};

use crate::ServerError;
use crate::fs_util::{ensure_private_dir, write_private_atomic_mkdir};
use crate::storage::{SqliteStore, StoreError, StoredLink};
use crate::util::{now_ms, random_token, sha256_hex};

const PAIRING_TTL_SECS: i64 = 600;
/// 首次配对码文件（Hub 还没有任何 Link 时生成，仅本机用户可读）。
pub const FIRST_PAIRING_FILE: &str = "pairing.code";
/// 本机运行期直连配对密钥文件（仅 `0o700` 私有目录下的本机同用户可读）。
pub const LOCAL_PAIR_SECRET_REL_PATH: &str = "runtime/local-pair.secret";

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
    #[error("不能撤销当前正在使用的 Link")]
    SelfRevoke,
    #[error("{0}")]
    Storage(String),
}

impl From<StoreError> for AuthError {
    fn from(err: StoreError) -> Self {
        Self::Storage(err.to_string())
    }
}

/// 节点身份、静态 Noise 密钥对、一次性配对码与 Link 凭证。
pub struct AuthService {
    store: Arc<SqliteStore>,
    node_id: String,
    keypair: NoiseKeypair,
    first_code_path: PathBuf,
    local_pair_secret: String,
    pending: Mutex<PendingCodes>,
    auth_failures: Mutex<FailureLimiter>,
    valid_token_hashes: RwLock<TokenHashIndex>,
    links_cache: RwLock<(u64, HashMap<String, LinkInfo>)>,
    write_lock: Mutex<()>,
    revoked_tx: broadcast::Sender<String>,
}

impl AuthService {
    /// 读取或创建 `node_id` 与持久化 Curve25519 静态密钥对（私钥独立落盘于 `secrets/noise.key`，`0o600`）。
    pub async fn open(store: Arc<SqliteStore>, data_dir: &Path) -> Result<Self, ServerError> {
        ensure_private_dir(data_dir).map_err(fs_err)?;
        let node_id = match store.get_meta("node_id").await.map_err(store_err)? {
            Some(id) if !id.is_empty() => id,
            _ => {
                let id = Uuid::new_v4().to_string();
                store.set_meta("node_id", &id).await.map_err(store_err)?;
                id
            }
        };
        let keypair = load_or_create_keypair(data_dir)?;
        let local_pair_secret = random_token();
        write_local_pair_secret(data_dir, &local_pair_secret)?;
        store
            .delete_unconfirmed_links(now_ms() - PAIRING_TTL_SECS * 1000)
            .await
            .map_err(store_err)?;
        let existing_links: HashMap<String, LinkInfo> = store
            .list_links()
            .await
            .map_err(store_err)?
            .into_iter()
            .map(|info| (info.id.clone(), info))
            .collect();
        // 冷启一次性预热全部已配对设备哈希，确保重启后即便中继限流桶被打满，旧配对设备仍永远直通。
        let mut valid_token_hashes = TokenHashIndex::default();
        for (link_id, hash) in store.list_link_token_hashes().await.map_err(store_err)? {
            valid_token_hashes.insert(link_id, hash);
        }
        let (revoked_tx, _) = broadcast::channel(64);
        Ok(Self {
            store,
            node_id,
            keypair,
            first_code_path: data_dir.join(FIRST_PAIRING_FILE),
            local_pair_secret,
            pending: Mutex::new(PendingCodes::default()),
            auth_failures: Mutex::new(FailureLimiter::default()),
            valid_token_hashes: RwLock::new(valid_token_hashes),
            links_cache: RwLock::new((0, existing_links)),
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
            self.pending.lock().await.void_first_codes();
            remove_quietly(&self.first_code_path);
            return Ok(());
        }
        let code = self
            .issue(hub_name, lan_addrs, relay_url, i64::MAX)
            .await
            .map_err(|err| ServerError::Runtime(err.to_string()))?;
        write_private_atomic_mkdir(&self.first_code_path, code.as_bytes()).map_err(fs_err)?;
        tracing::info!(
            path = %self.first_code_path.display(),
            "Hub 还没有任何 Link，已生成首次配对码"
        );
        Ok(())
    }

    /// 生成 10 分钟有效、最多 16 个待用的一次性配对码；传入 `caller_link_id` 时与撤销串行复核有效。
    #[cfg(test)]
    pub async fn create_pairing_code(
        &self,
        hub_name: &str,
        lan_addrs: &[String],
        relay_url: Option<&str>,
    ) -> Result<(String, i64), AuthError> {
        self.create_pairing_code_as(None, hub_name, lan_addrs, relay_url)
            .await
    }

    pub async fn create_pairing_code_as(
        &self,
        caller_link_id: Option<&str>,
        hub_name: &str,
        lan_addrs: &[String],
        relay_url: Option<&str>,
    ) -> Result<(String, i64), AuthError> {
        let expires_at = now_secs() + PAIRING_TTL_SECS;
        let code = self
            .issue_checked(caller_link_id, hub_name, lan_addrs, relay_url, expires_at)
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
        self.issue_checked(None, hub_name, lan_addrs, relay_url, expires_at)
            .await
    }

    async fn issue_checked(
        &self,
        caller_link_id: Option<&str>,
        hub_name: &str,
        lan_addrs: &[String],
        relay_url: Option<&str>,
        expires_at: i64,
    ) -> Result<String, AuthError> {
        if has_forbidden_name_char(hub_name) {
            return Err(AuthError::Invalid(
                "Hub 名称不能包含控制字符或双向文本控制符".into(),
            ));
        }
        // 严格遵循 `write_lock -> links_cache -> pending` 锁序，防死锁且与 `revoke_link` 串行。
        let _write_guard = if caller_link_id.is_some() {
            Some(self.write_lock.lock().await)
        } else {
            None
        };
        if let Some(link_id) = caller_link_id {
            self.link(link_id).await?;
        }
        let now_wall = now_secs();
        let now_mono = tokio::time::Instant::now();
        let mut pending = self.pending.lock().await;
        pending
            .queue
            .retain(|item| !item.is_expired(now_wall, now_mono));
        if pending.queue.len() >= PAIRING_LIMIT {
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
        let first_code_epoch = pending.first_code_epoch;
        let monotonic_deadline = (expires_at != i64::MAX)
            .then(|| now_mono + std::time::Duration::from_secs(PAIRING_TTL_SECS as u64));
        pending.queue.push_back(PendingCode {
            secret,
            expires_at,
            monotonic_deadline,
            first_code_epoch,
        });
        Ok(code)
    }

    /// 核销配对码并签发 Link 凭证（明文仅返回一次，库中仅存哈希；共享中继桶超限时仍允许核销合法一次性码）。
    pub async fn redeem_pairing_code(
        &self,
        peer: &str,
        code: &str,
        link_name: &str,
    ) -> Result<(LinkInfo, String), AuthError> {
        let bucket = format!("pair:{}", rate_limit_bucket(peer));
        let limited = self.check_rate_limit(&bucket).await.is_err();
        // 单 IP / 本机来源超限时直接短路，仅共享中继桶保留核销合法 244-bit 一次性码的能力。
        if limited && bucket != "pair:relay" {
            return Err(AuthError::RateLimited);
        }
        let link_name = match valid_name(link_name) {
            Ok(name) => name,
            Err(err) => {
                self.record_auth_failure(&bucket).await;
                return Err(if limited { AuthError::RateLimited } else { err });
            }
        };
        let expected_pub = self.pub_key_base64();
        let payload = match PairingPayload::decode(code) {
            Ok(p) if p.node_id == self.node_id && ct_eq(&p.hub_pub_key, &expected_pub) => p,
            _ => {
                self.record_auth_failure(&bucket).await;
                return Err(if limited {
                    AuthError::RateLimited
                } else {
                    AuthError::PairingInvalid
                });
            }
        };
        let now_wall = now_secs();
        let now_mono = tokio::time::Instant::now();
        let consumed = {
            let mut pending = self.pending.lock().await;
            let index = pending
                .queue
                .iter()
                .position(|item| ct_eq(&item.secret, &payload.secret));
            let Some(item) = index.and_then(|i| pending.queue.remove(i)) else {
                drop(pending);
                self.record_auth_failure(&bucket).await;
                return Err(if limited {
                    AuthError::RateLimited
                } else {
                    AuthError::PairingInvalid
                });
            };
            if item.is_expired(now_wall, now_mono) {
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
        let persisted = self.persist_new_link(link_name).await;
        self.finish_redeem(consumed, persisted).await
    }

    async fn finish_redeem(
        &self,
        consumed: PendingCode,
        persisted: Result<(LinkInfo, String), StoreError>,
    ) -> Result<(LinkInfo, String), AuthError> {
        match persisted {
            Ok(pair) => Ok(pair),
            Err(err) => {
                // 首次永久配对码回滚前按 fail-closed 复核数据库无 Link 且代次未作废，绝不复活已作废配对码。
                let has_links = if consumed.expires_at == i64::MAX {
                    !matches!(self.store.list_links().await, Ok(list) if list.is_empty())
                } else {
                    false
                };
                self.pending.lock().await.rollback(
                    consumed,
                    now_secs(),
                    tokio::time::Instant::now(),
                    has_links,
                );
                Err(err.into())
            }
        }
    }

    /// 生成平等的新 Link 凭证并落盘、更新内存哈希与缓存，同时清除残留的首次配对码。
    async fn persist_new_link(&self, link_name: String) -> Result<(LinkInfo, String), StoreError> {
        self.reap_unconfirmed(now_ms()).await?;
        let token = random_token();
        let seen = now_ms();
        let info = LinkInfo {
            id: Uuid::new_v4().to_string(),
            name: link_name,
            last_seen_at: 0,
        };
        let hash = token_hash(&token);
        // 落盘与回填缓存受 `write_lock` 串行保护，杜绝并发 `revoke_link` 后把已撤销设备写回缓存幽灵项。
        let _write_guard = self.write_lock.lock().await;
        self.store
            .save_link(&StoredLink {
                info: info.clone(),
                token_hash: hash.clone(),
                paired_at: seen,
            })
            .await?;
        self.valid_token_hashes
            .write()
            .await
            .insert(info.id.clone(), hash);
        self.links_cache
            .write()
            .await
            .1
            .insert(info.id.clone(), info.clone());
        // 在 `write_lock` 内推进首次配对码代次并清空，消除并发写库失败回滚复活 `i64::MAX` 的窗口。
        self.pending.lock().await.void_first_codes();
        drop(_write_guard);
        remove_quietly(&self.first_code_path);
        Ok((info, token))
    }

    /// 按凭证哈希查找已配对 Link：校验格式、命中缓存直通、未命中受来源限流保护。
    pub async fn authenticate(&self, peer: &str, token: &str) -> Result<Principal, AuthError> {
        self.authenticate_with_status(peer, token)
            .await
            .map(|(principal, _)| principal)
    }

    pub(super) async fn authenticate_with_status(
        &self,
        peer: &str,
        token: &str,
    ) -> Result<(Principal, bool), AuthError> {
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
            (guard.epoch, guard.contains_hash(&hash))
        };
        if !in_cache && self.check_rate_limit(&bucket).await.is_err() {
            return Err(AuthError::RateLimited);
        }
        if let Some(link) = self.store.find_link_by_token_hash(&hash).await? {
            let seen_at = now_ms();
            let first = link.info.last_seen_at == 0;
            if first
                && !self
                    .store
                    .confirm_link(&link.info.id, seen_at, seen_at - PAIRING_TTL_SECS * 1000)
                    .await?
            {
                return Err(AuthError::Unauthorized);
            }
            if !in_cache {
                let mut guard = self.valid_token_hashes.write().await;
                if guard.epoch == epoch {
                    guard.insert(link.info.id.clone(), hash);
                }
            }
            // 最近在线时间属于审计元信息，写盘瞬时失败仅告警，不得拒绝合法认证。
            if !first && let Err(err) = self.store.touch_link(&link.info.id, seen_at).await {
                tracing::warn!(
                    link_id = %link.info.id,
                    "更新 Link 最近在线时间失败，已放行合法认证: {err}"
                );
            } else {
                // 仅原地刷新已存在的缓存项，避免并发撤销后回填幽灵项。
                let mut guard = self.links_cache.write().await;
                if let Some(cached) = guard.1.get_mut(&link.info.id) {
                    cached.last_seen_at = cached.last_seen_at.max(seen_at);
                }
            }
            return Ok((
                Principal {
                    link_id: link.info.id,
                },
                first,
            ));
        }
        if in_cache {
            self.valid_token_hashes.write().await.remove_by_hash(&hash);
        }
        self.record_auth_failure(&bucket).await;
        Err(AuthError::Unauthorized)
    }

    async fn check_rate_limit(&self, bucket: &str) -> Result<(), AuthError> {
        if self.auth_failures.lock().await.is_limited(bucket) {
            return Err(AuthError::RateLimited);
        }
        Ok(())
    }

    async fn record_auth_failure(&self, bucket: &str) {
        self.auth_failures.lock().await.record(bucket);
    }

    pub async fn list_links(&self) -> Result<Vec<LinkInfo>, AuthError> {
        self.reap_unconfirmed(now_ms()).await?;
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
        {
            let _guard = self.write_lock.lock().await;
            self.store.rename_link(link_id, &name).await?;
            self.invalidate_link_cache(link_id).await;
        }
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
            self.forget_link(link_id).await;
        }
        Ok(removed)
    }

    async fn forget_link(&self, link_id: &str) {
        self.valid_token_hashes
            .write()
            .await
            .remove_by_link(link_id);
        self.invalidate_link_cache(link_id).await;
        let _ = self.revoked_tx.send(link_id.to_owned());
    }

    /// 订阅被撤销的 Link ID。
    pub fn subscribe_revocations(&self) -> broadcast::Receiver<String> {
        self.revoked_tx.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn revocation_subscribers(&self) -> usize {
        self.revoked_tx.receiver_count()
    }
}

pub(crate) use mesh_transport::has_forbidden_name_char;

fn valid_name(name: &str) -> Result<String, AuthError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > LINK_NAME_MAX_CHARS {
        return Err(AuthError::Invalid(format!(
            "Link 名称需为 1–{LINK_NAME_MAX_CHARS} 个字符"
        )));
    }
    if has_forbidden_name_char(name) {
        return Err(AuthError::Invalid(
            "Link 名称不能包含控制字符或双向文本控制符".into(),
        ));
    }
    Ok(name.to_owned())
}

fn store_err(err: StoreError) -> ServerError {
    ServerError::Storage(err.to_string())
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

fn token_hash(token: &str) -> String {
    sha256_hex(token.as_bytes())
}

fn ct_eq(left: &str, right: &str) -> bool {
    bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

#[cfg(test)]
#[path = "auth_rollback_tests.rs"]
mod rollback_tests;
#[cfg(test)]
#[path = "auth_tests.rs"]
mod tests;
