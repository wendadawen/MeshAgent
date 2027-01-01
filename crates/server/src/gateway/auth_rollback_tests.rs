//! 配对码写库失败回滚防复活回归单测。

use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn setup_auth() -> Result<(AuthService, Arc<SqliteStore>, PathBuf), Box<dyn std::error::Error>>
{
    let dir = std::env::temp_dir().join(format!("mesh-auth-rb-{}", Uuid::new_v4()));
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let auth = AuthService::open(Arc::clone(&store), &dir).await?;
    Ok((auth, store, dir))
}

#[tokio::test]
async fn first_code_rollback_never_resurrects_after_another_link_pairs() -> TestResult {
    let (auth, _, dir) = setup_auth().await?;
    let lan = ["127.0.0.1:39771".to_owned()];
    auth.issue_first_code("Hub", &lan, None).await?;
    let first_code = std::fs::read_to_string(dir.join(FIRST_PAIRING_FILE))?;
    let first_secret = PairingPayload::decode(&first_code)?.secret;

    // 模拟 Link A 先取出永久首次配对码，随后 Link B 经普通配对码成功落盘。
    let consumed = {
        let mut pending = auth.pending.lock().await;
        let idx = pending
            .queue
            .iter()
            .position(|item| item.secret == first_secret)
            .ok_or("缺少首次配对码")?;
        pending.queue.remove(idx).ok_or("取出首次配对码失败")?
    };
    let (other_code, _) = auth.create_pairing_code("Hub", &lan, None).await?;
    let _ = auth
        .redeem_pairing_code("127.0.0.1:1001", &other_code, "LinkB")
        .await?;

    // Link A 落盘失败触发回滚，绝不得将 i64::MAX 首次配对码复活回队列。
    let err = auth
        .finish_redeem(consumed, Err(StoreError::Query("simulated failure".into())))
        .await;
    assert!(matches!(err, Err(AuthError::Storage(_))));
    assert!(
        auth.pending
            .lock()
            .await
            .queue
            .iter()
            .all(|item| item.expires_at != i64::MAX)
    );
    assert!(matches!(
        auth.redeem_pairing_code("127.0.0.1:1002", &first_code, "Ghost")
            .await,
        Err(AuthError::PairingInvalid)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn first_code_rollback_restores_only_when_still_unpaired_and_same_epoch() -> TestResult {
    let (auth, _, dir) = setup_auth().await?;
    let lan = ["127.0.0.1:39771".to_owned()];
    auth.issue_first_code("Hub", &lan, None).await?;
    let first_code = std::fs::read_to_string(dir.join(FIRST_PAIRING_FILE))?;
    let first_secret = PairingPayload::decode(&first_code)?.secret;

    let consumed = {
        let mut pending = auth.pending.lock().await;
        let idx = pending
            .queue
            .iter()
            .position(|item| item.secret == first_secret)
            .ok_or("缺少首次配对码")?;
        pending.queue.remove(idx).ok_or("取出首次配对码失败")?
    };
    let _ = auth
        .finish_redeem(consumed, Err(StoreError::Query("transient".into())))
        .await;
    // 仍无 Link 且代次未作废时，应恢复首次配对码以允许用户重试。
    let (link, _) = auth
        .redeem_pairing_code("127.0.0.1:1001", &first_code, "RetryOk")
        .await?;
    assert_eq!(link.name, "RetryOk");

    // 单测 PendingCodes::rollback：代次变化、已存在 Link、已过期与队列满均拒绝恢复。
    let mut pc = PendingCodes::default();
    let now = 1_000;
    let now_mono = tokio::time::Instant::now();
    let first = PendingCode {
        secret: "s1".into(),
        expires_at: i64::MAX,
        monotonic_deadline: None,
        first_code_epoch: pc.first_code_epoch,
    };
    pc.void_first_codes();
    assert!(!pc.rollback(first, now, now_mono, false));
    assert!(pc.queue.is_empty());

    let expired = PendingCode {
        secret: "s2".into(),
        expires_at: now + 600,
        monotonic_deadline: Some(now_mono),
        first_code_epoch: pc.first_code_epoch,
    };
    assert!(expired.is_expired(now, now_mono));
    assert!(!pc.rollback(expired, now, now_mono, false));

    for i in 0..PAIRING_LIMIT {
        pc.queue.push_back(PendingCode {
            secret: format!("k-{i}"),
            expires_at: now + 60,
            monotonic_deadline: Some(now_mono + std::time::Duration::from_secs(60)),
            first_code_epoch: pc.first_code_epoch,
        });
    }
    let extra = PendingCode {
        secret: "extra".into(),
        expires_at: now + 60,
        monotonic_deadline: Some(now_mono + std::time::Duration::from_secs(60)),
        first_code_epoch: pc.first_code_epoch,
    };
    assert!(!pc.rollback(extra, now, now_mono, false));
    assert_eq!(pc.queue.len(), PAIRING_LIMIT);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn pairing_code_expiry_uses_monotonic_clock_immune_to_wall_rollback() -> TestResult {
    let (auth, _, dir) = setup_auth().await?;
    let lan = ["127.0.0.1:39771".to_owned()];
    // 先占满全部 16 个配对槽位。
    let mut codes = Vec::with_capacity(PAIRING_LIMIT);
    for _ in 0..PAIRING_LIMIT {
        codes.push(auth.create_pairing_code("Hub", &lan, None).await?.0);
    }
    assert!(matches!(
        auth.create_pairing_code("Hub", &lan, None).await,
        Err(AuthError::PairingLimit)
    ));

    // 模拟系统墙钟大幅回拨：expires_at 远在未来，但单调截止时刻已到期。
    let past_mono = tokio::time::Instant::now();
    {
        let mut pending = auth.pending.lock().await;
        pending.queue[0].expires_at = i64::MAX - 1;
        pending.queue[0].monotonic_deadline = Some(past_mono);
    }
    assert!(matches!(
        auth.redeem_pairing_code("127.0.0.1:1001", &codes[0], "LateLink")
            .await,
        Err(AuthError::PairingExpired)
    ));

    // 先补满回到 16 槽，再将过期项留在队列内：即便墙钟未过，签发新码时也必须按单调时钟腾出槽位。
    let (_refill, _) = auth.create_pairing_code("Hub", &lan, None).await?;
    assert_eq!(auth.pending.lock().await.queue.len(), PAIRING_LIMIT);
    let stale_secret = PairingPayload::decode(&codes[1])?.secret;
    {
        let mut pending = auth.pending.lock().await;
        if let Some(item) = pending.queue.iter_mut().find(|i| i.secret == stale_secret) {
            item.expires_at = i64::MAX - 1;
            item.monotonic_deadline = Some(past_mono);
        }
    }
    let (_fresh, _) = auth.create_pairing_code("Hub", &lan, None).await?;
    let queue = auth.pending.lock().await;
    assert_eq!(queue.queue.len(), PAIRING_LIMIT);
    assert!(queue.queue.iter().all(|i| i.secret != stale_secret));
    drop(queue);

    // 睡眠期间单调时钟停走但墙钟已过期时，同样必须判过期并回收槽位。
    let future_mono = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
    let wall_expired_secret = PairingPayload::decode(&codes[2])?.secret;
    {
        let mut pending = auth.pending.lock().await;
        if let Some(item) = pending
            .queue
            .iter_mut()
            .find(|i| i.secret == wall_expired_secret)
        {
            item.expires_at = now_secs() - 1;
            item.monotonic_deadline = Some(future_mono);
        }
    }
    assert!(matches!(
        auth.redeem_pairing_code("127.0.0.1:1002", &codes[2], "SleepExpired")
            .await,
        Err(AuthError::PairingExpired)
    ));

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn create_pairing_code_as_rejects_revoked_link_under_write_lock() -> TestResult {
    let (auth, _, dir) = setup_auth().await?;
    let lan = ["127.0.0.1:39771".to_owned()];
    let (admin_code, _) = auth.create_pairing_code("Hub", &lan, None).await?;
    let (admin, _) = auth
        .redeem_pairing_code("127.0.0.1:1001", &admin_code, "Admin")
        .await?;
    let (victim_code, _) = auth
        .create_pairing_code_as(Some(&admin.id), "Hub", &lan, None)
        .await?;
    let (victim, _) = auth
        .redeem_pairing_code("127.0.0.1:1002", &victim_code, "Victim")
        .await?;
    assert!(auth.revoke_link(&admin.id, &victim.id).await?);

    let before = auth.pending.lock().await.queue.len();
    let res = auth
        .create_pairing_code_as(Some(&victim.id), "Hub", &lan, None)
        .await;
    assert!(matches!(res, Err(AuthError::Unauthorized)));
    assert_eq!(auth.pending.lock().await.queue.len(), before);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn lost_pair_reply_is_reclaimed_without_reopening_code_or_removing_active_links() -> TestResult
{
    let (auth, store, dir) = setup_auth().await?;
    let lan = ["127.0.0.1:1".into()];
    let (code, _) = auth.create_pairing_code("Hub", &lan, None).await?;
    let (_, active) = auth.redeem_pairing_code("local", &code, "使用中").await?;
    auth.authenticate("local", &active).await?;
    let (code, _) = auth.create_pairing_code("Hub", &lan, None).await?;
    let (lost, token) = auth.redeem_pairing_code("local", &code, "未保存").await?;
    assert!(matches!(
        auth.redeem_pairing_code("local", &code, "重复").await,
        Err(AuthError::PairingInvalid)
    ));
    assert_eq!(lost.last_seen_at, 0);
    auth.reap_unconfirmed(now_ms() + PAIRING_TTL_SECS * 1000)
        .await?;
    assert_eq!(store.list_links().await?.len(), 1);
    assert!(matches!(
        auth.authenticate("local", &token).await,
        Err(AuthError::Unauthorized)
    ));
    auth.authenticate("local", &active).await?;
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

#[tokio::test]
async fn saved_repair_retires_only_previous_credential() -> TestResult {
    let (auth, _, dir) = setup_auth().await?;
    let lan = ["127.0.0.1:1".into()];
    let (code, _) = auth.create_pairing_code("Hub", &lan, None).await?;
    let (_, old) = auth.redeem_pairing_code("local", &code, "电脑").await?;
    auth.authenticate("local", &old).await?;
    let (code, _) = auth.create_pairing_code("Hub", &lan, None).await?;
    let (_, new) = auth.redeem_pairing_code("local", &code, "电脑").await?;
    assert!(
        auth.confirm_saved("local", "invalid", Some(&old))
            .await
            .is_err()
    );
    auth.authenticate("local", &old).await?;
    assert!(auth.confirm_saved("local", &new, Some(&old)).await?);
    assert!(matches!(
        auth.authenticate("local", &old).await,
        Err(AuthError::Unauthorized)
    ));
    auth.reap_unconfirmed(now_ms() + PAIRING_TTL_SECS * 1000)
        .await?;
    auth.authenticate("local", &new).await?;
    assert_eq!(auth.list_links().await?.len(), 1);
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}
