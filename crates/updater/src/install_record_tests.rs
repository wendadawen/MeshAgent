use super::*;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "mesh-updater-install-record-{tag}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ))
}

#[tokio::test]
async fn writes_increments_and_suppresses_same_version_loop() {
    let dir = temp_dir("suppress");
    let path = dir.join(INSTALL_RECORD_FILE_NAME);
    let t0 = 1_700_000_000_000_u64;

    let first = record_install_attempt(&path, "0.7.0", "v0.8.0", t0, false)
        .await
        .unwrap();
    assert_eq!(first.attempts, 1);
    assert_eq!(first.target_version, "0.8.0");
    assert!(!first.resume_local_hub);
    assert!(matches!(
        evaluate_install_record(&path, "0.7.0", t0 + 1_000).await,
        InstallRecordOutcome::Pending { .. }
    ));
    assert!(matches!(
        evaluate_install_record(&path, "0.7.0", t0 + INSTALL_GRACE_MS).await,
        InstallRecordOutcome::Suppressed { .. }
    ));

    let second = record_install_attempt(&path, "0.7.0", "0.8.0", t0 + 2_000, false)
        .await
        .unwrap();
    assert_eq!(second.attempts, 2);
    let outcome = evaluate_install_record(&path, "0.7.0", t0 + 3_000).await;
    match outcome {
        InstallRecordOutcome::Suppressed {
            record,
            message,
            resume_local_hub,
        } => {
            assert_eq!(record.attempts, 2);
            assert!(!resume_local_hub);
            assert!(message.contains("0.8.0"));
            if cfg!(target_os = "macos") {
                assert!(message.contains("只读磁盘映像"));
            } else {
                assert!(message.contains("安装目录写权限"));
            }
            assert!(is_version_suppressed(
                &record,
                "0.7.0",
                "v0.8.0",
                t0 + 3_000
            ));
            assert!(!is_version_suppressed(
                &record,
                "0.7.0",
                "0.8.1",
                t0 + 3_000
            ));
        }
        other => panic!("expected Suppressed, got {other:?}"),
    }

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn clears_record_when_upgraded_or_corrupted_or_inverted() {
    let dir = temp_dir("clear");
    let path = dir.join(INSTALL_RECORD_FILE_NAME);
    let t0 = 1_700_000_000_000_u64;

    record_install_attempt(&path, "0.7.0", "0.8.0", t0, false)
        .await
        .unwrap();
    assert!(matches!(
        evaluate_install_record(&path, "0.8.0", t0 + 5_000).await,
        InstallRecordOutcome::ClearedUpgraded { target_version, resume_local_hub: false } if target_version == "0.8.0"
    ));
    assert!(!path.exists());

    // 更高版本同样清理记录
    record_install_attempt(&path, "0.7.0", "0.8.0", t0, false)
        .await
        .unwrap();
    assert!(matches!(
        evaluate_install_record(&path, "v0.9.0", t0 + 5_000).await,
        InstallRecordOutcome::ClearedUpgraded { .. }
    ));
    assert!(!path.exists());

    // 损坏 JSON 与版本号倒挂/非法 fromVersion 记录自动删除自愈（V50-191）。
    tokio::fs::create_dir_all(&dir).await.unwrap();
    for bad_json in [
        &b"{not valid json"[..],
        br#"{"fromVersion":"0.7.0","targetVersion":"01.02.03","attempts":1,"lastAttemptMs":1}"#,
        br#"{"fromVersion":"not-semver","targetVersion":"0.8.0","attempts":1,"lastAttemptMs":1}"#,
        br#"{"fromVersion":"9.9.9","targetVersion":"0.8.0","attempts":1,"lastAttemptMs":1}"#,
        br#"{"fromVersion":"0.8.0","targetVersion":"0.8.0","attempts":1,"lastAttemptMs":1}"#,
    ] {
        tokio::fs::write(&path, bad_json).await.unwrap();
        assert!(matches!(
            evaluate_install_record(&path, "0.7.0", t0).await,
            InstallRecordOutcome::None
        ));
        assert!(!path.exists(), "损坏/倒挂记录必须被移除");
    }

    // 入口必须拒绝空字符串、非法版本、相等或降级版本。
    let suppressed = record_install_attempt(&path, "0.7.0", "0.9.0", t0, true)
        .await
        .unwrap();
    for (from, target) in [
        ("0.7.0", ""),
        ("0.7.0", "01.02.03"),
        ("not-semver", "0.9.0"),
        ("0.8.0", "0.8.0"),
        ("0.8.0", "0.7.0"),
        ("0.8.0+build.1", "0.8.0+build.2"),
    ] {
        assert!(
            record_install_attempt(&path, from, target, t0 + 1, false)
                .await
                .is_err(),
            "必须拒绝非法或非升级安装记录: {from:?} -> {target:?}"
        );
    }
    assert_eq!(load_install_record(&path).await, Some(suppressed.clone()));

    // 调用方传非 SemVer current_version 时，严禁删除磁盘上合法的安装记录（含 resume_local_hub）。
    assert_eq!(
        evaluate_install_record(&path, "not-semver", t0 + 2).await,
        InstallRecordOutcome::None
    );
    assert_eq!(load_install_record(&path).await, Some(suppressed));

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn resume_local_hub_persists_across_retry_and_version_bump_and_consumes_once() {
    let dir = temp_dir("resume-hub");
    let path = dir.join(INSTALL_RECORD_FILE_NAME);
    let t0 = 1_700_000_000_000_u64;

    // 1. 同版本重试传 false 仍保持 true。
    let first = InstallRecord::record_attempt_in_dir(Some(&dir), "0.7.0", "v0.8.0", t0, true)
        .await
        .unwrap();
    assert_eq!(first.attempts, 1);
    assert!(first.resume_local_hub);
    assert_eq!(load_install_record_in_dir(Some(&dir)).await, Some(first));

    let retry =
        InstallRecord::record_attempt_in_dir(Some(&dir), "0.7.0", "0.8.0", t0 + 1_000, false)
            .await
            .unwrap();
    assert_eq!(retry.attempts, 2);
    assert!(retry.resume_local_hub);

    // 2. V50-1023：切换更高目标版本且前次 resume_local_hub 未消费时必须保留该标记并重置 attempts=1。
    let bumped =
        InstallRecord::record_attempt_in_dir(Some(&dir), "0.7.0", "0.9.0", t0 + 1_500, false)
            .await
            .unwrap();
    assert_eq!(bumped.attempts, 1);
    assert!(bumped.resume_local_hub);

    // 3. 升级生效后清理记录并一次性带出 resume_local_hub=true；再次核对返回 false。
    let upgraded = evaluate_install_record_in_dir(Some(&dir), "0.9.0", t0 + 2_000).await;
    assert!(upgraded.resume_local_hub());
    assert!(matches!(
        upgraded,
        InstallRecordOutcome::ClearedUpgraded {
            ref target_version,
            resume_local_hub: true,
        } if target_version == "0.9.0"
    ));
    assert!(!path.exists());
    let second_eval = evaluate_install_record_in_dir(Some(&dir), "0.9.0", t0 + 3_000).await;
    assert_eq!(second_eval, InstallRecordOutcome::None);
    assert!(!second_eval.resume_local_hub());

    // 4. 若升级未生效（Pending），首次核对消费 resume_local_hub=true 并落盘清零。
    InstallRecord::record_attempt_in_dir(Some(&dir), "0.7.0", "0.8.0", t0, true)
        .await
        .unwrap();
    let pending_once = evaluate_install_record_in_dir(Some(&dir), "0.7.0", t0 + 500).await;
    assert!(pending_once.resume_local_hub());
    let persisted = load_install_record_in_dir(Some(&dir)).await.unwrap();
    assert!(!persisted.resume_local_hub);
    let pending_twice = evaluate_install_record_in_dir(Some(&dir), "0.7.0", t0 + 600).await;
    assert!(!pending_twice.resume_local_hub());

    // 已消费后再切换目标版本不继承 false -> 仍为 false；缺省字段旧 JSON 反序列化默认为 false。
    let switched =
        InstallRecord::record_attempt_in_dir(Some(&dir), "0.7.0", "0.9.0", t0 + 900, false)
            .await
            .unwrap();
    assert_eq!(switched.attempts, 1);
    assert!(!switched.resume_local_hub);
    tokio::fs::write(
        &path,
        br#"{"fromVersion":"0.7.0","targetVersion":"0.8.0","attempts":1,"lastAttemptMs":10}"#,
    )
    .await
    .unwrap();
    assert!(!load_install_record(&path).await.unwrap().resume_local_hub);

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn concurrent_record_attempt_preserves_all_increments_and_resume_flag() {
    let dir = temp_dir("concurrent");
    let t0 = 1_700_000_000_000_u64;
    let mut set = tokio::task::JoinSet::new();
    for idx in 0..10u64 {
        let d = dir.clone();
        set.spawn(async move {
            InstallRecord::record_attempt_in_dir(Some(&d), "0.7.0", "0.8.0", t0 + idx, idx == 3)
                .await
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap().unwrap();
    }
    let final_record = load_install_record_in_dir(Some(&dir)).await.unwrap();
    assert_eq!(final_record.attempts, 10);
    assert!(final_record.resume_local_hub);
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[test]
fn clock_rollback_does_not_freeze_grace_suppression() {
    let t_future = 1_700_086_400_000_u64;
    let t_now = t_future - 24 * 60 * 60 * 1000;
    let rec = InstallRecord {
        from_version: "0.7.0".into(),
        target_version: "0.8.0".into(),
        attempts: 1,
        last_attempt_ms: t_future,
        resume_local_hub: false,
    };
    assert!(is_record_suppressed(&rec, "0.7.0", t_now));
    // 微小 NTP 抖动（1 秒）不误抑制。
    assert!(!is_record_suppressed(&rec, "0.7.0", t_future - 1_000));
}

#[tokio::test]
async fn restore_install_record_surfaces_error_on_directory_collision() {
    let dir = temp_dir("restore-err");
    let path = dir.join(INSTALL_RECORD_FILE_NAME);
    // 用目录占据目标路径稳定触发删档失败（不依赖非 root 权限）。
    tokio::fs::create_dir_all(&path).await.unwrap();
    assert!(restore_install_record(&path, None).await.is_err());
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[cfg(unix)]
#[tokio::test]
async fn evaluate_does_not_report_cleared_or_repeat_resume_on_readonly_dir() {
    use std::os::unix::fs::PermissionsExt as _;

    // 若在 root 环境下权限位不生效，跳过只读目录权限断言。
    let dir = temp_dir("readonly");
    let path = dir.join(INSTALL_RECORD_FILE_NAME);
    let t0 = 1_700_000_000_000_u64;
    record_install_attempt(&path, "0.7.0", "0.8.0", t0, true)
        .await
        .unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let can_write = std::fs::write(dir.join("probe"), b"x").is_ok();
    if !can_write {
        // Pending 态写入清零 resume_local_hub 失败时，不得返回 true。
        let pending = evaluate_install_record(&path, "0.7.0", t0 + 1_000).await;
        assert!(!pending.resume_local_hub());
        // 升级态删档失败时，不得伪报 ClearedUpgraded 且文件仍留在磁盘。
        let cleared = evaluate_install_record(&path, "0.8.0", t0 + 2_000).await;
        assert_eq!(cleared, InstallRecordOutcome::None);
        assert!(path.exists());
    }
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _ = tokio::fs::remove_dir_all(&dir).await;
}
