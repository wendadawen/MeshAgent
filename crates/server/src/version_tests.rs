//! 版本号解析、免审工具闸门与启动回滚单测。

use super::{parse_plist_short_version, server_version};

#[test]
fn parses_macos_info_plist_short_version() {
    let xml = r#"
<dict>
  <key>CFBundleName</key>
  <string>MeshAgent</string>
  <key>CFBundleShortVersionString</key>
  <string>0.7.16</string>
</dict>
"#;
    assert_eq!(parse_plist_short_version(xml).as_deref(), Some("0.7.16"));
    assert_eq!(parse_plist_short_version("<dict></dict>"), None);
}

#[test]
fn embeds_workspace_build_version_without_manifest_dir() {
    let built = env!("MESHAGENT_BUILD_VERSION");
    assert!(!built.trim().is_empty());
    assert_ne!(built, "0.0.0");
    assert_ne!(built, env!("CARGO_PKG_VERSION"));
    assert!(!server_version().trim().is_empty());
}

mod build_version_parser_tests {
    include!("../../build_version.rs");

    #[test]
    fn parses_semver_inline_and_unicode_and_rejects_bad_headers() {
        assert_eq!(
            parse_workspace_release_version(
                "[workspace.metadata.meshagent]\nversion = \"\\u0030.8.53\"\n"
            )
            .as_deref(),
            Some("0.8.53")
        );
        assert_eq!(
            parse_workspace_release_version(
                "[workspace.metadata]\nmeshagent = { version = '0.8.53-rc.1+build.2' }\n"
            )
            .as_deref(),
            Some("0.8.53-rc.1+build.2")
        );
        assert_eq!(
            parse_workspace_release_version(
                "[workspace.metadata.meshagent]\n[[other]]\nversion = \"1.0.0\"\n"
            ),
            None
        );
        assert_eq!(
            parse_workspace_release_version(
                "[workspace.metadata.meshagent]\n[broken\nversion = \"1.0.0\"\n"
            ),
            None
        );
        assert_eq!(
            parse_workspace_release_version(
                "[workspace.metadata.meshagent]\nversion = \"not-semver\"\n"
            ),
            None
        );
    }
}

#[test]
fn bg_tool_auto_approve_is_disabled_when_mesh_bg_not_mounted() {
    assert!(!super::should_auto_approve_bg_tool(
        true,
        "mcp__mesh_bg__mesh_bg_list"
    ));
    assert!(super::should_auto_approve_bg_tool(
        false,
        "mcp__mesh_bg__mesh_bg_list"
    ));
    assert!(!super::should_auto_approve_bg_tool(
        false,
        "mcp__mesh_bg__mesh_bg_run"
    ));
}

#[tokio::test]
async fn start_server_failure_detaches_log_and_releases_data_lock() {
    crate::logging::init_stderr_logging();
    let dir = std::env::temp_dir().join(format!("mesh-start-fail-{}", uuid::Uuid::new_v4()));
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bind_addr = occupied.local_addr().unwrap().to_string();
    let res = crate::start_server(crate::ServerConfig {
        bind_addr,
        data_dir: dir.clone(),
        node_name: "fail-node".into(),
        drivers: crate::DriverSet::MockOnly,
    })
    .await;
    assert!(matches!(res, Err(crate::ServerError::Transport(_))));
    assert!(!crate::logging::is_log_attached_for(&dir));
    let relock = crate::fs_util::acquire_data_dir_lock(&dir);
    assert!(relock.is_ok(), "启动失败回滚后必须立即释放数据目录独占锁");
    drop(relock);
    drop(occupied);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn start_server_with_cancel_returns_early_without_touching_data_dir() {
    crate::logging::init_stderr_logging();
    let dir = std::env::temp_dir().join(format!("mesh-start-cancel-{}", uuid::Uuid::new_v4()));
    let (_tx, rx) = tokio::sync::watch::channel(true);
    let res = crate::start_server_with_cancel(
        crate::ServerConfig {
            bind_addr: "127.0.0.1:0".into(),
            data_dir: dir.clone(),
            node_name: "cancel-node".into(),
            drivers: crate::DriverSet::MockOnly,
        },
        Some(rx),
    )
    .await;
    assert!(matches!(res, Ok(None)));
    assert!(!dir.exists(), "已预置取消时不得创建数据目录或触碰 hub.lock");
    assert!(!crate::logging::is_log_attached_for(&dir));
}

#[tokio::test]
async fn startup_rollback_waits_detached_removes_owned_files_and_drop_cleans_if_cancelled() {
    crate::logging::init_stderr_logging();
    let dir = std::env::temp_dir().join(format!("mesh-rb-wait-{}", uuid::Uuid::new_v4()));
    let lock = crate::fs_util::acquire_data_dir_lock(&dir).unwrap();
    crate::logging::attach_log_file(&dir);
    let rb = crate::StartupRollback::new(dir.clone(), lock);
    let pid = rb.pid;
    let permit = rb.detached_tasks.track();
    let disc = dir.join("server.json");
    let act = dir.join("runtime/activity.json");
    std::fs::create_dir_all(dir.join("runtime")).unwrap();
    std::fs::write(&disc, format!(r#"{{"pid":{pid}}}"#)).unwrap();
    std::fs::write(&act, format!(r#"{{"pid":{pid}}}"#)).unwrap();

    // 1. 回滚期间只要仍有在途后台任务，既不删除发现文件也不释放 hub.lock；取消 rollback() 时 Drop 仍同步兜底清理。
    {
        let mut fut = std::pin::pin!(rb.rollback());
        assert!(futures_util::poll!(&mut fut).is_pending());
        assert!(disc.exists() && act.exists());
        assert!(crate::fs_util::acquire_data_dir_lock(&dir).is_err());
    }
    assert!(!disc.exists() && !act.exists());
    assert!(!crate::logging::is_log_attached_for(&dir));
    assert!(crate::fs_util::acquire_data_dir_lock(&dir).is_ok());
    drop(permit);

    // 2. 正常完成 rollback() 时在释放 permit 后清理本 PID 文件，且 Drop 与 rollback() 均不误删异 PID 文件。
    let other_pid = pid.wrapping_add(1).max(1);
    let foreign_disc = format!(r#"{{"pid":{other_pid}}}"#);
    std::fs::write(&disc, &foreign_disc).unwrap();
    std::fs::write(&act, &foreign_disc).unwrap();
    let lock_f = crate::fs_util::acquire_data_dir_lock(&dir).unwrap();
    crate::logging::attach_log_file(&dir);
    let rb_drop = crate::StartupRollback::new(dir.clone(), lock_f);
    drop(rb_drop);
    assert_eq!(std::fs::read_to_string(&disc).unwrap(), foreign_disc);
    assert_eq!(std::fs::read_to_string(&act).unwrap(), foreign_disc);

    let lock_f2 = crate::fs_util::acquire_data_dir_lock(&dir).unwrap();
    crate::logging::attach_log_file(&dir);
    let rb_ok = crate::StartupRollback::new(dir.clone(), lock_f2);
    rb_ok.rollback().await;
    assert_eq!(std::fs::read_to_string(&disc).unwrap(), foreign_disc);
    assert_eq!(std::fs::read_to_string(&act).unwrap(), foreign_disc);

    let lock2 = crate::fs_util::acquire_data_dir_lock(&dir).unwrap();
    crate::logging::attach_log_file(&dir);
    let rb2 = crate::StartupRollback::new(dir.clone(), lock2);
    let p2 = rb2.detached_tasks.track();
    std::fs::write(&disc, format!(r#"{{"pid":{}}}"#, rb2.pid)).unwrap();
    let task = tokio::spawn(rb2.rollback());
    tokio::task::yield_now().await;
    assert!(disc.exists());
    drop(p2);
    tokio::time::timeout(std::time::Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    assert!(!disc.exists() && !crate::logging::is_log_attached_for(&dir));
    assert!(crate::fs_util::acquire_data_dir_lock(&dir).is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}
