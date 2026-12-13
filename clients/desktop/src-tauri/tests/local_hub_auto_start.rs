//! 本机 Hub 登录自启受控临时目录测试（不触碰真实登录项、系统服务、用户设置或真实 Hub）。

use mesh_desktop::local_hub::{LocalHub, LocalHubOptions};
use mesh_protocol::{ErrorCode, ErrorPayload};

#[cfg(target_os = "macos")]
mod macos_tests {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};

    use mesh_desktop::local_hub::{AutoStartError, LAUNCH_AGENT_FILE, LAUNCH_AGENT_LABEL};

    use super::*;

    fn make_app(
        bundle: &Path,
        marker: &Path,
        with_info: bool,
        executable: bool,
    ) -> Result<PathBuf, String> {
        let contents = bundle.join("Contents");
        let macos = contents.join("MacOS");
        std::fs::create_dir_all(&macos).map_err(|e| e.to_string())?;
        if with_info {
            std::fs::write(
                contents.join("Info.plist"),
                "<plist version=\"1.0\"><dict/></plist>\n",
            )
            .map_err(|e| e.to_string())?;
        }
        let bin = macos.join("mesh-server");
        std::fs::write(
            &bin,
            format!("#!/bin/sh\necho ran > \"{}\"\n", marker.display()),
        )
        .map_err(|e| e.to_string())?;
        let mode = if executable { 0o755 } else { 0o644 };
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(mode))
            .map_err(|e| e.to_string())?;
        Ok(bin)
    }

    fn hub_for(data_dir: &Path, server_bin: PathBuf, agents_dir: Option<&Path>) -> LocalHub {
        LocalHub::with_options(LocalHubOptions {
            data_dir: Some(data_dir.to_path_buf()),
            bind_addr: None,
            server_bin: Some(server_bin),
            launch_agents_dir: agents_dir.map(Path::to_path_buf),
        })
    }

    #[tokio::test]
    async fn default_off_idempotent_spaces_and_relocation_guard() -> Result<(), String> {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let marker = root.path().join("must-not-run");
        let bin = make_app(
            &root.path().join("My Apps/Mesh & Agent's.app"),
            &marker,
            true,
            true,
        )?;
        let data_dir = root.path().join("My Data/Hub Home");
        let agents_dir = root.path().join("User Library/Launch Agents");
        let plist = agents_dir.join(LAUNCH_AGENT_FILE);
        let hub = hub_for(&data_dir, bin, Some(&agents_dir));

        // 默认关闭，读状态与未开启时关闭均不创建目录、不启服。
        let initial = hub.status().await;
        assert_eq!(
            (initial.auto_start_supported, initial.auto_start_enabled),
            (Some(true), Some(false))
        );
        assert!(!initial.running && !agents_dir.exists() && !data_dir.exists());
        let off0 = hub
            .set_auto_start(false)
            .await
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(off0.auto_start_enabled, Some(false));
        assert!(!agents_dir.exists());

        // 显式开启与重复开启幂等，无 KeepAlive，不启动服务。
        let on1 = hub
            .set_auto_start(true)
            .await
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!((on1.auto_start_enabled, on1.running), (Some(true), false));
        let xml = std::fs::read_to_string(&plist).map_err(|e| e.to_string())?;
        assert!(xml.contains(&format!("<string>{LAUNCH_AGENT_LABEL}</string>")));
        assert!(xml.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(xml.contains("<key>KeepAlive</key>\n  <false/>"));
        assert!(xml.contains("My Apps/Mesh &amp; Agent&apos;s.app/Contents/MacOS/mesh-server"));
        assert_eq!(
            hub.set_auto_start(true)
                .await
                .map_err(|e| format!("{e:?}"))?
                .auto_start_enabled,
            Some(true)
        );
        assert_eq!(
            std::fs::read_to_string(&plist).map_err(|e| e.to_string())?,
            xml
        );

        // 应用移动后旧条目与当前安装不一致：明确报错，绝不擅自覆盖或删除。
        let moved_bin = make_app(
            &root.path().join("Moved Apps/MeshAgent.app"),
            &marker,
            true,
            true,
        )?;
        let moved = hub_for(&data_dir, moved_bin, Some(&agents_dir));
        assert_eq!(moved.status().await.auto_start_enabled, Some(false));
        assert!(matches!(
            moved.set_auto_start(true).await,
            Err(AutoStartError::Conflict(_))
        ));
        assert!(matches!(
            moved.set_auto_start(false).await,
            Err(AutoStartError::Conflict(_))
        ));
        assert_eq!(
            std::fs::read_to_string(&plist).map_err(|e| e.to_string())?,
            xml
        );

        // 原安装显式关闭可安全移除并保持幂等，全程未执行 stub。
        assert_eq!(
            hub.set_auto_start(false)
                .await
                .map_err(|e| format!("{e:?}"))?
                .auto_start_enabled,
            Some(false)
        );
        assert!(!plist.exists());
        assert_eq!(
            hub.set_auto_start(false)
                .await
                .map_err(|e| format!("{e:?}"))?
                .auto_start_enabled,
            Some(false)
        );
        assert!(!data_dir.exists() && !marker.exists());
        Ok(())
    }

    #[tokio::test]
    async fn never_modifies_foreign_malformed_symlink_or_directory_entries() -> Result<(), String> {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let marker = root.path().join("must-not-run");
        let bin = make_app(&root.path().join("Apps/MeshAgent.app"), &marker, true, true)?;
        let agents_dir = root.path().join("LaunchAgents");
        std::fs::create_dir_all(&agents_dir).map_err(|e| e.to_string())?;
        let plist = agents_dir.join(LAUNCH_AGENT_FILE);
        let hub = hub_for(&root.path().join("home"), bin, Some(&agents_dir));

        // 1. 外部同名 plist 与格式异常二进制文件均拒绝覆盖/删除。
        let foreign = format!(
            "<plist><dict><key>Label</key><string>{LAUNCH_AGENT_LABEL}</string></dict></plist>"
        );
        for bytes in [foreign.as_bytes(), &[0x62, 0x70, 0x6c, 0xff, 0xfe]] {
            std::fs::write(&plist, bytes).map_err(|e| e.to_string())?;
            assert_eq!(hub.status().await.auto_start_enabled, Some(false));
            let err = hub.set_auto_start(true).await.err().ok_or("应拒绝覆盖")?;
            assert_eq!(ErrorPayload::from(err).code, ErrorCode::Forbidden);
            assert!(matches!(
                hub.set_auto_start(false).await,
                Err(AutoStartError::Conflict(_))
            ));
            assert_eq!(std::fs::read(&plist).map_err(|e| e.to_string())?, bytes);
            std::fs::remove_file(&plist).map_err(|e| e.to_string())?;
        }

        // 2. 符号链接替身绝不跟随、覆盖或删除。
        let decoy = root.path().join("decoy.plist");
        std::fs::write(&decoy, "keep").map_err(|e| e.to_string())?;
        symlink(&decoy, &plist).map_err(|e| e.to_string())?;
        assert!(matches!(
            hub.set_auto_start(true).await,
            Err(AutoStartError::Conflict(_))
        ));
        assert!(matches!(
            hub.set_auto_start(false).await,
            Err(AutoStartError::Conflict(_))
        ));
        assert!(
            std::fs::symlink_metadata(&plist)
                .map_err(|e| e.to_string())?
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(&decoy).map_err(|e| e.to_string())?,
            "keep"
        );
        std::fs::remove_file(&plist).map_err(|e| e.to_string())?;

        // 3. 目录替身绝不覆盖或删除。
        std::fs::create_dir(&plist).map_err(|e| e.to_string())?;
        assert_eq!(hub.status().await.auto_start_enabled, Some(false));
        assert!(matches!(
            hub.set_auto_start(true).await,
            Err(AutoStartError::Conflict(_))
        ));
        assert!(matches!(
            hub.set_auto_start(false).await,
            Err(AutoStartError::Conflict(_))
        ));
        assert!(plist.is_dir() && !marker.exists());
        Ok(())
    }

    #[tokio::test]
    async fn unreliable_install_paths_report_unsupported_without_writing() -> Result<(), String> {
        let root = tempfile::tempdir().map_err(|e| e.to_string())?;
        let marker = root.path().join("must-not-run");
        let data_dir = root.path().join("home");
        let agents_dir = root.path().join("LaunchAgents");

        let dev_bin = root.path().join("debug/mesh-server");
        std::fs::create_dir_all(dev_bin.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
        std::fs::write(&dev_bin, "#!/bin/sh\n").map_err(|e| e.to_string())?;
        std::fs::set_permissions(&dev_bin, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;

        let bad_bins = [
            dev_bin,
            make_app(&root.path().join("Broken.app"), &marker, false, true)?,
            make_app(&root.path().join("NonExec.app"), &marker, true, false)?,
            make_app(
                &root.path().join("AppTranslocation/id/d/Mesh.app"),
                &marker,
                true,
                true,
            )?,
            make_app(&root.path().join(".Trash/Mesh.app"), &marker, true, true)?,
        ];
        for bin in bad_bins {
            let hub = hub_for(&data_dir, bin, Some(&agents_dir));
            let st = hub.status().await;
            assert_eq!(
                (st.auto_start_supported, st.auto_start_enabled),
                (Some(false), Some(false))
            );
            let err = hub
                .set_auto_start(true)
                .await
                .err()
                .ok_or("应拒绝不可靠路径")?;
            assert_eq!(ErrorPayload::from(err).code, ErrorCode::Unsupported);
        }

        // 未注入受控 LaunchAgents 目录时，绝不回落访问真实用户目录。
        let valid_bin = make_app(&root.path().join("Apps/Mesh.app"), &marker, true, true)?;
        let unguarded = hub_for(&data_dir, valid_bin, None);
        assert_eq!(unguarded.status().await.auto_start_supported, Some(false));
        assert!(matches!(
            unguarded.set_auto_start(true).await,
            Err(AutoStartError::Unsupported(_))
        ));
        assert!(!agents_dir.exists() && !marker.exists());
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
#[tokio::test]
async fn non_macos_always_reports_unsupported() -> Result<(), String> {
    let root = tempfile::tempdir().map_err(|e| e.to_string())?;
    let hub = LocalHub::with_options(LocalHubOptions {
        data_dir: Some(root.path().join("home")),
        bind_addr: None,
        server_bin: Some(root.path().join("MeshAgent.app/Contents/MacOS/mesh-server")),
        launch_agents_dir: Some(root.path().join("LaunchAgents")),
    });
    let st = hub.status().await;
    assert_eq!(
        (st.auto_start_supported, st.auto_start_enabled),
        (Some(false), Some(false))
    );
    assert_eq!(
        ErrorPayload::from(hub.set_auto_start(true).await.err().ok_or("应不支持")?).code,
        ErrorCode::Unsupported
    );
    Ok(())
}
