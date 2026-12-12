//! 专用测试账号目录 `MESH_CURSOR_SMOKE_HOME` 校验与最小进程环境隔离。

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tokio::process::Command;

use crate::Result;

const NET_ENV: &[&str] = &[
    "TMPDIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];
const FORBIDDEN_SMOKE_ENV: &[&str] = &[
    "MESHAGENT_HOME",
    "MESH_CURSOR_LIVE",
    "CURSOR_API_KEY",
    "CURSOR_AUTH_TOKEN",
    "CURSOR_CONFIG_DIR",
    "CURSOR_DATA_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
];

pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

/// 指定 `MESH_CURSOR_SMOKE_HOME` 时只接受合法专用目录，绝不静默回退日常账号。
pub fn resolve(
    smoke: Option<&OsStr>,
    live: Option<&OsStr>,
    real_home: Option<&OsStr>,
) -> Result<Option<(PathBuf, PathBuf)>> {
    if let Some(raw) = smoke {
        if raw.is_empty() || !fs::metadata(raw).is_ok_and(|m| m.is_dir()) {
            return Err("MESH_CURSOR_SMOKE_HOME 必须是已存在目录，不回退日常账号".into());
        }
        let home = Path::new(raw).canonicalize()?;
        let real =
            Path::new(real_home.filter(|h| !h.is_empty()).ok_or("HOME 未设置")?).canonicalize()?;
        if home == real
            || real.starts_with(&home)
            || [".cursor", ".meshagent", ".config"].iter().any(|dir| {
                let p = real.join(dir);
                home.starts_with(p.canonicalize().unwrap_or(p))
            })
        {
            return Err("MESH_CURSOR_SMOKE_HOME 不能指向或包含日常账号目录".into());
        }
        return Ok(Some((home, real)));
    }
    if live == Some(OsStr::new("1")) {
        return Ok(None);
    }
    Err("需显式指定 MESH_CURSOR_SMOKE_HOME=<专用目录> 或 MESH_CURSOR_LIVE=1".into())
}

pub fn resolve_cursor_bin(explicit: Option<&OsStr>, path: Option<&OsStr>) -> Result<PathBuf> {
    if let Some(raw) = explicit {
        let p = Path::new(raw);
        if raw.is_empty() || !is_executable(p) {
            return Err("MESH_REAL_CURSOR_BIN 不可执行，不静默回退".into());
        }
        return Ok(p.canonicalize().unwrap_or_else(|_| p.to_path_buf()));
    }
    for dir in std::env::split_paths(path.ok_or("缺少 PATH")?) {
        for name in ["agent", "cursor-agent"] {
            let bin = dir.join(name);
            if is_executable(&bin) {
                return Ok(bin.canonicalize().unwrap_or(bin));
            }
        }
    }
    Err("未找到可执行 Cursor CLI，请设置 MESH_REAL_CURSOR_BIN".into())
}

fn minimal_path() -> Result<OsString> {
    let mut dirs = Vec::new();
    let base = mesh_execution::tool_search_path().or_else(|| std::env::var_os("PATH"));
    if let Some(raw) = base
        && let Some(dir) = std::env::split_paths(&raw).find(|d| is_executable(&d.join("node")))
    {
        dirs.push(dir);
    }
    for sys in [
        "/usr/bin",
        "/bin",
        "/usr/sbin",
        "/sbin",
        "/opt/homebrew/bin",
        "/usr/local/bin",
    ] {
        let p = PathBuf::from(sys);
        if p.is_dir() && !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    Ok(std::env::join_paths(dirs)?)
}

pub fn configure_worker(cmd: &mut Command, smoke: Option<(PathBuf, PathBuf)>) -> Result {
    if let Some((home, real_home)) = smoke {
        let kept: Vec<_> = NET_ENV
            .iter()
            .filter_map(|&k| std::env::var_os(k).map(|v| (k, v)))
            .collect();
        cmd.env_clear()
            .env("HOME", &home)
            .env("AGENT_CLI_CREDENTIAL_STORE", "file")
            .env("PATH", minimal_path()?)
            .env("MESH_CURSOR_SMOKE_HOME", &home)
            .env("MESH_REAL_HOME_GUARD", &real_home);
        for (k, v) in kept {
            cmd.env(k, v);
        }
    } else {
        cmd.env_remove("MESHAGENT_HOME")
            .env("MESH_CURSOR_LIVE", "1");
    }
    Ok(())
}

pub fn verify_worker() -> Result {
    let real_bin = std::env::var_os("MESH_REAL_CURSOR_BIN").ok_or("缺少真实 CLI 路径")?;
    if !is_executable(Path::new(&real_bin)) {
        return Err("真实 Cursor CLI 路径不可执行".into());
    }
    if let Some(smoke) = std::env::var_os("MESH_CURSOR_SMOKE_HOME") {
        let home = Path::new(&std::env::var_os("HOME").ok_or("缺少 HOME")?).canonicalize()?;
        let real = Path::new(&std::env::var_os("MESH_REAL_HOME_GUARD").ok_or("缺少守卫")?)
            .canonicalize()?;
        if home != Path::new(&smoke).canonicalize()?
            || home == real
            || std::env::var("AGENT_CLI_CREDENTIAL_STORE").as_deref() != Ok("file")
            || FORBIDDEN_SMOKE_ENV
                .iter()
                .any(|k| std::env::var_os(k).is_some())
        {
            return Err("专用测试目录环境隔离不完整".into());
        }
    } else if std::env::var("MESH_CURSOR_LIVE").as_deref() != Ok("1") {
        return Err("需显式指定 MESH_CURSOR_SMOKE_HOME 或 MESH_CURSOR_LIVE=1".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::TempDir;
    use std::time::Duration;
    use tokio::time::timeout;

    #[tokio::test]
    async fn rejects_unsafe_or_missing_smoke_home() -> Result {
        let real = TempDir::create()?;
        let smoke = TempDir::create()?;
        let missing = real.path().join("missing");
        let file = real.path().join("file");
        let link = smoke.path().join("real-alias");
        fs::write(&file, "x")?;
        fs::create_dir_all(real.path().join(".cursor"))?;
        std::os::unix::fs::symlink(real.path(), &link)?;

        assert!(resolve(None, None, Some(real.path().as_os_str())).is_err());
        for bad in [
            OsStr::new(""),
            missing.as_os_str(),
            file.as_os_str(),
            real.path().as_os_str(),
            link.as_os_str(),
            real.path().join(".cursor").as_os_str(),
            real.path().parent().ok_or("缺少父目录")?.as_os_str(),
        ] {
            // 即使同时设置了 MESH_CURSOR_LIVE=1，非法专用目录也绝不回退日常账号。
            assert!(
                resolve(
                    Some(bad),
                    Some(OsStr::new("1")),
                    Some(real.path().as_os_str())
                )
                .is_err()
            );
        }
        let expected = Some((smoke.path().canonicalize()?, real.path().canonicalize()?));
        assert_eq!(
            resolve(
                Some(smoke.path().as_os_str()),
                None,
                Some(real.path().as_os_str())
            )?,
            expected
        );
        // 同时设置合法专用目录与 MESH_CURSOR_LIVE=1 时，专用目录必须优先。
        assert_eq!(
            resolve(
                Some(smoke.path().as_os_str()),
                Some(OsStr::new("1")),
                Some(real.path().as_os_str())
            )?,
            expected
        );
        assert!(resolve_cursor_bin(Some(missing.as_os_str()), None).is_err());

        for case in ["cursor_scoped_dialogues", crate::profile::CASE] {
            for extra in [
                vec![],
                vec![
                    (
                        "MESH_CURSOR_SMOKE_HOME",
                        missing.to_string_lossy().into_owned(),
                    ),
                    ("MESH_CURSOR_LIVE", "1".into()),
                ],
            ] {
                let mut cmd = Command::new(std::env::current_exe()?);
                cmd.args(["--exact", case, "--ignored"])
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .env("HOME", real.path())
                    .kill_on_drop(true);
                for (k, v) in extra {
                    cmd.env(k, v);
                }
                assert!(
                    !timeout(Duration::from_secs(10), cmd.output())
                        .await??
                        .status
                        .success(),
                    "{case} 应拒绝缺失或非法账号配置"
                );
            }
        }
        Ok(())
    }
}
