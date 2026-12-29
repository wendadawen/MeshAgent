//! 本机 VS Code 打开工作区或本机文件：仅接受已配对同机 Hub 的会话，支持项目目录、项目内相对路径与已存在的本机外部绝对/`~/`路径。

use std::ffi::{OsStr, OsString};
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

#[cfg(any(unix, test))]
fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

#[cfg(any(unix, test))]
fn resolve_vscode_in_path(path_env: Option<&OsStr>) -> Option<PathBuf> {
    let paths = path_env?;
    for dir in std::env::split_paths(paths) {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(VSCODE_CLI);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(any(target_os = "macos", test))]
fn resolve_macos_vscode_cli_in(
    app_candidates: &[PathBuf],
    path_env: Option<&OsStr>,
) -> Option<PathBuf> {
    for candidate in app_candidates {
        if is_executable_file(candidate) {
            return Some(candidate.clone());
        }
    }
    resolve_vscode_in_path(path_env)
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
    let bin_dir = cmd_path.parent()?;
    // 仅匹配标准 VS Code `bin/code.cmd` -> `<install>/Code.exe`，且拒绝攀升至盘根。
    if !bin_dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("bin"))
    {
        return None;
    }
    let install_dir = bin_dir.parent()?;
    install_dir.parent()?;
    let candidate = install_dir.join(VSCODE_WINDOWS_EXE);
    candidate.is_file().then_some(candidate)
}

#[cfg(any(windows, test))]
fn resolve_windows_vscode_in(path_env: Option<&OsStr>) -> Option<PathBuf> {
    let cmd_name = format!("{VSCODE_CLI}.cmd");
    let paths = path_env?;
    for dir in std::env::split_paths(paths) {
        if !dir.is_absolute()
            || crate::commands::is_windows_unc_or_device_path(&dir.to_string_lossy())
        {
            continue;
        }
        let direct_exe = dir.join(VSCODE_WINDOWS_EXE);
        if direct_exe.is_file() {
            return Some(direct_exe);
        }
        // 仅借 .cmd 定位真实 Code.exe，严禁回退直接执行 .cmd（防 cmd.exe 展开路径中的 %VAR%）。
        let cmd_path = dir.join(&cmd_name);
        if cmd_path.is_file()
            && let Some(exe) = resolve_vscode_exe_from_cmd(&cmd_path)
        {
            return Some(exe);
        }
    }
    None
}

#[cfg(windows)]
fn resolve_windows_vscode() -> Option<PathBuf> {
    resolve_windows_vscode_in(std::env::var_os("PATH").as_deref())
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
        if crate::commands::is_windows_unc_or_device_path(raw) {
            return Err(ErrorPayload::new(
                ErrorCode::Forbidden,
                "不允许打开网络或设备路径",
            ));
        }
        if let Some(abs) = expand_external_path(raw)? {
            if crate::commands::is_windows_unc_or_device_path(&abs.to_string_lossy()) {
                return Err(ErrorPayload::new(
                    ErrorCode::Forbidden,
                    "不允许打开网络或设备路径",
                ));
            }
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
    let (target, is_file, resolved_cli) = tokio::task::spawn_blocking(move || {
        let target = resolve_target(root.as_deref().map(Path::new), file_path.as_deref())?;
        let is_file = target.is_file();
        #[cfg(target_os = "macos")]
        let cli = if is_file && valid_line.is_some() {
            resolve_macos_vscode_cli()
        } else {
            None
        };
        #[cfg(windows)]
        let cli = resolve_windows_vscode();
        #[cfg(all(not(target_os = "macos"), not(windows)))]
        let cli = resolve_vscode_in_path(std::env::var_os("PATH").as_deref());
        Ok::<_, ErrorPayload>((target, is_file, cli))
    })
    .await
    .map_err(|err| ErrorPayload::new(ErrorCode::Workspace, format!("路径校验任务异常: {err}")))??;

    #[cfg(target_os = "macos")]
    {
        if let Some(cli) = resolved_cli {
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
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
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
            let exe = resolved_cli.ok_or_else(|| {
                ErrorPayload::new(
                    ErrorCode::Workspace,
                    format!("未找到 {VSCODE_NAME} 可执行文件（{VSCODE_WINDOWS_EXE}）"),
                )
            })?;
            let mut c = tokio::process::Command::new(exe);
            c.creation_flags(crate::local_hub::CREATE_NO_WINDOW);
            let stripped = crate::commands::strip_windows_verbatim(&target);
            c.args(build_vscode_cli_args(&stripped, is_file, valid_line));
            c
        };
        #[cfg(not(windows))]
        let cmd = {
            let cli = resolved_cli.ok_or_else(|| {
                ErrorPayload::new(ErrorCode::Workspace, format!("未找到 {VSCODE_NAME} CLI"))
            })?;
            let mut c = tokio::process::Command::new(cli);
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
        for bad in [
            r"\\server\share\a.rs",
            "//server/share/a.rs",
            r"\\.\pipe\mesh",
        ] {
            assert_eq!(
                resolve_target(Some(root), Some(bad)).unwrap_err().code,
                ErrorCode::Forbidden,
                "bad={bad}"
            );
        }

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
        let vscode_bin = vscode_root.join("bin");
        let vscode_cmd = vscode_bin.join("code.cmd");
        let vscode_exe = vscode_root.join(VSCODE_WINDOWS_EXE);
        std::fs::create_dir_all(&vscode_bin)?;
        std::fs::write(&vscode_cmd, b"@echo off")?;
        std::fs::write(&vscode_exe, b"exe")?;
        assert_eq!(
            resolve_vscode_exe_from_cmd(&vscode_cmd),
            Some(vscode_exe.clone())
        );
        // 非 `bin/` 父目录不得向上乱爬定位 Code.exe。
        let non_bin = vscode_root.join("other");
        std::fs::create_dir_all(&non_bin)?;
        let non_bin_cmd = non_bin.join("code.cmd");
        std::fs::write(&non_bin_cmd, b"@echo off")?;
        assert_eq!(resolve_vscode_exe_from_cmd(&non_bin_cmd), None);

        // 仅含孤立 code.cmd（无对应 Code.exe）时必须返回 None，严禁回退执行 .cmd。
        let orphan_bin = dir.path().join("orphan-bin");
        std::fs::create_dir_all(&orphan_bin)?;
        std::fs::write(orphan_bin.join("code.cmd"), b"@echo off")?;
        let orphan_path = std::env::join_paths([
            Path::new("rel-bin"),
            Path::new(r"\\server\share\bin"),
            orphan_bin.as_path(),
        ])
        .map_err(std::io::Error::other)?;
        assert_eq!(
            resolve_windows_vscode_in(Some(orphan_path.as_os_str())),
            None
        );

        let mixed_path =
            std::env::join_paths([Path::new(""), Path::new("rel-bin"), vscode_bin.as_path()])
                .map_err(std::io::Error::other)?;
        assert_eq!(
            resolve_windows_vscode_in(Some(mixed_path.as_os_str())),
            Some(vscode_exe)
        );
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // 无执行位的 code 必须被忽略。
            std::fs::set_permissions(&path_cli, std::fs::Permissions::from_mode(0o644))?;
            let path_env = std::env::join_paths([&path_dir]).map_err(std::io::Error::other)?;
            assert_eq!(
                resolve_macos_vscode_cli_in(
                    std::slice::from_ref(&app_cli),
                    Some(path_env.as_os_str()),
                ),
                None
            );
            std::fs::set_permissions(&path_cli, std::fs::Permissions::from_mode(0o755))?;
        }
        // 空或相对 PATH 项必须被忽略。
        let bad_path = std::env::join_paths([Path::new(""), Path::new("relative/bin")])
            .map_err(std::io::Error::other)?;
        assert_eq!(
            resolve_macos_vscode_cli_in(std::slice::from_ref(&app_cli), Some(bad_path.as_os_str())),
            None
        );
        let path_env = std::env::join_paths([&path_dir]).map_err(std::io::Error::other)?;

        // App bundle 缺失时回退 PATH 中的可执行 code。
        assert_eq!(
            resolve_macos_vscode_cli_in(std::slice::from_ref(&app_cli), Some(path_env.as_os_str())),
            Some(path_cli.clone())
        );

        // App bundle 存在且可执行时优先命中 App bundle CLI。
        std::fs::write(&app_cli, b"#!/bin/sh")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&app_cli, std::fs::Permissions::from_mode(0o755))?;
        }
        assert_eq!(
            resolve_macos_vscode_cli_in(std::slice::from_ref(&app_cli), Some(path_env.as_os_str())),
            Some(app_cli)
        );

        // 均不存在时返回 None，触发上层回退 /usr/bin/open -a。
        let missing = dir.path().join("missing-code");
        assert_eq!(
            resolve_macos_vscode_cli_in(&[missing], Some(OsStr::new(""))),
            None
        );
        Ok(())
    }
}
