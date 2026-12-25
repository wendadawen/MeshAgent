//! 从桌面应用的精简 PATH 启动 Hub；真实后台 shell 应能找到 NVM 与 Cargo，且尊重显式 PATH。
#![cfg(unix)]
use crate::common::temp_dir;
use mesh_server::workspace::BackgroundTaskManager;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn tool(root: &Path, name: &str, marker: &str) -> Result {
    let file = root.join(name);
    fs::create_dir_all(file.parent().ok_or("缺少工具目录")?)?;
    fs::write(&file, format!("#!/bin/sh\nprintf '%s\\n' '{marker}'\n"))?;
    fs::set_permissions(file, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[tokio::test]
async fn gui_hub_recovers_build_tools_without_loading_shell_profiles() -> Result {
    if std::env::var_os("MESH_PATH_WORKER").is_none() {
        let tmp = temp_dir()?;
        let home = tmp.path().join("含空格的 home");
        tool(
            &home,
            ".nvm/versions/node/v20.9.0/bin/mesh-nvm-probe",
            "旧版",
        )?;
        tool(
            &home,
            ".nvm/versions/node/v20.10.0/bin/mesh-nvm-probe",
            "新版",
        )?;
        tool(&home, ".cargo/bin/mesh-cargo-probe", "工具链")?;
        tool(&home, ".local/bin/mesh-priority-probe", "不可覆盖指定路径")?;
        tool(&home, "pinned/mesh-priority-probe", "显式路径")?;
        fs::write(home.join(".profile"), "echo 不应加载; exit 1\n")?;
        let path = std::env::join_paths([home.join("pinned"), "/usr/bin".into(), "/bin".into()])?;
        return crate::run_worker(
            "background_path::gui_hub_recovers_build_tools_without_loading_shell_profiles",
            Duration::from_secs(20),
            tokio::process::Command::new(std::env::current_exe()?)
                .env_clear()
                .env("MESH_PATH_WORKER", "1")
                .env("HOME", &home)
                .env("PATH", path),
        )
        .await;
    }
    let data = temp_dir()?;
    let (tx, _) = broadcast::channel(8);
    let tasks = BackgroundTaskManager::new(tx, data.path().to_owned());
    let (tx, mut notices) = mpsc::unbounded_channel();
    tasks.set_wake_callback(Arc::new(move |notice| {
        let _ = tx.send(notice);
        Box::pin(async { Ok(()) })
    }));
    let res: Result = async {
        let task = tasks
            .spawn_command(
                "owner",
                data.path().to_owned(),
                None,
                "set -e; mesh-nvm-probe; mesh-cargo-probe; mesh-priority-probe".into(),
                true,
            )
            .await?;
        timeout(Duration::from_secs(8), notices.recv())
            .await?
            .ok_or("后台任务没有完成")?;
        let (log, _) = tasks.read_log("owner", &task.id, 2048).await?;
        assert_eq!(log.trim(), "新版\n工具链\n显式路径");
        Ok(())
    }
    .await;
    tasks.shutdown().await;
    res
}
