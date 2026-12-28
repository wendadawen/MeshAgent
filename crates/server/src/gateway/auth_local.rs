//! 同机回环一键直连配对密钥落盘与核销（与普通配对码同等限流与常量时间比对，签发完全平等的 Link 凭证）。

use std::path::Path;

use mesh_protocol::LinkInfo;

use super::{AuthError, AuthService, LOCAL_PAIR_SECRET_REL_PATH, ct_eq, fs_err, valid_name};
use crate::ServerError;
use crate::fs_util::write_private_atomic_mkdir;

const LOCAL_PAIR_BUCKET: &str = "pair:local";

/// 以 `0o600` 原子写入本机运行期配对密钥（父目录 `runtime/` 必须为 `0o700` 非软链真实目录）。
pub(super) fn write_local_pair_secret(data_dir: &Path, secret: &str) -> Result<(), ServerError> {
    let secret_path = data_dir.join(LOCAL_PAIR_SECRET_REL_PATH);
    write_private_atomic_mkdir(&secret_path, secret.as_bytes()).map_err(fs_err)
}

impl AuthService {
    /// 使用同机运行期私钥签发普通 Link 凭证；始终计入固定 `pair:local` 限流桶防轮换端口爆破。
    pub async fn redeem_local_secret(
        &self,
        _peer: &str,
        secret: &str,
        link_name: &str,
    ) -> Result<(LinkInfo, String), AuthError> {
        if self.check_rate_limit(LOCAL_PAIR_BUCKET).await.is_err() {
            return Err(AuthError::RateLimited);
        }
        let link_name = match valid_name(link_name) {
            Ok(name) => name,
            Err(err) => {
                self.record_auth_failure(LOCAL_PAIR_BUCKET).await;
                return Err(err);
            }
        };
        let candidate = secret.trim();
        if candidate.is_empty() || !ct_eq(candidate, &self.local_pair_secret) {
            self.record_auth_failure(LOCAL_PAIR_BUCKET).await;
            return Err(AuthError::PairingInvalid);
        }
        Ok(self.persist_new_link(link_name).await?)
    }
}

#[cfg(test)]
mod tests {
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

        // 先通过常规配对码接入一台手机，使首次配对码被清除。
        let addrs = vec!["127.0.0.1:1".to_owned()];
        auth.issue_first_code("测试 Hub", &addrs, None).await?;
        let first_code = std::fs::read_to_string(dir.join(FIRST_PAIRING_FILE))?;
        let (phone, _) = auth
            .redeem_pairing_code("10.0.0.2:1001", &first_code, "Phone")
            .await?;
        assert!(!dir.join(FIRST_PAIRING_FILE).exists());

        // 即使已有其他设备配对，本机回环 + 正确运行期密钥仍能签发新 Link。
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

        // 非法设备名计入限流且返回 Invalid。
        assert!(matches!(
            auth.redeem_local_secret("127.0.0.1:1001", &secret, "bad\nname")
                .await,
            Err(AuthError::Invalid(_))
        ));
        // 错误或空 secret 返回 PairingInvalid；即使更换临时端口也命中同一 pair:local 限流桶。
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
        // 桶满后即使提交正确 secret 亦必须短路返回 RateLimited。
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
