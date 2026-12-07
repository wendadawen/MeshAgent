//! 一次性配对码（含首次配对码）、Link 凭证签发与分级鉴权。所有 Link 一律平等，没有本机特权身份。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mesh_protocol::{Command, ErrorCode, ErrorPayload, LinkInfo, LinkLevel, PairingPayload};
use mesh_transport::{NoiseKeypair, sanitize_relay_url_for_pairing};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::{Mutex, broadcast};
use uuid::Uuid;

use crate::ServerError;
use crate::storage::secrets::{ensure_private_dir, tighten_private_file, write_private_atomic};
use crate::storage::{Store, StoreError, StoredLink};

const PAIRING_TTL_SECS: i64 = 600;
const PAIRING_LIMIT: usize = 16;
const LINK_NAME_MAX_CHARS: usize = 32;
/// 60 秒滑窗内允许的鉴权/配对码失败上限，防止未认证连接高频撞库。
const AUTH_FAIL_WINDOW: Duration = Duration::from_secs(60);
const AUTH_FAIL_LIMIT: usize = 24;
/// 首次配对码文件（Hub 还没有任何 Link 时生成，仅本机用户可读）。
pub const FIRST_PAIRING_FILE: &str = "pairing.code";
const NOISE_KEY_REL_PATH: &str = "secrets/noise.key";

/// 当前连接的已认证身份。
#[derive(Debug, Clone)]
pub struct Principal {
    pub link_id: String,
    pub level: LinkLevel,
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
    #[error("{0}")]
    Invalid(String),
    #[error("未找到指定 Link: {0}")]
    NotFound(String),
    #[error("凭证无效或已被撤销")]
    Unauthorized,
    #[error("不能踢掉当前正在使用的 Link")]
    SelfRevoke,
    #[error("最后一个管理员 Link 不能降级或被踢下线")]
    LastAdmin,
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
    level: LinkLevel,
    expires_at: i64,
}

/// 节点身份、静态 Noise 密钥对、一次性配对码与 Link 凭证。
pub struct AuthService {
    store: Arc<dyn Store>,
    node_id: String,
    keypair: NoiseKeypair,
    first_code_path: PathBuf,
    pending: Mutex<VecDeque<PendingCode>>,
    auth_failures: Mutex<VecDeque<Instant>>,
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
        let keypair = load_or_migrate_keypair(&key_path, store.as_ref()).await?;
        let (revoked_tx, _) = broadcast::channel(64);
        Ok(Self {
            store,
            node_id,
            keypair,
            first_code_path: data_dir.join(FIRST_PAIRING_FILE),
            pending: Mutex::new(VecDeque::new()),
            auth_failures: Mutex::new(VecDeque::new()),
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

    /// Hub 还没有任何 Link 时生成不过期的管理员配对码写入首次配对码文件；已有 Link 则清掉残留文件。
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
            .issue(LinkLevel::Admin, hub_name, lan_addrs, relay_url, i64::MAX)
            .await
            .map_err(|err| ServerError::Runtime(err.to_string()))?;
        write_private(&self.first_code_path, &code)?;
        tracing::info!(
            path = %self.first_code_path.display(),
            "Hub 还没有任何 Link，已生成首次配对码"
        );
        Ok(())
    }

    /// 生成 10 分钟有效、最多 16 个待用的一次性配对码。
    pub async fn create_pairing_code(
        &self,
        level: LinkLevel,
        hub_name: &str,
        lan_addrs: &[String],
        relay_url: Option<&str>,
    ) -> Result<(String, i64), AuthError> {
        let expires_at = now_secs() + PAIRING_TTL_SECS;
        let code = self
            .issue(level, hub_name, lan_addrs, relay_url, expires_at)
            .await?;
        Ok((code, expires_at))
    }

    async fn issue(
        &self,
        level: LinkLevel,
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
        pending.push_back(PendingCode {
            secret,
            level,
            expires_at,
        });
        Ok(code)
    }

    /// 核销配对码并签发 Link 凭证。明文凭证只返回这一次，库中仅存哈希。
    pub async fn redeem_pairing_code(
        &self,
        code: &str,
        link_name: &str,
    ) -> Result<(LinkInfo, String), AuthError> {
        self.check_rate_limit().await?;
        let link_name = valid_name(link_name)?;
        let payload = match PairingPayload::decode(code) {
            Ok(p) if p.node_id == self.node_id => p,
            _ => {
                self.record_auth_failure().await;
                return Err(AuthError::PairingInvalid);
            }
        };
        let now = now_secs();
        let level = {
            let mut pending = self.pending.lock().await;
            let index = pending
                .iter()
                .position(|item| ct_eq(&item.secret, &payload.secret));
            let Some(item) = index.and_then(|i| pending.remove(i)) else {
                drop(pending);
                self.record_auth_failure().await;
                return Err(AuthError::PairingInvalid);
            };
            if item.expires_at <= now {
                drop(pending);
                self.record_auth_failure().await;
                return Err(AuthError::PairingExpired);
            }
            item.level
        };
        let token = random_token();
        let seen = now_ms();
        let info = LinkInfo {
            id: Uuid::new_v4().to_string(),
            name: link_name,
            level,
            paired_at: seen,
            last_seen_at: seen,
        };
        self.store
            .save_link(&StoredLink {
                info: info.clone(),
                token_hash: token_hash(&token),
            })
            .await?;
        remove_quietly(&self.first_code_path);
        Ok((info, token))
    }

    /// 按凭证哈希查找已配对 Link。
    pub async fn authenticate(&self, token: &str) -> Result<Principal, AuthError> {
        self.check_rate_limit().await?;
        let Some(link) = self
            .store
            .find_link_by_token_hash(&token_hash(token))
            .await?
        else {
            self.record_auth_failure().await;
            return Err(AuthError::Unauthorized);
        };
        self.store.touch_link(&link.info.id, now_ms()).await?;
        Ok(Principal {
            link_id: link.info.id,
            level: link.info.level,
        })
    }

    async fn check_rate_limit(&self) -> Result<(), AuthError> {
        let mut guard = self.auth_failures.lock().await;
        let now = Instant::now();
        while guard
            .front()
            .is_some_and(|ts| now.duration_since(*ts) >= AUTH_FAIL_WINDOW)
        {
            guard.pop_front();
        }
        if guard.len() >= AUTH_FAIL_LIMIT {
            return Err(AuthError::Invalid("认证失败次数过多，请稍后再试".into()));
        }
        Ok(())
    }

    async fn record_auth_failure(&self) {
        let mut guard = self.auth_failures.lock().await;
        guard.push_back(Instant::now());
    }

    pub async fn list_links(&self) -> Result<Vec<LinkInfo>, AuthError> {
        Ok(self.store.list_links().await?)
    }

    pub async fn link(&self, link_id: &str) -> Result<LinkInfo, AuthError> {
        self.list_links()
            .await?
            .into_iter()
            .find(|link| link.id == link_id)
            .ok_or(AuthError::Unauthorized)
    }

    pub async fn rename_link(&self, link_id: &str, name: &str) -> Result<LinkInfo, AuthError> {
        let name = valid_name(name)?;
        self.store.rename_link(link_id, &name).await?;
        self.link(link_id).await
    }

    /// 调整指定 Link 的权限级别；禁止降级最后一个管理员。
    pub async fn update_link_level(
        &self,
        link_id: &str,
        level: LinkLevel,
    ) -> Result<LinkInfo, AuthError> {
        let _guard = self.write_lock.lock().await;
        let links = self.list_links().await?;
        let Some(target) = links.iter().find(|link| link.id == link_id) else {
            return Err(AuthError::NotFound(link_id.to_owned()));
        };
        if target.level == LinkLevel::Admin && level != LinkLevel::Admin {
            let admins = links
                .iter()
                .filter(|link| link.level == LinkLevel::Admin)
                .count();
            if admins <= 1 {
                return Err(AuthError::LastAdmin);
            }
        }
        self.store.update_link_level(link_id, level).await?;
        self.link(link_id).await
    }

    /// 撤销 Link 凭证；禁止撤销当前自身 Link 或最后一个管理员，避免误锁死 Hub。
    pub async fn revoke_link(
        &self,
        caller_link_id: &str,
        link_id: &str,
    ) -> Result<bool, AuthError> {
        if caller_link_id == link_id {
            return Err(AuthError::SelfRevoke);
        }
        let _guard = self.write_lock.lock().await;
        let links = self.list_links().await?;
        let Some(target) = links.iter().find(|link| link.id == link_id) else {
            return Ok(false);
        };
        let admins = links
            .iter()
            .filter(|link| link.level == LinkLevel::Admin)
            .count();
        if target.level == LinkLevel::Admin && admins == 1 {
            return Err(AuthError::LastAdmin);
        }
        let removed = self.store.delete_link(link_id).await?;
        if removed {
            let _ = self.revoked_tx.send(link_id.to_owned());
        }
        Ok(removed)
    }

    /// 订阅 Link 撤销通知，使在线的被踢 Link 立刻断开。
    pub fn subscribe_revocations(&self) -> broadcast::Receiver<String> {
        self.revoked_tx.subscribe()
    }
}

/// 按 Link 权限级别限制指令。未持有凭证的连接不走这里。
pub fn authorize(principal: &Principal, command: &Command) -> Result<(), ErrorPayload> {
    if principal.level < min_level(command) {
        Err(ErrorCode::Forbidden.into())
    } else {
        Ok(())
    }
}

/// 判断指令是否需要管理级权限。
pub fn requires_admin(command: &Command) -> bool {
    min_level(command) == LinkLevel::Admin
}

fn min_level(command: &Command) -> LinkLevel {
    match command {
        Command::CreatePairingCode { .. }
        | Command::ListLinks
        | Command::RevokeLink { .. }
        | Command::UpdateLinkLevel { .. }
        | Command::StopHub
        | Command::UpdateHubSettings { .. }
        | Command::SaveAccount { .. }
        | Command::DeleteAccount { .. }
        | Command::TestProxy { .. }
        | Command::SleepIdleSessions => LinkLevel::Admin,
        Command::CreateSession { .. }
        | Command::SwitchSessionAgent { .. }
        | Command::SendMessage { .. }
        | Command::PromoteQueuedMessage { .. }
        | Command::CancelQueuedMessage { .. }
        | Command::InterruptSession { .. }
        | Command::RespondApproval { .. }
        | Command::RespondQuestion { .. }
        | Command::SetSessionModel { .. }
        | Command::SetSessionPermission { .. }
        | Command::RenameSession { .. }
        | Command::ArchiveSession { .. }
        | Command::CompactSession { .. }
        | Command::ClearSession { .. }
        | Command::ListProcesses
        | Command::WakeSession { .. }
        | Command::SleepSession { .. }
        | Command::Ping
        | Command::ServerInfo
        | Command::GetHubSettings
        | Command::RedeemPairingCode { .. }
        | Command::CurrentLink
        | Command::RenameCurrentLink { .. }
        | Command::ListProviders { .. }
        | Command::ListAccounts
        | Command::ProbeAccountQuotas { .. }
        | Command::ListDirs { .. }
        | Command::ListSessions { .. }
        | Command::GetSession { .. }
        | Command::EventsSince { .. } => LinkLevel::Write,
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
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// 优先从 `secrets/noise.key` (`0o600`) 读取私钥；兼容平滑迁移历史 `meta.noise_private_key` 并清库。
async fn load_or_migrate_keypair(
    key_path: &Path,
    store: &dyn Store,
) -> Result<NoiseKeypair, ServerError> {
    match std::fs::read_to_string(key_path) {
        Ok(raw) if !raw.trim().is_empty() => {
            tighten_private_file(key_path).map_err(store_err)?;
            NoiseKeypair::from_private_base64(&raw)
                .map_err(|err| ServerError::Runtime(err.to_string()))
        }
        Ok(_) => Err(ServerError::Runtime("Hub Noise 私钥文件为空".into())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let legacy = store
                .get_meta("noise_private_key")
                .await
                .map_err(store_err)?;
            let kp = match legacy {
                Some(raw) if !raw.trim().is_empty() => NoiseKeypair::from_private_base64(&raw)
                    .map_err(|e| ServerError::Runtime(e.to_string()))?,
                _ => NoiseKeypair::generate().map_err(|e| ServerError::Runtime(e.to_string()))?,
            };
            write_private_atomic(key_path, kp.private_base64().as_bytes()).map_err(store_err)?;
            let _ = store.set_meta("noise_private_key", "").await;
            Ok(kp)
        }
        Err(err) => Err(ServerError::Runtime(err.to_string())),
    }
}

/// 以仅本机用户可读写的权限原子落盘首次配对码文件。
fn write_private(path: &Path, contents: &str) -> Result<(), ServerError> {
    write_private_atomic(path, contents.as_bytes()).map_err(store_err)
}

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
