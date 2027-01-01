//! 待核销配对码队列与首次永久配对码代次隔离（防止并发写库失败回滚复活已作废的 `i64::MAX` 配对码）。

use std::collections::VecDeque;
use std::io::Read as _;
use std::path::Path;

use mesh_transport::NoiseKeypair;

use crate::ServerError;
use crate::fs_util::{
    ensure_private_dir, open_regular_readonly, tighten_open_file, write_private_atomic_mkdir,
};

pub(super) const PAIRING_LIMIT: usize = 16;
#[cfg(test)]
pub(super) const NOISE_KEY_REL_PATH: &str = "secrets/noise.key";
#[cfg(not(test))]
const NOISE_KEY_REL_PATH: &str = "secrets/noise.key";
const MAX_NOISE_KEY_BYTES: u64 = 4096;

pub(super) struct PendingCode {
    pub(super) secret: String,
    pub(super) expires_at: i64,
    /// 一次性配对码使用单调时钟作为 Hub 侧权威过期判据（仅首次永久码为 `None`），免疫系统墙钟回拨。
    pub(super) monotonic_deadline: Option<tokio::time::Instant>,
    pub(super) first_code_epoch: u64,
}

impl PendingCode {
    /// 一次性配对码同时校验单调时钟与墙钟（防回拨与睡眠停钟双兜底），仅首次永久码为 `None`。
    pub(super) fn is_expired(&self, now_wall: i64, now_mono: tokio::time::Instant) -> bool {
        match self.monotonic_deadline {
            Some(deadline) => now_mono >= deadline || self.expires_at <= now_wall,
            None => self.expires_at <= now_wall,
        }
    }
}

#[derive(Default)]
pub(super) struct PendingCodes {
    pub(super) queue: VecDeque<PendingCode>,
    pub(super) first_code_epoch: u64,
}

impl PendingCodes {
    pub(super) fn void_first_codes(&mut self) {
        self.first_code_epoch = self.first_code_epoch.wrapping_add(1);
        self.queue.retain(|item| item.expires_at != i64::MAX);
    }

    pub(super) fn rollback(
        &mut self,
        consumed: PendingCode,
        now_wall: i64,
        now_mono: tokio::time::Instant,
        has_links: bool,
    ) -> bool {
        if consumed.is_expired(now_wall, now_mono) || self.queue.len() >= PAIRING_LIMIT {
            return false;
        }
        if consumed.expires_at == i64::MAX
            && (has_links || self.first_code_epoch != consumed.first_code_epoch)
        {
            return false;
        }
        self.queue.push_front(consumed);
        true
    }
}

pub(super) fn fs_err(err: std::io::Error) -> ServerError {
    ServerError::Storage(format!("私有文件读写失败: {err}"))
}

/// 从 `secrets/noise.key` (`0o600`) 读取或首次生成静态 Noise 私钥。
pub(super) fn load_or_create_keypair(data_dir: &Path) -> Result<NoiseKeypair, ServerError> {
    let key_path = data_dir.join(NOISE_KEY_REL_PATH);
    if let Some(parent) = key_path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_private_dir(parent).map_err(fs_err)?;
    }
    match open_regular_readonly(&key_path) {
        Ok(file) => {
            let meta = file.metadata().map_err(fs_err)?;
            if meta.len() > MAX_NOISE_KEY_BYTES {
                return Err(ServerError::Runtime(
                    "Hub Noise 私钥文件超出大小上限".into(),
                ));
            }
            tighten_open_file(&file).map_err(fs_err)?;
            let mut raw = String::new();
            file.take(MAX_NOISE_KEY_BYTES + 1)
                .read_to_string(&mut raw)
                .map_err(fs_err)?;
            if raw.len() as u64 > MAX_NOISE_KEY_BYTES {
                return Err(ServerError::Runtime(
                    "Hub Noise 私钥文件超出大小上限".into(),
                ));
            }
            if raw.trim().is_empty() {
                return Err(ServerError::Runtime("Hub Noise 私钥文件为空".into()));
            }
            NoiseKeypair::from_private_base64(&raw)
                .map_err(|err| ServerError::Runtime(err.to_string()))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let kp = NoiseKeypair::generate().map_err(|e| ServerError::Runtime(e.to_string()))?;
            write_private_atomic_mkdir(&key_path, kp.private_base64().as_bytes())
                .map_err(fs_err)?;
            Ok(kp)
        }
        Err(err) => Err(ServerError::Runtime(format!(
            "读取 Hub Noise 私钥失败: {err}"
        ))),
    }
}

/// 安静清理首次配对码文件（不存在时视为成功）。
pub(super) fn remove_quietly(path: &Path) {
    if let Err(err) = std::fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("清理首次配对码文件失败: {err}");
    }
}

const LOCAL_PAIR_BUCKET: &str = "pair:local";

/// 以 `0o600` 原子写入本机运行期配对密钥（父目录 `runtime/` 必须为 `0o700` 非软链真实目录）。
pub(super) fn write_local_pair_secret(data_dir: &Path, secret: &str) -> Result<(), ServerError> {
    let secret_path = data_dir.join(super::LOCAL_PAIR_SECRET_REL_PATH);
    write_private_atomic_mkdir(&secret_path, secret.as_bytes()).map_err(fs_err)
}

impl super::AuthService {
    /// 确认丢失时，首次常驻鉴权也会确认凭证。只在新凭证生效后撤销由同一设备提供的旧凭证。
    pub(in crate::gateway) async fn confirm_saved(
        &self,
        peer: &str,
        token: &str,
        previous: Option<&str>,
    ) -> Result<bool, super::AuthError> {
        let principal = self.authenticate(peer, token).await?;
        if let Some(old) = previous
            && let Some(link) = self
                .store
                .find_link_by_token_hash(&super::token_hash(old))
                .await?
        {
            return self.revoke_link(&principal.link_id, &link.info.id).await;
        }
        Ok(false)
    }

    /// 未落盘的凭证不应永久占用设备名额。只回收从未确认且从未成功连接的记录。
    pub(super) async fn reap_unconfirmed(
        &self,
        now: i64,
    ) -> Result<(), crate::storage::StoreError> {
        let _guard = self.write_lock.lock().await;
        for id in self
            .store
            .delete_unconfirmed_links(now - super::PAIRING_TTL_SECS * 1000)
            .await?
        {
            self.forget_link(&id).await;
        }
        Ok(())
    }

    /// 使用同机运行期私钥签发普通 Link 凭证；始终计入固定 `pair:local` 限流桶防轮换端口爆破。
    pub async fn redeem_local_secret(
        &self,
        _peer: &str,
        secret: &str,
        link_name: &str,
    ) -> Result<(mesh_protocol::LinkInfo, String), super::AuthError> {
        if self.check_rate_limit(LOCAL_PAIR_BUCKET).await.is_err() {
            return Err(super::AuthError::RateLimited);
        }
        let link_name = match super::valid_name(link_name) {
            Ok(name) => name,
            Err(err) => {
                self.record_auth_failure(LOCAL_PAIR_BUCKET).await;
                return Err(err);
            }
        };
        let candidate = secret.trim();
        if candidate.is_empty() || !super::ct_eq(candidate, &self.local_pair_secret) {
            self.record_auth_failure(LOCAL_PAIR_BUCKET).await;
            return Err(super::AuthError::PairingInvalid);
        }
        Ok(self.persist_new_link(link_name).await?)
    }
}

#[cfg(test)]
mod local_pair_tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use mesh_protocol::{Command, ErrorCode, Reply, RpcResult};
    use uuid::Uuid;

    use crate::gateway::auth::{
        AUTH_FAIL_LIMIT, AuthError, AuthService, FIRST_PAIRING_FILE, LOCAL_PAIR_SECRET_REL_PATH,
    };
    use crate::gateway::router::dispatch;
    use crate::gateway::tests::test_app_state;
    use crate::storage::SqliteStore;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    async fn setup() -> Result<(AuthService, PathBuf), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("mesh-auth-local-{}", Uuid::new_v4()));
        let store = Arc::new(SqliteStore::open_in_memory().await?);
        let auth = AuthService::open(store, &dir).await?;
        Ok((auth, dir))
    }

    #[tokio::test]
    async fn local_secret_issues_equal_link_even_after_other_links_paired() -> TestResult {
        let (auth, dir) = setup().await?;
        let secret_path = dir.join(LOCAL_PAIR_SECRET_REL_PATH);
        let secret = std::fs::read_to_string(&secret_path)?;
        assert!(!secret.trim().is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&secret_path)?.permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(dir.join("runtime"))?.permissions().mode() & 0o777,
                0o700
            );
        }

        let addrs = vec!["127.0.0.1:1".to_owned()];
        auth.issue_first_code("测试 Hub", &addrs, None).await?;
        let first_code = std::fs::read_to_string(dir.join(FIRST_PAIRING_FILE))?;
        let (phone, _) = auth
            .redeem_pairing_code("10.0.0.2:1001", &first_code, "Phone")
            .await?;
        assert!(!dir.join(FIRST_PAIRING_FILE).exists());

        let (mac, token) = auth
            .redeem_local_secret("127.0.0.1:50001", &secret, "MacBook")
            .await?;
        assert_ne!(mac.id, phone.id);
        assert_eq!(mac.name, "MacBook");
        assert_eq!(
            auth.authenticate("127.0.0.1:50002", &token).await?.link_id,
            mac.id
        );
        assert_eq!(auth.list_links().await?.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn local_pair_host_rejects_non_loopback_and_relay_even_with_valid_secret() -> TestResult {
        let (_dir, state) = test_app_state().await?;
        let secret = std::fs::read_to_string(
            PathBuf::from(&state.meta.data_dir).join(LOCAL_PAIR_SECRET_REL_PATH),
        )?;
        for peer in [
            "192.168.1.10:1234",
            "10.0.0.5:443",
            "[::ffff:10.0.0.5]:443",
            "[2001:db8::1]:443",
            "relay:abc-123",
            "RELAY:xyz",
            "",
            "not-an-addr",
        ] {
            let result = dispatch(
                &state,
                Uuid::new_v4(),
                None,
                peer,
                Command::PairLocalHost {
                    secret: secret.clone(),
                    link_name: "Attacker".into(),
                },
            )
            .await;
            assert!(
                matches!(&result, RpcResult::Err(err) if err.code == ErrorCode::Forbidden),
                "peer={peer} 必须被 Forbidden 拒绝，实际: {result:?}"
            );
        }
        assert!(state.auth.list_links().await?.is_empty());

        for peer in [
            "127.0.0.1:12345",
            "[::1]:12345",
            "[::ffff:127.0.0.1]:12345",
            "local",
        ] {
            let result = dispatch(
                &state,
                Uuid::new_v4(),
                None,
                peer,
                Command::PairLocalHost {
                    secret: secret.clone(),
                    link_name: "Mac".into(),
                },
            )
            .await;
            assert!(
                matches!(&result, RpcResult::Ok(reply) if matches!(reply.as_ref(), Reply::Paired { .. })),
                "回环 peer={peer} 应允许配对，实际: {result:?}"
            );
        }
        assert_eq!(state.auth.list_links().await?.len(), 4);
        Ok(())
    }

    #[tokio::test]
    async fn local_secret_rejects_wrong_secret_and_rate_limits() -> TestResult {
        let (auth, dir) = setup().await?;
        let secret = std::fs::read_to_string(dir.join(LOCAL_PAIR_SECRET_REL_PATH))?;

        assert!(matches!(
            auth.redeem_local_secret("127.0.0.1:1001", &secret, "bad\nname")
                .await,
            Err(AuthError::Invalid(_))
        ));
        assert!(matches!(
            auth.redeem_local_secret("127.0.0.1:1002", "", "Mac").await,
            Err(AuthError::PairingInvalid)
        ));
        for i in 2..AUTH_FAIL_LIMIT {
            assert!(matches!(
                auth.redeem_local_secret(
                    &format!("127.0.0.1:{}", 2000 + i),
                    "wrong-secret",
                    "Mac",
                )
                .await,
                Err(AuthError::PairingInvalid)
            ));
        }
        assert!(matches!(
            auth.redeem_local_secret("127.0.0.1:9999", &secret, "Mac")
                .await,
            Err(AuthError::RateLimited)
        ));

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_rejects_symlink_runtime_dir_and_secret_file() -> TestResult {
        let base = std::env::temp_dir().join(format!("mesh-auth-local-sym-{}", Uuid::new_v4()));
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside)?;
        let store = Arc::new(SqliteStore::open_in_memory().await?);

        let d1 = base.join("d1");
        std::fs::create_dir_all(&d1)?;
        std::os::unix::fs::symlink(&outside, d1.join("runtime"))?;
        assert!(AuthService::open(Arc::clone(&store), &d1).await.is_err());

        let d2 = base.join("d2");
        let rt2 = d2.join("runtime");
        std::fs::create_dir_all(&rt2)?;
        let victim = outside.join("victim.secret");
        std::fs::write(&victim, "orig")?;
        std::os::unix::fs::symlink(&victim, rt2.join("local-pair.secret"))?;
        assert!(AuthService::open(store, &d2).await.is_err());
        assert_eq!(std::fs::read_to_string(&victim)?, "orig");

        let _ = std::fs::remove_dir_all(&base);
        Ok(())
    }
}
