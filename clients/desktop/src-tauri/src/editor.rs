//! 本机 VS Code 打开工作区：只接受已配对同机 Hub 的会话与项目内路径。

use std::path::{Component, Path, PathBuf};

use mesh_connector::ConnectionState;
use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply};
use serde::Deserialize;
use tauri::State;

use crate::commands::{DesktopState, canonicalize_within};

const VSCODE_NAME: &str = "Visual Studio Code";
#[cfg(not(target_os = "macos"))]
const VSCODE_CLI: &str = "code";
#[cfg(any(windows, test))]
const VSCODE_WINDOWS_EXE: &str = "Code.exe";

/// 定位 Windows `code.cmd` 后向上查找真实的 `Code.exe`，
/// 避免 `CreateProcessW` 找不到无后缀 `.cmd` 或经由 `cmd.exe` 间接拉起。
#[cfg(any(windows, test))]
fn resolve_vscode_exe_from_cmd(cmd_path: &Path) -> Option<PathBuf> {
    let mut dir = cmd_path.parent()?;
    for _ in 0..4 {
        let candidate = dir.join(VSCODE_WINDOWS_EXE);
        if candidate.is_file() {
            return Some(candidate);
        }
        let Some(parent) = dir.parent() else {
            break;
        };
        dir = parent;
    }
    None
}

#[cfg(windows)]
fn resolve_windows_vscode() -> PathBuf {
    let cmd_name = format!("{VSCODE_CLI}.cmd");
    if let Some(paths) = std::env::var_os("PATH") {
        let mut fallback_cmd = None;
        for dir in std::env::split_paths(&paths) {
            let direct_exe = dir.join(VSCODE_WINDOWS_EXE);
            if direct_exe.is_file() {
                return direct_exe;
            }
            let cmd_path = dir.join(&cmd_name);
            if cmd_path.is_file() {
                if let Some(exe) = resolve_vscode_exe_from_cmd(&cmd_path) {
                    return exe;
                }
                if fallback_cmd.is_none() {
                    fallback_cmd = Some(cmd_path);
                }
            }
        }
        if let Some(cmd_path) = fallback_cmd {
            return cmd_path;
        }
    }
    PathBuf::from(VSCODE_WINDOWS_EXE)
}

#[derive(Deserialize)]
struct LocalIdentity {
    node_id: String,
    pub_key: String,
}

fn resolve_target(root: &Path, relative: Option<&str>) -> Result<PathBuf, ErrorPayload> {
    let candidate = match relative.filter(|path| !path.is_empty()) {
        None => None,
        Some(relative) => {
            if relative.chars().any(char::is_control)
                || !Path::new(relative)
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
            {
                return Err(ErrorPayload::new(
                    ErrorCode::Forbidden,
                    "只能打开项目内文件",
                ));
            }
            Some(root.join(relative))
        }
    };
    let (_, target) = canonicalize_within(
        root,
        candidate.as_deref(),
        ErrorCode::PathNotFound,
        "项目目录不存在",
        ErrorCode::PathNotFound,
        "只能打开项目内文件",
    )?;
    Ok(target)
}

#[tauri::command]
pub async fn mesh_open_workspace_editor(
    state: State<'_, DesktopState>,
    hub_id: String,
    session_id: String,
    relative_path: Option<String>,
) -> Result<(), ErrorPayload> {
    // 本机服务发现文件与配对钉扎的公钥共同校验，不能把远端 Hub 路径当成本机路径执行。
    let data_dir = state
        .local_hub
        .data_dir()
        .map_err(|message| ErrorPayload::new(ErrorCode::Workspace, message))?;
    let identity: LocalIdentity = tokio::fs::read(data_dir.join("server.json"))
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| ErrorPayload::new(ErrorCode::Forbidden, "未找到同机 Hub 身份"))?;
    let paired = state
        .client
        .has_pinned_hub(&hub_id, &identity.pub_key)
        .await?;
    if !paired
        || identity.node_id != hub_id
        || !matches!(state.client.pool.state(&hub_id).await, Some(ConnectionState::Connected { server, .. }) if server.node_id == hub_id)
    {
        return Err(ErrorPayload::new(
            ErrorCode::Forbidden,
            "只能打开已连接的同机 Hub 项目",
        ));
    }
    let reply = state
        .client
        .pool
        .send_command(
            &hub_id,
            Command::GetSession {
                session_id: session_id.clone(),
                limit: Some(1),
            },
        )
        .await?;
    let Reply::SessionDetail { session, .. } = reply else {
        return Err(ErrorPayload::new(ErrorCode::NotFound, "会话不存在"));
    };
    let root = session
        .cwd
        .filter(|_| session.id == session_id)
        .ok_or_else(|| ErrorPayload::new(ErrorCode::InvalidInput, "当前会话未绑定项目目录"))?;
    let target = tokio::task::spawn_blocking(move || {
        resolve_target(Path::new(&root), relative_path.as_deref())
    })
    .await
    .map_err(|err| ErrorPayload::new(ErrorCode::Workspace, format!("路径校验任务异常: {err}")))??;

    #[cfg(target_os = "macos")]
    {
        let status = tokio::process::Command::new("/usr/bin/open")
            .args(["-a", VSCODE_NAME])
            .arg(&target)
            .status()
            .await
            .map_err(|err| {
                ErrorPayload::new(ErrorCode::Workspace, format!("打开 VS Code 失败: {err}"))
            })?;
        if !status.success() {
            return Err(ErrorPayload::new(
                ErrorCode::Workspace,
                format!("无法打开 {VSCODE_NAME}，请确认已安装"),
            ));
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        #[cfg(windows)]
        let cmd = {
            let mut c = tokio::process::Command::new(resolve_windows_vscode());
            c.creation_flags(crate::local_hub::CREATE_NO_WINDOW);
            c.arg(crate::commands::strip_windows_verbatim(&target));
            c
        };
        #[cfg(not(windows))]
        let cmd = {
            let mut c = tokio::process::Command::new(VSCODE_CLI);
            c.arg(&target);
            c
        };
        crate::commands::spawn_detached(
            cmd,
            ErrorCode::Workspace,
            &format!("无法打开 {VSCODE_NAME}"),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_only_resolves_existing_project_paths() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert_eq!(
            resolve_target(root, None).unwrap(),
            root.canonicalize().unwrap()
        );
        assert!(resolve_target(root, Some("Cargo.toml")).unwrap().is_file());
        assert!(resolve_target(root, Some("../package.json")).is_err());
        assert!(resolve_target(root, Some("/etc/passwd")).is_err());
        assert!(resolve_target(root, Some("missing-file")).is_err());
    }

    #[test]
    fn resolves_windows_vscode_exe_from_cmd_ancestors() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let vscode_root = dir.path().join("Microsoft VS Code");
        let vscode_cmd = vscode_root.join("bin").join("code.cmd");
        let vscode_exe = vscode_root.join(VSCODE_WINDOWS_EXE);
        std::fs::create_dir_all(vscode_cmd.parent().unwrap())?;
        std::fs::write(&vscode_cmd, b"@echo off")?;
        std::fs::write(&vscode_exe, b"exe")?;
        assert_eq!(resolve_vscode_exe_from_cmd(&vscode_cmd), Some(vscode_exe));
        Ok(())
    }
}
