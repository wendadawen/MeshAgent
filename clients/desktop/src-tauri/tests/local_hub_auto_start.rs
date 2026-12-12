//! 本机 Hub 登录自启受控临时目录测试：
//! 全程仅使用自建临时目录与合成 `.app` / plist，绝不接触真实登录项、系统服务、用户设置或真实 Hub。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use mesh_desktop::local_hub::{AutoStartError, LocalHub, LocalHubOptions};
use mesh_protocol::{ErrorCode, ErrorPayload};

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create(tag: &str) -> Result<Self, String> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|err| err.to_string())?
            .as_nanos();
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mesh-desktop-autostart-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).map_err(|err| err.to_string())?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(target_os = "macos")]
mod macos_tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use mesh_desktop::local_hub::{LAUNCH_AGENT_FILE, LAUNCH_AGENT_LABEL};

    use super::*;

    /// 在临时目录构造合成 `.app` 包和不可被执行的桩 `mesh-server`（若被误执行会写 marker）。
    fn create_synthetic_app(
        bundle_dir: &Path,
        spawn_marker: &Path,
        with_info_plist: bool,
        executable: bool,
    ) -> Result<PathBuf, String> {
        let contents = bundle_dir.join("Contents");
        let macos = contents.join("MacOS");
        std::fs::create_dir_all(&macos).map_err(|err| err.to_string())?;
        if with_info_plist {
            std::fs::write(
                contents.join("Info.plist"),
                "<plist version=\"1.0\"><dict/></plist>\n",
            )
            .map_err(|err| err.to_string())?;
        }
        let server_bin = macos.join("mesh-server");
        let stub = format!("#!/bin/sh\necho spawned > \"{}\"\n", spawn_marker.display());
        std::fs::write(&server_bin, stub).map_err(|err| err.to_string())?;
        let mode = if executable { 0o755 } else { 0o644 };
        std::fs::set_permissions(&server_bin, std::fs::Permissions::from_mode(mode))
            .map_err(|err| err.to_string())?;
        Ok(server_bin)
    }

    #[tokio::test]
    async fn default_disabled_and_reading_status_never_writes_config_or_spawns_server()
    -> Result<(), String> {
        let root = TempDirGuard::create("read-only")?;
        let spawn_marker = root.path().join("must-not-spawn.marker");
        let app_dir = root.path().join("My Apps").join("Mesh Agent.app");
        let server_bin = create_synthetic_app(&app_dir, &spawn_marker, true, true)?;
        let data_dir = root.path().join("My Data").join("Mesh Home");
        let agents_dir = root.path().join("User Library").join("Launch Agents");

        let hub = LocalHub::with_options(LocalHubOptions {
            data_dir: Some(data_dir.clone()),
            bind_addr: None,
            server_bin: Some(server_bin),
            launch_agents_dir: Some(agents_dir.clone()),
        });

        for _ in 0..3 {
            let status = hub.status().await;
            assert!(status.supported);
            assert!(!status.running);
            assert!(status.pairing_code.is_none());
            assert_eq!(status.auto_start_supported, Some(true));
            assert_eq!(status.auto_start_enabled, Some(false));
        }

        assert!(!agents_dir.exists());
        assert!(!data_dir.exists());
        assert!(!spawn_marker.exists());
        Ok(())
    }

    #[tokio::test]
    async fn enable_and_disable_are_idempotent_with_spaces_and_no_keep_alive() -> Result<(), String>
    {
        let root = TempDirGuard::create("idempotent")?;
        let spawn_marker = root.path().join("must-not-spawn.marker");
        let app_dir = root.path().join("My Apps").join("Mesh & Agent's.app");
        let server_bin = create_synthetic_app(&app_dir, &spawn_marker, true, true)?;
        let data_dir = root.path().join("My Data").join("Hub Home & Notes");
        let agents_dir = root.path().join("User Library").join("Launch Agents");
        let plist_path = agents_dir.join(LAUNCH_AGENT_FILE);

        let hub = LocalHub::with_options(LocalHubOptions {
            data_dir: Some(data_dir.clone()),
            bind_addr: None,
            server_bin: Some(server_bin.clone()),
            launch_agents_dir: Some(agents_dir.clone()),
        });

        // 未开启时先关闭应幂等成功，且不创建目录。
        let disabled_first = hub
            .set_auto_start(false)
            .await
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(disabled_first.auto_start_supported, Some(true));
        assert_eq!(disabled_first.auto_start_enabled, Some(false));
        assert!(!agents_dir.exists());

        // 首次开启：写入有效 plist（无 KeepAlive），不启动服务、不建 data_dir。
        let enabled_first = hub
            .set_auto_start(true)
            .await
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(enabled_first.auto_start_supported, Some(true));
        assert_eq!(enabled_first.auto_start_enabled, Some(true));
        assert!(!enabled_first.running);
        assert!(plist_path.is_file());
        assert!(!data_dir.exists());
        assert!(!spawn_marker.exists());

        let content_first = std::fs::read_to_string(&plist_path).map_err(|err| err.to_string())?;
        assert!(content_first.contains(&format!("<string>{LAUNCH_AGENT_LABEL}</string>")));
        assert!(content_first.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(content_first.contains("<key>KeepAlive</key>\n  <false/>"));
        assert!(content_first.contains("Mesh &amp; Agent&apos;s.app/Contents/MacOS/mesh-server"));
        assert!(content_first.contains("Hub Home &amp; Notes"));

        // 重复开启保持幂等且内容不变。
        let enabled_second = hub
            .set_auto_start(true)
            .await
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(enabled_second.auto_start_enabled, Some(true));
        let content_second = std::fs::read_to_string(&plist_path).map_err(|err| err.to_string())?;
        assert_eq!(content_second, content_first);

        // 移动应用到新的含空格目录后再次开启，应原子更新为新路径。
        let moved_app_dir = root.path().join("Relocated Apps").join("Mesh Agent 2.app");
        let moved_bin = create_synthetic_app(&moved_app_dir, &spawn_marker, true, true)?;
        let moved_hub = LocalHub::with_options(LocalHubOptions {
            data_dir: Some(data_dir.clone()),
            bind_addr: None,
            server_bin: Some(moved_bin),
            launch_agents_dir: Some(agents_dir.clone()),
        });
        let updated = moved_hub
            .set_auto_start(true)
            .await
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(updated.auto_start_enabled, Some(true));
        let updated_content =
            std::fs::read_to_string(&plist_path).map_err(|err| err.to_string())?;
        assert!(
            updated_content.contains("Relocated Apps/Mesh Agent 2.app/Contents/MacOS/mesh-server")
        );

        // 显式关闭后移除配置；再次关闭保持幂等。
        let off_first = moved_hub
            .set_auto_start(false)
            .await
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(off_first.auto_start_enabled, Some(false));
        assert!(!plist_path.exists());

        let off_second = moved_hub
            .set_auto_start(false)
            .await
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(off_second.auto_start_enabled, Some(false));
        assert!(!spawn_marker.exists());
        Ok(())
    }

    #[tokio::test]
    async fn refuses_to_overwrite_or_delete_foreign_entries_and_symlinks() -> Result<(), String> {
        let root = TempDirGuard::create("foreign-guard")?;
        let spawn_marker = root.path().join("must-not-spawn.marker");
        let app_dir = root.path().join("My Apps").join("MeshAgent.app");
        let server_bin = create_synthetic_app(&app_dir, &spawn_marker, true, true)?;
        let data_dir = root.path().join("home");
        let agents_dir = root.path().join("LaunchAgents");
        std::fs::create_dir_all(&agents_dir).map_err(|err| err.to_string())?;
        let plist_path = agents_dir.join(LAUNCH_AGENT_FILE);

        let hub = LocalHub::with_options(LocalHubOptions {
            data_dir: Some(data_dir),
            bind_addr: None,
            server_bin: Some(server_bin),
            launch_agents_dir: Some(agents_dir),
        });

        // 1. 同名但非本应用生成的 plist（即使 Label 相同）绝不覆盖或删除。
        let foreign_xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<plist version=\"1.0\"><dict>\n\
  <key>Label</key><string>{LAUNCH_AGENT_LABEL}</string>\n\
  <key>ProgramArguments</key><array><string>/usr/local/bin/other-service</string></array>\n\
  <key>RunAtLoad</key><true/>\n\
</dict></plist>\n"
        );
        std::fs::write(&plist_path, &foreign_xml).map_err(|err| err.to_string())?;
        let status = hub.status().await;
        assert_eq!(status.auto_start_supported, Some(true));
        assert_eq!(status.auto_start_enabled, Some(false));

        let err_on = hub
            .set_auto_start(true)
            .await
            .err()
            .ok_or("应拒绝覆盖外部 plist")?;
        assert!(matches!(err_on, AutoStartError::Conflict(_)));
        assert_eq!(ErrorPayload::from(err_on).code, ErrorCode::Forbidden);
        assert_eq!(
            std::fs::read_to_string(&plist_path).map_err(|err| err.to_string())?,
            foreign_xml
        );

        let err_off = hub
            .set_auto_start(false)
            .await
            .err()
            .ok_or("应拒绝删除外部 plist")?;
        assert!(matches!(err_off, AutoStartError::Conflict(_)));
        assert_eq!(
            std::fs::read_to_string(&plist_path).map_err(|err| err.to_string())?,
            foreign_xml
        );

        // 2. 同名符号链接（即使指向合法内容）也绝不跟随、覆盖或删除。
        std::fs::remove_file(&plist_path).map_err(|err| err.to_string())?;
        let decoy = root.path().join("decoy.plist");
        std::fs::write(&decoy, "do-not-touch").map_err(|err| err.to_string())?;
        symlink(&decoy, &plist_path).map_err(|err| err.to_string())?;

        assert_eq!(hub.status().await.auto_start_enabled, Some(false));
        assert!(matches!(
            hub.set_auto_start(true).await,
            Err(AutoStartError::Conflict(_))
        ));
        assert!(matches!(
            hub.set_auto_start(false).await,
            Err(AutoStartError::Conflict(_))
        ));
        assert!(
            std::fs::symlink_metadata(&plist_path)
                .map_err(|err| err.to_string())?
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(&decoy).map_err(|err| err.to_string())?,
            "do-not-touch"
        );

        // 3. 非 UTF-8 二进制同名文件同样受保护。
        std::fs::remove_file(&plist_path).map_err(|err| err.to_string())?;
        let raw_bytes = [0x62_u8, 0x70, 0x6c, 0x69, 0x73, 0x74, 0xff, 0xfe];
        std::fs::write(&plist_path, raw_bytes).map_err(|err| err.to_string())?;
        assert!(matches!(
            hub.set_auto_start(true).await,
            Err(AutoStartError::Conflict(_))
        ));
        assert!(matches!(
            hub.set_auto_start(false).await,
            Err(AutoStartError::Conflict(_))
        ));
        assert_eq!(
            std::fs::read(&plist_path).map_err(|err| err.to_string())?,
            raw_bytes
        );
        assert!(!spawn_marker.exists());
        Ok(())
    }

    #[tokio::test]
    async fn unreliable_mac_install_scenarios_report_unsupported_and_never_write()
    -> Result<(), String> {
        let root = TempDirGuard::create("unreliable")?;
        let spawn_marker = root.path().join("must-not-spawn.marker");
        let data_dir = root.path().join("home");
        let agents_dir = root.path().join("LaunchAgents");

        // 场景 1：非 .app 路径（开发目录）
        let dev_bin = root.path().join("debug").join("mesh-server");
        std::fs::create_dir_all(dev_bin.parent().ok_or("缺少父目录")?)
            .map_err(|err| err.to_string())?;
        std::fs::write(&dev_bin, "#!/bin/sh\n").map_err(|err| err.to_string())?;
        std::fs::set_permissions(&dev_bin, std::fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;

        // 场景 2：缺少 Info.plist 的不完整 .app 包
        let broken_app =
            create_synthetic_app(&root.path().join("Broken.app"), &spawn_marker, false, true)?;

        // 场景 3：mesh-server 不可执行
        let non_exec_app =
            create_synthetic_app(&root.path().join("NonExec.app"), &spawn_marker, true, false)?;

        // 场景 4：位于 AppTranslocation 临时隔离路径
        let translocated_app = create_synthetic_app(
            &root
                .path()
                .join("AppTranslocation")
                .join("UUID-1")
                .join("d")
                .join("MeshAgent.app"),
            &spawn_marker,
            true,
            true,
        )?;

        // 场景 5：位于 .Trash 路径
        let trash_app = create_synthetic_app(
            &root.path().join(".Trash").join("MeshAgent.app"),
            &spawn_marker,
            true,
            true,
        )?;

        for server_bin in [
            dev_bin,
            broken_app,
            non_exec_app,
            translocated_app,
            trash_app,
        ] {
            let hub = LocalHub::with_options(LocalHubOptions {
                data_dir: Some(data_dir.clone()),
                bind_addr: None,
                server_bin: Some(server_bin),
                launch_agents_dir: Some(agents_dir.clone()),
            });
            let status = hub.status().await;
            assert_eq!(status.auto_start_supported, Some(false));
            assert_eq!(status.auto_start_enabled, Some(false));
            let err = hub
                .set_auto_start(true)
                .await
                .err()
                .ok_or("不可靠安装路径应拒绝开启自启")?;
            assert!(matches!(err, AutoStartError::Unsupported(_)));
            assert_eq!(ErrorPayload::from(err).code, ErrorCode::Unsupported);
        }

        // 场景 6：注入 server_bin 但未注入受控 launch_agents_dir 时，绝不回落访问真实用户目录。
        let valid_app = create_synthetic_app(
            &root.path().join("Apps").join("MeshAgent.app"),
            &spawn_marker,
            true,
            true,
        )?;
        let unguarded = LocalHub::with_options(LocalHubOptions {
            data_dir: Some(data_dir),
            bind_addr: None,
            server_bin: Some(valid_app),
            launch_agents_dir: None,
        });
        assert_eq!(unguarded.status().await.auto_start_supported, Some(false));
        assert!(matches!(
            unguarded.set_auto_start(true).await,
            Err(AutoStartError::Unsupported(_))
        ));
        assert!(!agents_dir.exists());
        assert!(!spawn_marker.exists());
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn non_macos_always_reports_auto_start_unsupported() -> Result<(), String> {
    let root = TempDirGuard::create("non-macos")?;
    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(root.path().join("home")),
        bind_addr: None,
        server_bin: Some(root.path().join("MeshAgent.app/Contents/MacOS/mesh-server")),
        launch_agents_dir: Some(root.path().join("LaunchAgents")),
    });
    let status = hub.status().await;
    assert_eq!(status.auto_start_supported, Some(false));
    assert_eq!(status.auto_start_enabled, Some(false));
    let err = hub
        .set_auto_start(true)
        .await
        .err()
        .ok_or("非 macOS 平台应拒绝开启自启")?;
    assert!(matches!(err, AutoStartError::Unsupported(_)));
    assert_eq!(ErrorPayload::from(err).code, ErrorCode::Unsupported);
    Ok(())
}
