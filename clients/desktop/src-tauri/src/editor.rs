//! 本机 VS Code 打开工作区或本机文件：仅接受已配对同机 Hub 的会话，支持项目目录、项目内相对路径与已存在的本机外部绝对/`~/`路径。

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

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

fn expand_external_path(raw: &str) -> Result<Option<PathBuf>, ErrorPayload> {
    expand_external_path_with_home(raw, home_dir().as_deref())
}

fn expand_external_path_with_home(
    raw: &str,
    home: Option<&Path>,
) -> Result<Option<PathBuf>, ErrorPayload> {
    if raw == "~" {
        let home =
            home.ok_or_else(|| ErrorPayload::new(ErrorCode::InvalidInput, "无法确定用户主目录"))?;
        if !home.is_absolute() {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "用户主目录不是绝对路径",
            ));
        }
        return Ok(Some(home.to_path_buf()));
    }
    // 仅在 Windows 平台将 `~\` 视为用户主目录前缀，防止 Unix 劫持合法相对文件名 `~\notes.md`。
    let after_tilde = raw.strip_prefix("~/").or_else(|| {
        if cfg!(windows) {
            raw.strip_prefix("~\\")
        } else {
            None
        }
    });
    if let Some(rest) = after_tilde {
        let home =
            home.ok_or_else(|| ErrorPayload::new(ErrorCode::InvalidInput, "无法确定用户主目录"))?;
        if !home.is_absolute() {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "用户主目录不是绝对路径",
            ));
        }
        // 清理 `~/` 后多余的前导斜杠，避免 `PathBuf::join` 丢弃主目录跳转到根目录。
        let seps: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
        let rest = rest.trim_start_matches(seps);
        let joined = home.join(rest);
        if !joined.starts_with(home) {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "主目录相对路径无效",
            ));
        }
        return Ok(Some(joined));
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return Ok(Some(path.to_path_buf()));
    }
    Ok(None)
}

fn resolve_target(root: Option<&Path>, file_path: Option<&str>) -> Result<PathBuf, ErrorPayload> {
    if let Some(raw) = file_path.filter(|path| !path.is_empty()) {
        if raw.chars().any(char::is_control) {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "路径包含非法字符",
            ));
        }
        if let Some(abs) = expand_external_path(raw)? {
            if abs
                .components()
                .any(|part| matches!(part, Component::ParentDir))
            {
                return Err(ErrorPayload::new(
                    ErrorCode::InvalidInput,
                    "外部路径不能包含上级目录跳转",
                ));
            }
            return std::fs::canonicalize(&abs)
                .map_err(|_| ErrorPayload::new(ErrorCode::PathNotFound, "文件不存在"));
        }
        let root = root
            .ok_or_else(|| ErrorPayload::new(ErrorCode::InvalidInput, "当前会话未绑定项目目录"))?;
        if !Path::new(raw)
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
        {
            return Err(ErrorPayload::new(
                ErrorCode::Forbidden,
                "只能打开项目内相对路径或本机绝对路径",
            ));
        }
        let (_, target) = canonicalize_within(
            root,
            Some(Path::new(raw)),
            ErrorCode::PathNotFound,
            "项目目录不存在",
            ErrorCode::PathNotFound,
            "文件不存在或不在项目目录内",
        )?;
        return Ok(target);
    }

    let root =
        root.ok_or_else(|| ErrorPayload::new(ErrorCode::InvalidInput, "当前会话未绑定项目目录"))?;
    let (_, target) = canonicalize_within(
        root,
        None,
        ErrorCode::PathNotFound,
        "项目目录不存在",
        ErrorCode::PathNotFound,
        "项目目录不存在",
    )?;
    Ok(target)
}

#[tauri::command]
pub async fn mesh_open_workspace_editor(
    state: State<'_, DesktopState>,
    hub_id: String,
    session_id: String,
    file_path: Option<String>,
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
    if session.id != session_id {
        return Err(ErrorPayload::new(ErrorCode::NotFound, "会话不存在"));
    }
    let root = session.cwd;
    let target = tokio::task::spawn_blocking(move || {
        resolve_target(root.as_deref().map(Path::new), file_path.as_deref())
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
    fn editor_resolves_project_and_existing_external_paths() -> std::io::Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert_eq!(
            resolve_target(Some(root), None).unwrap(),
            root.canonicalize().unwrap()
        );
        assert!(
            resolve_target(Some(root), Some("Cargo.toml"))
                .unwrap()
                .is_file()
        );
        assert!(
            resolve_target(Some(root), Some("./Cargo.toml"))
                .unwrap()
                .is_file()
        );
        assert!(resolve_target(Some(root), Some("../package.json")).is_err());
        assert!(resolve_target(Some(root), Some("./../package.json")).is_err());
        assert!(resolve_target(Some(root), Some("missing-file")).is_err());
        assert!(resolve_target(None, None).is_err());

        // 外部绝对路径（即使会话无 cwd）也可解析已存在文件，仍拦截 `..` 与不存在路径
        let ext_dir = tempfile::tempdir()?;
        let ext_file = ext_dir.path().join("notes.md");
        std::fs::write(&ext_file, b"# external")?;
        let ext_str = ext_file.to_string_lossy().to_string();
        assert_eq!(
            resolve_target(None, Some(&ext_str)).unwrap(),
            ext_file.canonicalize()?
        );
        let traversal = format!("{}/../notes.md", ext_dir.path().display());
        assert!(resolve_target(None, Some(&traversal)).is_err());
        let missing = ext_dir
            .path()
            .join("missing.md")
            .to_string_lossy()
            .to_string();
        assert!(resolve_target(None, Some(&missing)).is_err());
        Ok(())
    }

    #[test]
    fn expand_external_path_strips_leading_slashes_after_tilde() {
        let home = Path::new("/tmp/mesh-test-home");
        assert_eq!(
            expand_external_path_with_home("~//etc/hosts", Some(home)).unwrap(),
            Some(home.join("etc/hosts"))
        );
        assert_eq!(
            expand_external_path_with_home("~///notes.md", Some(home)).unwrap(),
            Some(home.join("notes.md"))
        );
        assert_eq!(
            expand_external_path_with_home("~//", Some(home)).unwrap(),
            Some(home.join(""))
        );
        assert_eq!(
            expand_external_path_with_home("~", Some(home)).unwrap(),
            Some(home.to_path_buf())
        );
        assert!(expand_external_path_with_home("~//etc/hosts", None).is_err());
        // 相对 HOME 必须被拒绝。
        assert!(expand_external_path_with_home("~/notes.md", Some(Path::new("rel/home"))).is_err());
        assert!(expand_external_path_with_home("~", Some(Path::new("rel/home"))).is_err());
        // Unix 下 `~\notes.md` 是合法项目内相对文件名，不得展开为 $HOME/notes.md。
        #[cfg(not(windows))]
        assert_eq!(
            expand_external_path_with_home(r"~\notes.md", Some(home)).unwrap(),
            None
        );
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
