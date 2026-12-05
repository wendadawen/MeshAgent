//! 本机管理员令牌、一次性配对码与设备分级鉴权。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mesh_protocol::{Command, DeviceInfo, DeviceLevel, ErrorPayload, PairingPayload};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::{Mutex, broadcast};
use uuid::Uuid;

use crate::ServerError;
use crate::storage::{Store, StoreError};

const PAIRING_TTL_SECS: i64 = 600;
const PAIRING_LIMIT: usize = 16;

/// 当前连接的已认证身份。
#[derive(Debug, Clone)]
pub struct Principal {
    pub device_id: String,
    pub level: DeviceLevel,
    pub is_local_admin: bool,
}

/// 配对与鉴权错误。
#[derive(Debug, Error)]
pub enum AuthError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Unauthorized(String),
    #[error("{0}")]
    Storage(String),
}

struct PendingCode {
    secret: String,
    level: DeviceLevel,
    expires_at: i64,
}

/// 节点身份、本机令牌与一次性配对码。
pub struct AuthService {
    store: Arc<dyn Store>,
    node_id: String,
    node_name: String,
    local_token: String,
    pending: Mutex<VecDeque<PendingCode>>,
    revoked_tx: broadcast::Sender<String>,
}

impl AuthService {
    /// 读取或创建 `node_id` 与 `<data_dir>/local.token`。
    pub async fn open(
        store: Arc<dyn Store>,
        data_dir: &Path,
        node_name: &str,
    ) -> Result<Self, ServerError> {
        tokio::fs::create_dir_all(data_dir)
            .await
            .map_err(|err| ServerError::Runtime(err.to_string()))?;
        let node_id = match store.get_meta("node_id").await.map_err(store_err)? {
            Some(id) if !id.is_empty() => id,
            _ => {
                let id = Uuid::new_v4().to_string();
                store.set_meta("node_id", &id).await.map_err(store_err)?;
                id
            }
        };
        let local_token = load_or_create_token(&data_dir.join("local.token"))?;
        let (revoked_tx, _) = broadcast::channel(64);
        Ok(Self {
            store,
            node_id,
            node_name: node_name.to_owned(),
            local_token,
            pending: Mutex::new(VecDeque::new()),
            revoked_tx,
        })
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    pub fn node_name(&self) -> &str {
        &self.node_name
    }

    pub fn local_token(&self) -> &str {
        &self.local_token
    }

    /// 生成 10 分钟有效、最多 16 个待用的一次性配对码。
    pub async fn create_pairing_code(
        &self,
        level: DeviceLevel,
        lan_addrs: &[String],
    ) -> Result<(String, i64), AuthError> {
        let now = now_secs();
        let mut pending = self.pending.lock().await;
        pending.retain(|item| item.expires_at > now);
        if pending.len() >= PAIRING_LIMIT {
            return Err(AuthError::Invalid("待使用的配对码已达上限".into()));
        }
        let secret = random_token();
        let expires_at = now + PAIRING_TTL_SECS;
        let payload = PairingPayload {
            version: 1,
            node_id: self.node_id.clone(),
            name: self.node_name.clone(),
            lan_addrs: lan_addrs.to_vec(),
            relay_url: None,
            secret: secret.clone(),
            expires_at,
        };
        let code = payload
            .encode()
            .map_err(|err| AuthError::Invalid(err.to_string()))?;
        pending.push_back(PendingCode {
            secret,
            level,
            expires_at,
        });
        Ok((code, expires_at))
    }

    /// 核销配对码并签发设备令牌。明文令牌只返回这一次，库中仅存哈希。
    pub async fn redeem_pairing_code(
        &self,
        code: &str,
        device_name: &str,
    ) -> Result<(DeviceInfo, String), AuthError> {
        let device_name = device_name.trim();
        if device_name.is_empty() {
            return Err(AuthError::Invalid("设备名称不能为空".into()));
        }
        let payload = mesh_protocol::PairingPayload::decode(code)
            .map_err(|err| AuthError::Invalid(err.to_string()))?;
        if payload.node_id != self.node_id {
            return Err(AuthError::Invalid("配对码不属于本节点".into()));
        }
        let now = now_secs();
        if payload.expires_at <= now {
            return Err(AuthError::Invalid("配对码已过期".into()));
        }
        let level = {
            let mut pending = self.pending.lock().await;
            let index = pending
                .iter()
                .position(|item| ct_eq(&item.secret, &payload.secret));
            let Some(index) = index else {
                return Err(AuthError::Invalid("配对码无效或已使用".into()));
            };
            let Some(item) = pending.remove(index) else {
                return Err(AuthError::Invalid("配对码无效或已使用".into()));
            };
            if item.expires_at <= now {
                return Err(AuthError::Invalid("配对码已过期".into()));
            }
            item.level
        };
        let token = random_token();
        let seen = now_ms();
        let info = DeviceInfo {
            id: Uuid::new_v4().to_string(),
            name: device_name.to_owned(),
            level,
            paired_at: seen,
            last_seen_at: seen,
        };
        self.store
            .save_device(&crate::storage::StoredDevice {
                info: info.clone(),
                token_hash: token_hash(&token),
            })
            .await
            .map_err(|err| AuthError::Storage(err.to_string()))?;
        Ok((info, token))
    }

    /// 先比对本机管理员令牌，再按哈希查找已配对设备。
    pub async fn authenticate(&self, token: &str) -> Result<Principal, AuthError> {
        if ct_eq(token, &self.local_token) {
            return Ok(Principal {
                device_id: "local-admin".into(),
                level: DeviceLevel::Admin,
                is_local_admin: true,
            });
        }
        let hash = token_hash(token);
        let device = self
            .store
            .find_device_by_token_hash(&hash)
            .await
            .map_err(|err| AuthError::Storage(err.to_string()))?
            .ok_or_else(|| AuthError::Unauthorized("令牌无效".into()))?;
        let seen = now_ms();
        self.store
            .touch_device(&device.info.id, seen)
            .await
            .map_err(|err| AuthError::Storage(err.to_string()))?;
        Ok(Principal {
            device_id: device.info.id,
            level: device.info.level,
            is_local_admin: false,
        })
    }

    pub async fn list_devices(&self) -> Result<Vec<DeviceInfo>, AuthError> {
        self.store
            .list_devices()
            .await
            .map_err(|err| AuthError::Storage(err.to_string()))
    }

    pub async fn revoke_device(&self, device_id: &str) -> Result<bool, AuthError> {
        let removed = self
            .store
            .delete_device(device_id)
            .await
            .map_err(|err| AuthError::Storage(err.to_string()))?;
        if removed {
            let _ = self.revoked_tx.send(device_id.to_owned());
        }
        Ok(removed)
    }

    /// 订阅设备撤销通知，使在线的被踢设备立刻断开。
    pub fn subscribe_revocations(&self) -> broadcast::Receiver<String> {
        self.revoked_tx.subscribe()
    }
}

/// 按设备级别限制指令。未持有令牌的连接不走这里。
pub fn authorize(principal: &Principal, command: &Command) -> Result<(), ErrorPayload> {
    if principal.level < min_level(command) {
        Err(ErrorPayload::new("forbidden", "权限不足"))
    } else {
        Ok(())
    }
}

fn min_level(command: &Command) -> DeviceLevel {
    match command {
        Command::CreatePairingCode { .. } | Command::ListDevices | Command::RevokeDevice { .. } => {
            DeviceLevel::Admin
        }
        Command::CreateSession { .. }
        | Command::SendMessage { .. }
        | Command::CancelQueuedMessage { .. }
        | Command::InterruptSession { .. }
        | Command::RespondApproval { .. }
        | Command::SetSessionModel { .. }
        | Command::SetSessionPermission { .. }
        | Command::RenameSession { .. }
        | Command::ArchiveSession { .. }
        | Command::CompactSession { .. } => DeviceLevel::Write,
        Command::Ping
        | Command::ServerInfo
        | Command::RedeemPairingCode { .. }
        | Command::ListProviders
        | Command::ListDirs { .. }
        | Command::ListSessions { .. }
        | Command::GetSession { .. }
        | Command::ListSlashCommands { .. }
        | Command::GetResumeCommand { .. }
        | Command::EventsSince { .. } => DeviceLevel::Read,
    }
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

fn load_or_create_token(path: &PathBuf) -> Result<String, ServerError> {
    if let Ok(existing) = std::fs::read_to_string(path) {
        let token = existing.trim().to_owned();
        if !token.is_empty() {
            return Ok(token);
        }
    }
    let token = random_token();
    std::fs::write(path, &token).map_err(|err| ServerError::Runtime(err.to_string()))?;
    set_owner_only(path)?;
    Ok(token)
}

fn set_owner_only(path: &Path) -> Result<(), ServerError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|err| ServerError::Runtime(err.to_string()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::SqliteStore;

    async fn setup() -> Result<(Arc<dyn Store>, AuthService, PathBuf), String> {
        let dir = std::env::temp_dir().join(format!("mesh-auth-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|err| err.to_string())?;
        let store: Arc<dyn Store> = Arc::new(
            SqliteStore::open_in_memory()
                .await
                .map_err(|err| err.to_string())?,
        );
        let auth = AuthService::open(Arc::clone(&store), &dir, "测试节点")
            .await
            .map_err(|err| err.to_string())?;
        Ok((store, auth, dir))
    }

    #[tokio::test]
    async fn pairing_token_and_levels() -> Result<(), String> {
        let (store, auth, dir) = setup().await?;
        let again = AuthService::open(Arc::clone(&store), &dir, "测试节点")
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(again.node_id(), auth.node_id());
        assert_eq!(again.local_token(), auth.local_token());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("local.token"))
                .map_err(|err| err.to_string())?
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let local = auth
            .authenticate(auth.local_token())
            .await
            .map_err(|err| err.to_string())?;
        assert!(local.is_local_admin);
        assert_eq!(local.level, DeviceLevel::Admin);

        let (code, _) = auth
            .create_pairing_code(DeviceLevel::Write, &["127.0.0.1:1".into()])
            .await
            .map_err(|err| err.to_string())?;
        let (device, token) = auth
            .redeem_pairing_code(&code, "手机")
            .await
            .map_err(|err| err.to_string())?;
        assert!(auth.redeem_pairing_code(&code, "手机").await.is_err());
        assert!(
            store
                .find_device_by_token_hash(&token)
                .await
                .map_err(|err| err.to_string())?
                .is_none()
        );
        let hashed = store
            .find_device_by_token_hash(&token_hash(&token))
            .await
            .map_err(|err| err.to_string())?;
        assert!(hashed.is_some());

        let principal = auth
            .authenticate(&token)
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(principal.device_id, device.id);
        assert_eq!(principal.level, DeviceLevel::Write);
        assert!(!principal.is_local_admin);
        assert!(
            authorize(
                &principal,
                &Command::SendMessage {
                    session_id: "s".into(),
                    text: "hi".into(),
                    steer: false,
                }
            )
            .is_ok()
        );
        assert!(
            authorize(
                &principal,
                &Command::RevokeDevice {
                    device_id: device.id.clone()
                }
            )
            .is_err()
        );

        let reader = Principal {
            device_id: "r".into(),
            level: DeviceLevel::Read,
            is_local_admin: false,
        };
        assert!(
            authorize(
                &reader,
                &Command::ListSessions {
                    include_archived: false,
                    query: None
                }
            )
            .is_ok()
        );
        assert!(
            authorize(
                &reader,
                &Command::SendMessage {
                    session_id: "s".into(),
                    text: "hi".into(),
                    steer: false,
                }
            )
            .is_err()
        );
        assert!(
            authorize(
                &local,
                &Command::CreatePairingCode {
                    level: DeviceLevel::Read
                }
            )
            .is_ok()
        );

        assert!(
            auth.revoke_device(&device.id)
                .await
                .map_err(|err| err.to_string())?
        );
        assert!(auth.authenticate(&token).await.is_err());
        let _ = tokio::fs::remove_dir_all(&dir).await;
        Ok(())
    }
}
