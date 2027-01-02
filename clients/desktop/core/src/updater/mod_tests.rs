//! 桌面端更新策略、预约代际握手、冷却节流、共享预下载与官方源校验单元测试。

use std::sync::{Arc, Mutex};

use mesh_protocol::{ErrorCode, PROTOCOL_VERSION};
use mesh_updater::{
    ProbeOutcome, UpdateErrorReason, UpdateKind, UpdateStateDto, VerifiedDesktopRelease,
};
use tokio::sync::mpsc;
use url::Url;

use crate::commands::{CoreConfig, HostEvent, HostEventSink};
use crate::local_hub::{LocalHub, LocalHubRuntimeSummary};

use super::schedule::{eval_deferred_poll, record_bg_check_timestamp, should_trigger_resume_check};
use super::{
    BgCheckOutcome, InstallOptions, InstallStrategy, PendingDesktopRelease, PendingDesktopUpdate,
    UpdaterManager, decide_install_strategy,
};

fn busy_summary(
    protocol_version: Option<u16>,
    sessions: usize,
    bg: usize,
    activity_known: bool,
) -> LocalHubRuntimeSummary {
    LocalHubRuntimeSummary {
        state: crate::local_hub::HubState::Running,
        pid: Some(4242),
        target: "127.0.0.1:39771".into(),
        version: Some("0.10.4".into()),
        protocol_version,
        embedded: true,
        active_sessions: sessions,
        active_bg_tasks: bg,
        activity_known,
    }
}

fn test_release(version: &str) -> Result<PendingDesktopRelease, String> {
    let url = Url::parse(&format!(
        "https://github.com/wendadawen/MeshAgent/releases/download/v{version}/MeshAgent.app.tar.gz"
    ))
    .map_err(|e| e.to_string())?;
    Ok(PendingDesktopRelease::Native(VerifiedDesktopRelease {
        version: version.into(),
        url,
        signature: "sig".into(),
        size: None,
        notes: Some("notes".into()),
        protocol_version: Some(PROTOCOL_VERSION),
        winning_prefix: None,
    }))
}

fn test_manager(dir: &tempfile::TempDir) -> (Arc<UpdaterManager>, mpsc::Receiver<HostEvent>) {
    let (tx, rx) = mpsc::channel(64);
    let (closed_tx, _closed_rx) = tokio::sync::watch::channel(false);
    let config = CoreConfig {
        app_version: "0.10.4".into(),
        app_data_dir: dir.path().join("data"),
        app_cache_dir: dir.path().join("cache"),
        downloads_dir: dir.path().join("downloads"),
        app_bundle_path: None,
    };
    let hub = Arc::new(LocalHub::new());
    let mgr = Arc::new(UpdaterManager {
        config,
        local_hub: hub,
        sink: HostEventSink::bounded(tx, closed_tx),
        core: Default::default(),
        active_ui: Mutex::new(None),
        deferred: Mutex::new(Default::default()),
        prefetch: Default::default(),
        probe_epoch: Default::default(),
    });
    (mgr, rx)
}

#[test]
fn install_strategy_preserves_busy_hub_when_protocol_matches() {
    let busy = busy_summary(Some(PROTOCOL_VERSION), 1, 1, true);
    assert_eq!(
        decide_install_strategy(&busy, Some(PROTOCOL_VERSION), InstallOptions::default()),
        InstallStrategy::PreserveRunningHub
    );
    let legacy_busy = busy_summary(None, 0, 0, false);
    assert_eq!(
        decide_install_strategy(
            &legacy_busy,
            Some(PROTOCOL_VERSION),
            InstallOptions {
                local_sessions_busy: 2,
                ..Default::default()
            }
        ),
        InstallStrategy::PreserveRunningHub
    );
}

#[test]
fn install_strategy_and_deferred_poll_treat_unknown_activity_as_busy() {
    let unknown = busy_summary(Some(PROTOCOL_VERSION), 0, 0, false);
    // 活跃状态未知 + 跨协议或 defer_if_busy 时必须保守视为忙碌，严禁自动停服重启。
    assert_eq!(
        decide_install_strategy(
            &unknown,
            Some(PROTOCOL_VERSION + 1),
            InstallOptions::default()
        ),
        InstallStrategy::DeferUntilIdle { active_work: 1 }
    );
    assert_eq!(
        decide_install_strategy(
            &unknown,
            Some(PROTOCOL_VERSION),
            InstallOptions {
                defer_if_busy: true,
                local_sessions_busy: 3,
                ..Default::default()
            }
        ),
        InstallStrategy::DeferUntilIdle { active_work: 3 }
    );
    assert_eq!(
        eval_deferred_poll(&unknown, InstallOptions::default()),
        Some(1)
    );
    assert_eq!(
        eval_deferred_poll(
            &unknown,
            InstallOptions {
                local_sessions_busy: 2,
                ..Default::default()
            }
        ),
        Some(2)
    );
    let confirmed_idle = busy_summary(Some(PROTOCOL_VERSION), 0, 0, true);
    assert_eq!(
        eval_deferred_poll(&confirmed_idle, InstallOptions::default()),
        None
    );
    let confirmed_busy = busy_summary(Some(PROTOCOL_VERSION), 1, 2, true);
    assert_eq!(
        eval_deferred_poll(&confirmed_busy, InstallOptions::default()),
        Some(3)
    );
    let stopped = LocalHubRuntimeSummary {
        state: crate::local_hub::HubState::Stopped,
        ..Default::default()
    };
    assert_eq!(
        eval_deferred_poll(&stopped, InstallOptions::default()),
        None
    );
}

#[test]
fn install_strategy_defers_on_protocol_mismatch_and_stops_when_idle_or_forced() {
    let busy = busy_summary(Some(PROTOCOL_VERSION), 2, 1, true);
    assert_eq!(
        decide_install_strategy(&busy, Some(PROTOCOL_VERSION + 1), InstallOptions::default()),
        InstallStrategy::DeferUntilIdle { active_work: 3 }
    );
    assert_eq!(
        decide_install_strategy(
            &busy,
            Some(PROTOCOL_VERSION),
            InstallOptions {
                defer_if_busy: true,
                ..Default::default()
            }
        ),
        InstallStrategy::DeferUntilIdle { active_work: 3 }
    );
    assert_eq!(
        decide_install_strategy(
            &busy,
            Some(PROTOCOL_VERSION + 1),
            InstallOptions {
                force_hub_restart: true,
                ..Default::default()
            }
        ),
        InstallStrategy::StopAndRestartHub
    );
    let idle = busy_summary(Some(PROTOCOL_VERSION), 0, 0, true);
    assert_eq!(
        decide_install_strategy(&idle, Some(PROTOCOL_VERSION + 1), InstallOptions::default()),
        InstallStrategy::StopAndRestartHub
    );
}

#[tokio::test]
async fn failed_install_reports_target_and_retries_the_same_version() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|err| err.to_string())?;
    let (mgr, _events) = test_manager(&dir);
    mgr.core.set_pending(Some(PendingDesktopUpdate {
        release: test_release("0.11.0")?,
        cached_path: None,
    }));
    // 测试环境没有可覆盖的应用包，安装必然在下载前失败。
    for _ in 0..2 {
        assert!(mgr.install_manual(InstallOptions::default()).await.is_err());
        assert!(matches!(
            mgr.state_snapshot(),
            UpdateStateDto::Error {
                reason: UpdateErrorReason::Install,
                target: Some(target),
                ..
            } if target.version == "0.11.0" && target.update_kind == UpdateKind::Native
        ));
    }
    Ok(())
}

#[test]
fn resume_check_cooldown_guards_against_window_focus_storms() {
    assert!(!should_trigger_resume_check(5, 0, 12, 1800));
    assert!(should_trigger_resume_check(12, 0, 12, 1800));
    assert!(!should_trigger_resume_check(100, 12, 12, 1800));
    assert!(should_trigger_resume_check(1812, 12, 12, 1800));
    record_bg_check_timestamp(BgCheckOutcome::Skipped, 999);
    record_bg_check_timestamp(BgCheckOutcome::Ran, 0);
    assert!(super::schedule::last_bg_check_secs() >= 1);
}

#[tokio::test]
async fn cancel_deferred_respects_generation_and_never_overwrites_installing() -> Result<(), String>
{
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let (mgr, _rx) = test_manager(&dir);
    let rel = test_release("0.10.5")?;
    mgr.core.set_pending(Some(PendingDesktopUpdate {
        release: rel,
        cached_path: None,
    }));

    // 1. 正在 Installing 时调用 cancel_deferred_install 不得覆盖为 Idle/Available。
    mgr.publish(UpdateStateDto::Installing {
        current: "0.10.4".into(),
        version: "0.10.5".into(),
        update_kind: None,
    });
    mgr.cancel_deferred_install();
    assert!(matches!(
        mgr.state_snapshot(),
        UpdateStateDto::Installing { .. }
    ));

    // 2. 已取消的预约代际调用 install_from_watcher 必须直接返回 Ok(()) 且不触发安装。
    let (generation, _rx_cancel) = mgr.arm_deferred_watcher();
    mgr.publish(UpdateStateDto::WaitingIdle {
        current: "0.10.4".into(),
        version: "0.10.5".into(),
        active_work: 1,
    });
    mgr.cancel_deferred_install();
    assert!(matches!(
        mgr.state_snapshot(),
        UpdateStateDto::Available { .. }
    ));
    assert!(!mgr.take_deferred_for_install(generation));
    assert!(
        mgr.install_from_watcher(generation, InstallOptions::default())
            .await
            .is_ok()
    );

    // 3. 守望者遇 RateLimited 退出时必须离开 WaitingIdle，避免前端永久卡死。
    let (gen2, _rx2) = mgr.arm_deferred_watcher();
    mgr.publish(UpdateStateDto::WaitingIdle {
        current: "0.10.4".into(),
        version: "0.10.5".into(),
        active_work: 1,
    });
    mgr.abort_deferred_if_active(gen2, "更新操作繁忙".into());
    assert!(matches!(
        mgr.state_snapshot(),
        UpdateStateDto::Error { message, .. } if message == "更新操作繁忙"
    ));
    assert!(!mgr.has_active_deferred_watcher());
    Ok(())
}

#[tokio::test]
async fn manual_check_official_error_keeps_pending_and_never_publishes_up_to_date()
-> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let (mgr, _rx) = test_manager(&dir);
    let rel = test_release("0.10.5")?;
    mgr.core.set_pending(Some(PendingDesktopUpdate {
        release: rel,
        cached_path: None,
    }));

    let state = mgr
        .apply_manual_check_outcome(
            "0.10.4",
            Ok(ProbeOutcome::UpToDate {
                official_error: Some("timeout".into()),
            }),
        )
        .await
        .map_err(|e| e.detail)?;
    assert!(
        matches!(state, UpdateStateDto::Available { ref version, .. } if version == "0.10.5"),
        "已有 pending 时 official_error 不得发 UpToDate 掩盖横幅: {state:?}"
    );

    mgr.core.take_pending();
    let err = mgr
        .apply_manual_check_outcome(
            "0.10.4",
            Ok(ProbeOutcome::UpToDate {
                official_error: Some("timeout".into()),
            }),
        )
        .await
        .expect_err("无 pending 且官方源失败时不应谎报 UpToDate");
    assert_eq!(err.code, ErrorCode::Unknown);
    assert!(err.detail.contains("timeout"));
    Ok(())
}

#[tokio::test]
async fn background_result_yields_to_user_operation_and_version_change() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let (mgr, _rx) = test_manager(&dir);
    let rel = test_release("0.10.5")?;

    // 用户操作持锁或检查期间版本已变化时，后台结果不得覆盖状态。
    let guard = mgr.core.try_lock_operation().ok_or("应能加锁")?;
    let mut prefetch = None;
    let outcome = mgr
        .commit_background_release(0, "0.10.4".into(), rel.clone(), |r| prefetch = Some(r))
        .await;
    assert_eq!(outcome, BgCheckOutcome::Skipped);
    assert!(prefetch.is_none());
    drop(guard);
    let outcome = mgr
        .commit_background_release(0, "0.10.3".into(), rel.clone(), |r| prefetch = Some(r))
        .await;
    assert_eq!(outcome, BgCheckOutcome::Skipped);
    assert!(mgr.core.with_pending(|p| p.is_none()));

    mgr.apply_manual_check_outcome(
        "0.10.4",
        Ok(ProbeOutcome::Found {
            release: test_release("0.10.6")?,
            winning_prefix: None,
        }),
    )
    .await
    .map_err(|e| e.detail)?;
    let stale = mgr
        .commit_background_release(0, "0.10.4".into(), rel.clone(), |r| prefetch = Some(r))
        .await;
    assert_eq!(stale, BgCheckOutcome::Skipped);
    assert!(prefetch.is_none());
    assert!(
        matches!(mgr.state_snapshot(),UpdateStateDto::Available{version,..} if version=="0.10.6")
    );
    let outcome = mgr
        .commit_background_release(1, "0.10.4".into(), test_release("0.10.7")?, |r| {
            prefetch = Some(r)
        })
        .await;
    assert_eq!(outcome, BgCheckOutcome::Ran);
    assert!(prefetch.is_some());
    assert!(matches!(
        mgr.state_snapshot(),
        UpdateStateDto::Available { .. }
    ));
    assert!(mgr.core.try_lock_operation().is_some());
    Ok(())
}

#[tokio::test]
async fn background_prefetch_allows_lock_free_check_and_manual_adoption() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let (mgr, _rx) = test_manager(&dir);
    let done_tx = mgr.prefetch.insert_for_test("0.10.5", 42);
    // 预下载进行期间，core.operation 必须保持空闲，手动检查/安装不得被卡死。
    assert!(mgr.core.try_lock_operation().is_some());
    assert!(mgr.prefetch.is_downloading(&test_release("0.10.5")?));

    let adopted = mgr
        .prefetch
        .try_adopt(&test_release("0.10.5")?)
        .ok_or("should adopt matching prefetch")?;
    assert_eq!(adopted.percent, 42);
    let fake_path = dir.path().join("MeshAgent-v0.10.5.app.tar.gz");
    let _ = done_tx.send(Some(Ok(fake_path.clone())));
    assert!(matches!(
        adopted.wait().await,
        super::prefetch::AdoptedOutcome::Ready(p) if p == fake_path
    ));
    Ok(())
}

#[tokio::test]
async fn ui_check_official_error_preserves_pending_ui_and_initial_ui_checks_protocol()
-> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let (mgr, _rx) = test_manager(&dir);

    // 1. UI 检查返回 official_error 或 Err 时不得清空已有待装 UI 缓存。
    let ui_url =
        Url::parse("https://github.com/wendadawen/MeshAgent/releases/download/v0.10.5/ui.tar.gz")
            .map_err(|e| e.to_string())?;
    mgr.core.set_pending(Some(PendingDesktopUpdate {
        release: PendingDesktopRelease::Ui(mesh_updater::VerifiedUiRelease {
            version: "0.10.5".into(),
            min_native_version: "0.10.4".into(),
            protocol_version: PROTOCOL_VERSION,
            url: ui_url,
            sha256: "abc".into(),
            size: 10,
            notes: None,
            winning_prefix: None,
        }),
        cached_path: None,
    }));
    let merged_warn = Ok(mesh_updater::merge_ui_check_outcome(
        None,
        Ok(ProbeOutcome::UpToDate {
            official_error: Some("ui-timeout".into()),
        }),
        PendingDesktopRelease::Ui,
    ));
    let kept = mgr
        .apply_manual_check_outcome("0.10.4", merged_warn)
        .await
        .map_err(|e| e.detail)?;
    assert!(matches!(kept, UpdateStateDto::Available { ref version, .. } if version == "0.10.5"));
    assert!(mgr.core.with_pending(|p| p.is_some()));

    let merged_err = Ok(mesh_updater::merge_ui_check_outcome(
        None,
        Err("ui-net-err".into()),
        PendingDesktopRelease::Ui,
    ));
    let kept2 = mgr
        .apply_manual_check_outcome("0.10.4", merged_err)
        .await
        .map_err(|e| e.detail)?;
    assert!(matches!(kept2, UpdateStateDto::Available { ref version, .. } if version == "0.10.5"));
    assert!(mgr.core.with_pending(|p| p.is_some()));

    // 无待装项也必须报告检查失败。
    assert!(matches!(
        mesh_updater::merge_ui_check_outcome(
            None,
            Err("ui-net-err".into()),
            PendingDesktopRelease::Ui,
        ),
        ProbeOutcome::UpToDate {
            official_error: Some(_)
        }
    ));

    // 2. resolve_initial_ui 强制校验 protocol_version，并在 rollback_unconfirmed_ui 时同步清内存与磁盘。
    let bundle_dir = mgr.config.app_data_dir.join("ui-bundles/v0.10.5");
    std::fs::create_dir_all(&bundle_dir).map_err(|e| e.to_string())?;
    std::fs::write(bundle_dir.join("index.html"), b"<html>hot</html>")
        .map_err(|e| e.to_string())?;
    let active_path = mgr.config.app_data_dir.join("ui-bundles/active.json");
    let write_active = |proto: u16, confirmed: bool| -> Result<(), String> {
        let json = serde_json::json!({
            "version": "0.10.5",
            "min_native_version": "0.10.4",
            "protocol_version": proto,
            "bundle_dir": "v0.10.5",
            "confirmed": confirmed,
            "boot_attempts": 0,
        });
        std::fs::write(&active_path, json.to_string()).map_err(|e| e.to_string())
    };

    write_active(PROTOCOL_VERSION + 1, true)?;
    assert_eq!(mgr.resolve_initial_ui(), None);
    assert_eq!(mgr.effective_version(), "0.10.4");

    write_active(PROTOCOL_VERSION, false)?;
    let init = mgr
        .resolve_initial_ui()
        .ok_or("应命中匹配协议版本的热更包")?;
    assert!(!init.confirmed);
    assert_eq!(mgr.effective_version(), "0.10.4");
    assert!(!mgr.confirm_ui_ready(&init.version));
    let bundle = mesh_updater::ResolvedUiBundle {
        version: init.version.clone(),
        dir: bundle_dir.clone(),
        confirmed: false,
    };
    mgr.select_ui(Some(bundle.clone()));
    assert!(!mgr.confirm_ui_ready("0.10.4"));
    assert_eq!(mgr.effective_version(), "0.10.5");
    assert!(mgr.rollback_unconfirmed_ui());
    assert!(!active_path.exists());
    assert_eq!(mgr.effective_version(), "0.10.4");
    assert!(!mgr.rollback_unconfirmed_ui());
    write_active(PROTOCOL_VERSION, false)?;
    mgr.select_ui(Some(bundle));
    assert!(mgr.confirm_ui_ready(&init.version));
    assert!(mgr.resolve_initial_ui().is_some_and(|b| b.confirmed));
    Ok(())
}

#[tokio::test]
async fn unavailable_probe_never_authorizes_automatic_stop()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let hub = LocalHub::with_options(crate::local_hub::LocalHubOptions {
        data_dir: Some(dir.path().to_owned()),
        ..Default::default()
    });
    let lock = std::fs::File::create(dir.path().join(mesh_protocol::HUB_LOCK_FILE))?;
    lock.lock()?;
    let summary = hub.runtime_summary().await;
    let opts = InstallOptions {
        defer_if_busy: true,
        local_sessions_busy: 2,
        ..Default::default()
    };
    assert!(!summary.is_idle_confirmed());
    assert_eq!(eval_deferred_poll(&summary, opts), Some(2));
    assert_eq!(
        decide_install_strategy(&summary, Some(PROTOCOL_VERSION), opts),
        InstallStrategy::DeferUntilIdle { active_work: 2 }
    );
    lock.unlock()?;
    assert!(hub.runtime_summary().await.is_idle_confirmed());
    Ok(())
}
