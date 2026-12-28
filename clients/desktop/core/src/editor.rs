//! 本机 VS Code 打开工作区或本机文件：仅接受已配对同机 Hub 的会话，支持项目目录、项目内相对路径与已存在的本机外部绝对/`~/`路径。

#[cfg(any(target_os = "macos", test))]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use mesh_connector::ConnectionState;
use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply};
use serde::Deserialize;

use crate::commands::{DesktopState, canonicalize_within};

const VSCODE_NAME: &str = "Visual Studio Code";
const VSCODE_CLI: &str = "code";
#[cfg(target_os = "macos")]
const MACOS_VSCODE_CLI_REL: &str =
    "Applications/Visual Studio Code.app/Contents/Resources/app/bin/code";
#[cfg(any(windows, test))]
const VSCODE_WINDOWS_EXE: &str = "Code.exe";

/// 构造 VS Code CLI 参数：打开文件且指定有效行号（>0）时传 `-g <path>:<line>`，否则仅传路径。
fn build_vscode_cli_args(target: &Path, is_file: bool, line: Option<u32>) -> Vec<OsString> {
    if is_file && let Some(line_no) = line.filter(|&n| n > 0) {
        let mut goto = target.as_os_str().to_os_string();
        goto.push(format!(":{line_no}"));
        return vec![OsString::from("-g"), goto];
    }
    vec![target.as_os_str().to_os_string()]
}

#[cfg(any(target_os = "macos", test))]
fn resolve_macos_vscode_cli_in(
    app_candidates: &[PathBuf],
    path_env: Option<&OsStr>,
) -> Option<PathBuf> {
    for candidate in app_candidates {
        if candidate.is_file() {
            return Some(candidate.clone());
        }
    }
    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            let candidate = dir.join(VSCODE_CLI);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn resolve_macos_vscode_cli() -> Option<PathBuf> {
    let mut candidates = vec![PathBuf::from("/").join(MACOS_VSCODE_CLI_REL)];
    if let Some(home) = home_dir() {
        candidates.push(home.join(MACOS_VSCODE_CLI_REL));
    }
    resolve_macos_vscode_cli_in(&candidates, std::env::var_os("PATH").as_deref())
}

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

pub async fn mesh_open_workspace_editor(
    state: &DesktopState,
    hub_id: String,
    session_id: String,
    file_path: Option<String>,
    line: Option<u32>,
) -> Result<(), ErrorPayload> {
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
    let valid_line = line.filter(|&n| n > 0);
    let (target, is_file, macos_cli) = tokio::task::spawn_blocking(move || {
        let target = resolve_target(root.as_deref().map(Path::new), file_path.as_deref())?;
        let is_file = target.is_file();
        #[cfg(target_os = "macos")]
        let cli = if is_file && valid_line.is_some() {
            resolve_macos_vscode_cli()
        } else {
            None
        };
        #[cfg(not(target_os = "macos"))]
        let cli: Option<PathBuf> = None;
        Ok::<_, ErrorPayload>((target, is_file, cli))
    })
    .await
    .map_err(|err| ErrorPayload::new(ErrorCode::Workspace, format!("路径校验任务异常: {err}")))??;

    #[cfg(target_os = "macos")]
    {
        if let Some(cli) = macos_cli {
            let mut cmd = tokio::process::Command::new(cli);
            cmd.args(build_vscode_cli_args(&target, is_file, valid_line));
            crate::commands::spawn_detached(
                cmd,
                ErrorCode::Workspace,
                &format!("无法打开 {VSCODE_NAME}"),
            )?;
            return Ok(());
        }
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
        let _ = macos_cli;
        #[cfg(windows)]
        let cmd = {
            let mut c = tokio::process::Command::new(resolve_windows_vscode());
            c.creation_flags(crate::local_hub::CREATE_NO_WINDOW);
            let stripped = crate::commands::strip_windows_verbatim(&target);
            c.args(build_vscode_cli_args(&stripped, is_file, valid_line));
            c
        };
        #[cfg(not(windows))]
        let cmd = {
            let mut c = tokio::process::Command::new(VSCODE_CLI);
            c.args(build_vscode_cli_args(&target, is_file, valid_line));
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
        assert!(resolve_target(Some(root), Some("../package.json")).is_err());
        assert!(resolve_target(None, None).is_err());

        let ext_dir = tempfile::tempdir()?;
        let ext_file = ext_dir.path().join("notes.md");
        std::fs::write(&ext_file, b"# external")?;
        let ext_str = ext_file.to_string_lossy().to_string();
        assert_eq!(
            resolve_target(None, Some(&ext_str)).unwrap(),
            ext_file.canonicalize()?
        );
        Ok(())
    }

    #[test]
    fn expand_external_path_strips_leading_slashes_after_tilde() {
        let home = Path::new("/tmp/mesh-test-home");
        assert_eq!(
            expand_external_path_with_home("~//etc/hosts", Some(home)).unwrap(),
            Some(home.join("etc/hosts"))
        );
        assert!(expand_external_path_with_home("~//etc/hosts", None).is_err());
        assert!(expand_external_path_with_home("~/notes.md", Some(Path::new("rel/home"))).is_err());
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

    #[test]
    fn build_vscode_cli_args_formats_goto_line_only_for_files_with_positive_line() {
        let target = Path::new("/repo/src/main.rs");
        assert_eq!(
            build_vscode_cli_args(target, true, Some(42)),
            vec![OsString::from("-g"), OsString::from("/repo/src/main.rs:42")]
        );
        assert_eq!(
            build_vscode_cli_args(target, true, Some(0)),
            vec![OsString::from("/repo/src/main.rs")]
        );
        assert_eq!(
            build_vscode_cli_args(target, true, None),
            vec![OsString::from("/repo/src/main.rs")]
        );
        assert_eq!(
            build_vscode_cli_args(Path::new("/repo"), false, Some(42)),
            vec![OsString::from("/repo")]
        );
    }

    #[test]
    fn resolves_macos_vscode_cli_by_app_bundle_then_path() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let app_cli = dir.path().join("app-bin").join("code");
        let path_dir = dir.path().join("path-bin");
        let path_cli = path_dir.join("code");
        std::fs::create_dir_all(app_cli.parent().unwrap())?;
        std::fs::create_dir_all(&path_dir)?;
        std::fs::write(&path_cli, b"#!/bin/sh")?;
        let path_env = std::env::join_paths([&path_dir]).unwrap();

        // App bundle 缺失时回退 PATH 中的 code
        assert_eq!(
            resolve_macos_vscode_cli_in(std::slice::from_ref(&app_cli), Some(path_env.as_os_str())),
            Some(path_cli.clone())
        );

        // App bundle 存在时优先命中 App bundle CLI
        std::fs::write(&app_cli, b"#!/bin/sh")?;
        assert_eq!(
            resolve_macos_vscode_cli_in(std::slice::from_ref(&app_cli), Some(path_env.as_os_str())),
            Some(app_cli)
        );

        // 均不存在时返回 None，触发上层回退 /usr/bin/open -a
        let missing = dir.path().join("missing-code");
        assert_eq!(
            resolve_macos_vscode_cli_in(&[missing], Some(OsStr::new(""))),
            None
        );
        Ok(())
    }
}
