//! 真机登录目录与隔离工作进程环境校验。
//! 仅在显式指定专用测试目录 `MESH_CURSOR_SMOKE_HOME` 或 `MESH_CURSOR_LIVE=1` 时放行，绝不静默回退到日常账号。

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use tokio::process::Command;

pub type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// 专用登录目录模式下允许透传的纯网络代理与证书变量（不涉及账号凭据或用户目录）。
const NETWORK_PASSTHROUGH_KEYS: &[&str] = &[
    "TMPDIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "NODE_EXTRA_CA_CERTS",
];

/// 专用登录目录模式下禁止出现在工作进程环境中的宿主配置/凭据覆盖变量。
const FORBIDDEN_SMOKE_KEYS: &[&str] = &[
    "MESHAGENT_HOME",
    "CURSOR_API_KEY",
    "CURSOR_AUTH_TOKEN",
    "CURSOR_CONFIG_DIR",
    "CURSOR_DATA_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginMode {
    /// 专用隔离测试账号目录（强制文件凭据存储，清空宿主环境）。
    SmokeHome { home: PathBuf, real_home: PathBuf },
    /// 显式指定 `MESH_CURSOR_LIVE=1` 复用当前登录态。
    CurrentHome,
}

/// 校验并解析登录模式。只要设置了 `MESH_CURSOR_SMOKE_HOME`，无论是否同时设置了 `MESH_CURSOR_LIVE=1`，
/// 都只接受合法的专用目录，绝不静默回退到真实用户账号。
pub fn resolve_login_mode(
    smoke_home: Option<&OsStr>,
    live_flag: Option<&OsStr>,
    current_home: Option<&OsStr>,
) -> Result<LoginMode> {
    if let Some(raw) = smoke_home {
        if raw.is_empty() {
            return Err("MESH_CURSOR_SMOKE_HOME 不能为空，不回退到日常账号".into());
        }
        let candidate = Path::new(raw);
        let meta = fs::metadata(candidate).map_err(|err| {
            format!(
                "MESH_CURSOR_SMOKE_HOME 不可访问（{}）：{err}；不回退到日常账号",
                candidate.display()
            )
        })?;
        if !meta.is_dir() {
            return Err("MESH_CURSOR_SMOKE_HOME 必须是已存在的目录，不回退到日常账号".into());
        }
        let home = candidate.canonicalize()?;
        let real_raw = current_home.ok_or("HOME 未设置，无法核对专用测试目录边界")?;
        if real_raw.is_empty() {
            return Err("HOME 为空，无法核对专用测试目录边界".into());
        }
        let real_home = Path::new(real_raw).canonicalize()?;
        reject_real_account_overlap(&home, &real_home)?;
        return Ok(LoginMode::SmokeHome { home, real_home });
    }
    if live_flag == Some(OsStr::new("1")) {
        return Ok(LoginMode::CurrentHome);
    }
    Err("需显式指定 MESH_CURSOR_SMOKE_HOME=<专用目录> 或 MESH_CURSOR_LIVE=1".into())
}

fn reject_real_account_overlap(smoke_home: &Path, real_home: &Path) -> Result {
    if smoke_home == real_home {
        return Err("不能将日常账号 HOME 作为 MESH_CURSOR_SMOKE_HOME".into());
    }
    if real_home.starts_with(smoke_home) {
        return Err("MESH_CURSOR_SMOKE_HOME 不能是日常 HOME 的上级目录".into());
    }
    for protected in [".cursor", ".meshagent", ".config"] {
        let forbidden = real_home.join(protected);
        let resolved = forbidden.canonicalize().unwrap_or(forbidden);
        if smoke_home.starts_with(&resolved) {
            return Err(format!("MESH_CURSOR_SMOKE_HOME 不能指向日常 {protected} 目录").into());
        }
    }
    Ok(())
}

/// 在切换 HOME 前解析真实 Cursor CLI 路径。显式设置 `MESH_REAL_CURSOR_BIN` 时无效即报错，不静默回退。
pub fn resolve_cursor_bin(
    override_bin: Option<&OsStr>,
    search_path: Option<&OsStr>,
) -> Result<PathBuf> {
    if let Some(raw) = override_bin {
        if raw.is_empty() {
            return Err("MESH_REAL_CURSOR_BIN 不能为空".into());
        }
        let path = PathBuf::from(raw);
        if !is_executable(&path) {
            return Err(format!("MESH_REAL_CURSOR_BIN 不可执行：{}", path.display()).into());
        }
        return Ok(path.canonicalize().unwrap_or(path));
    }
    let path_var = search_path.ok_or("缺少 PATH，无法定位 Cursor CLI (`agent`)")?;
    for dir in std::env::split_paths(path_var) {
        for name in ["agent", "cursor-agent"] {
            let candidate = dir.join(name);
            if is_executable(&candidate) {
                return Ok(candidate.canonicalize().unwrap_or(candidate));
            }
        }
    }
    Err("未找到可执行 Cursor CLI (`agent` / `cursor-agent`)，请设置 MESH_REAL_CURSOR_BIN".into())
}

/// 为清空环境后的专用 HOME 工作进程构造最小可执行 `PATH`（仅含系统目录与 `node` 所在目录）。
pub fn minimal_worker_path(parent_path: Option<&OsStr>) -> Result<OsString> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push = |dir: PathBuf| {
        if !dir.as_os_str().is_empty() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    if let Some(raw) = parent_path {
        for dir in std::env::split_paths(raw) {
            if is_executable(&dir.join("node")) {
                push(dir);
                break;
            }
        }
    }
    for sys in [
        "/usr/bin",
        "/bin",
        "/usr/sbin",
        "/sbin",
        "/opt/homebrew/bin",
        "/usr/local/bin",
    ] {
        let dir = PathBuf::from(sys);
        if dir.is_dir() {
            push(dir);
        }
    }
    std::env::join_paths(dirs).map_err(|err| format!("构造工作进程 PATH 失败: {err}").into())
}

/// 组装隔离工作进程环境变量。
pub fn apply_worker_env(
    cmd: &mut Command,
    mode: &LoginMode,
    real_bin: &Path,
    guard: &Path,
    case: &str,
    probe: &str,
    max_prompts: usize,
) -> Result {
    let prompts = max_prompts.to_string();
    match mode {
        LoginMode::SmokeHome { home, real_home } => {
            let parent_path =
                mesh_execution::tool_search_path().or_else(|| std::env::var_os("PATH"));
            let clean_path = minimal_worker_path(parent_path.as_deref())?;
            let preserved: Vec<(&str, OsString)> = NETWORK_PASSTHROUGH_KEYS
                .iter()
                .filter_map(|&key| std::env::var_os(key).map(|val| (key, val)))
                .collect();
            cmd.env_clear()
                .env("HOME", home)
                .env("AGENT_CLI_CREDENTIAL_STORE", "file")
                .env("PATH", clean_path)
                .env("MESH_CURSOR_SMOKE_HOME", home)
                .env("MESH_REAL_HOME_GUARD", real_home)
                .env("MESH_REAL_CURSOR_BIN", real_bin)
                .env("MESHAGENT_CURSOR_BIN", guard)
                .env("MESH_LIVE_WORKER", case)
                .env("MESH_LIVE_PROBE", probe)
                .env("MESH_LIVE_MAX_PROMPTS", &prompts);
            for (key, val) in preserved {
                cmd.env(key, val);
            }
        }
        LoginMode::CurrentHome => {
            cmd.env_remove("MESHAGENT_HOME")
                .env("MESH_CURSOR_LIVE", "1")
                .env("MESH_REAL_CURSOR_BIN", real_bin)
                .env("MESHAGENT_CURSOR_BIN", guard)
                .env("MESH_LIVE_WORKER", case)
                .env("MESH_LIVE_PROBE", probe)
                .env("MESH_LIVE_MAX_PROMPTS", &prompts);
        }
    }
    Ok(())
}

/// 工作进程启动后二次核验守卫、真实二进制和登录目录边界。
pub fn verify_worker_env(case: &str, guard_src: &str, max_prompts: usize) -> Result {
    let guard = std::env::var_os("MESHAGENT_CURSOR_BIN").ok_or("缺少真机守卫")?;
    let real_bin = std::env::var_os("MESH_REAL_CURSOR_BIN").ok_or("缺少真实 Cursor CLI 路径")?;
    if std::env::var_os("MESHAGENT_HOME").is_some()
        || std::env::var("MESH_LIVE_WORKER").as_deref() != Ok(case)
        || std::env::var("MESH_LIVE_MAX_PROMPTS").ok().as_deref()
            != Some(max_prompts.to_string().as_str())
        || fs::read_to_string(&guard)? != guard_src
        || !is_executable(Path::new(&real_bin))
    {
        return Err("真机守卫环境不匹配".into());
    }
    if let Some(smoke_home) = std::env::var_os("MESH_CURSOR_SMOKE_HOME") {
        let home = std::env::var_os("HOME").ok_or("专用测试进程缺少 HOME")?;
        let real_guard = std::env::var_os("MESH_REAL_HOME_GUARD").ok_or("缺少日常 HOME 守卫")?;
        let store = std::env::var("AGENT_CLI_CREDENTIAL_STORE").ok();
        let leaked = FORBIDDEN_SMOKE_KEYS
            .iter()
            .copied()
            .find(|k| std::env::var_os(k).is_some());
        verify_smoke_worker_invariants(
            Path::new(&smoke_home),
            Path::new(&home),
            Path::new(&real_guard),
            store.as_deref(),
            leaked,
        )?;
    } else if std::env::var("MESH_CURSOR_LIVE").as_deref() != Ok("1") {
        return Err("工作进程缺少显式真机授权标志".into());
    }
    Ok(())
}

pub fn verify_smoke_worker_invariants(
    smoke_home: &Path,
    worker_home: &Path,
    real_home: &Path,
    credential_store: Option<&str>,
    leaked_key: Option<&str>,
) -> Result {
    if let Some(key) = leaked_key {
        return Err(format!("专用测试进程泄漏了宿主环境变量：{key}").into());
    }
    if credential_store != Some("file") {
        return Err(
            "专用测试进程必须设置 AGENT_CLI_CREDENTIAL_STORE=file，避免回退本机钥匙串".into(),
        );
    }
    let smoke = smoke_home.canonicalize()?;
    let home = worker_home.canonicalize()?;
    let real = real_home.canonicalize()?;
    if smoke != home {
        return Err("专用测试进程的 HOME 与 MESH_CURSOR_SMOKE_HOME 不一致".into());
    }
    reject_real_account_overlap(&home, &real)
}

pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::TempDir;

    #[test]
    fn rejects_when_neither_smoke_home_nor_live_is_specified() -> Result {
        let fake_home = TempDir::create()?;
        assert!(resolve_login_mode(None, None, Some(fake_home.path().as_os_str())).is_err());
        assert!(
            resolve_login_mode(
                None,
                Some(OsStr::new("0")),
                Some(fake_home.path().as_os_str())
            )
            .is_err()
        );
        assert!(
            resolve_login_mode(
                None,
                Some(OsStr::new("true")),
                Some(fake_home.path().as_os_str())
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_smoke_home_without_falling_back_to_live() -> Result {
        let real_home = TempDir::create()?;
        let missing = real_home.path().join("does-not-exist");
        let file = real_home.path().join("not-a-dir");
        fs::write(&file, "x")?;
        let cursor_dir = real_home.path().join(".cursor");
        let mesh_dir = real_home.path().join(".meshagent");
        fs::create_dir_all(&cursor_dir)?;
        fs::create_dir_all(&mesh_dir)?;
        let symlink_home = TempDir::create()?;
        let link = symlink_home.path().join("home-alias");
        std::os::unix::fs::symlink(real_home.path(), &link)?;

        for bad in [
            OsStr::new(""),
            missing.as_os_str(),
            file.as_os_str(),
            real_home.path().as_os_str(),
            link.as_os_str(),
            cursor_dir.as_os_str(),
            mesh_dir.as_os_str(),
            real_home
                .path()
                .parent()
                .ok_or("临时目录应有父目录")?
                .as_os_str(),
        ] {
            // 即使同时设置了 MESH_CURSOR_LIVE=1，无效专用目录也必须直接拒绝，不可静默回退。
            assert!(
                resolve_login_mode(
                    Some(bad),
                    Some(OsStr::new("1")),
                    Some(real_home.path().as_os_str())
                )
                .is_err(),
                "应当拒绝非法 MESH_CURSOR_SMOKE_HOME: {bad:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn accepts_dedicated_smoke_home_and_verifies_worker_invariants() -> Result {
        let real_home = TempDir::create()?;
        let smoke = TempDir::create()?;
        let mode = resolve_login_mode(
            Some(smoke.path().as_os_str()),
            None,
            Some(real_home.path().as_os_str()),
        )?;
        assert_eq!(
            mode,
            LoginMode::SmokeHome {
                home: smoke.path().canonicalize()?,
                real_home: real_home.path().canonicalize()?,
            }
        );
        verify_smoke_worker_invariants(
            smoke.path(),
            smoke.path(),
            real_home.path(),
            Some("file"),
            None,
        )?;
        assert!(
            verify_smoke_worker_invariants(
                smoke.path(),
                smoke.path(),
                real_home.path(),
                None,
                None
            )
            .is_err()
        );
        assert!(
            verify_smoke_worker_invariants(
                smoke.path(),
                real_home.path(),
                real_home.path(),
                Some("file"),
                None
            )
            .is_err()
        );
        assert!(
            verify_smoke_worker_invariants(
                smoke.path(),
                smoke.path(),
                real_home.path(),
                Some("file"),
                Some("CURSOR_API_KEY")
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_cursor_bin_override_without_fallback() -> Result {
        let dir = TempDir::create()?;
        let non_exec = dir.path().join("agent");
        fs::write(&non_exec, "#!/bin/sh\n")?;
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o600))?;
        assert!(resolve_cursor_bin(Some(non_exec.as_os_str()), None).is_err());
        assert!(resolve_cursor_bin(Some(OsStr::new("")), None).is_err());

        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o700))?;
        let found = resolve_cursor_bin(Some(non_exec.as_os_str()), None)?;
        assert_eq!(found, non_exec.canonicalize()?);
        Ok(())
    }
}
