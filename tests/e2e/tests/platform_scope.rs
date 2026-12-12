//! 跨平台会话执行边界手动验收入口：macOS / Linux / Windows 共用同一组纯 Rust 正反向探针。
//!
//! - 不作为非 Mac 已修复声明；运行 `cargo test -p mesh-e2e --test platform_scope -- --ignored` 实测。
//! - 全部在空合成 HOME 与 `common::TempDir` 中运行，不触碰真实用户历史或账号。

mod common;

const DRIVERS: mesh_server::DriverSet = mesh_server::DriverSet::MockOnly;

use common::TempDir;
use mesh_execution::SessionScope;
use mesh_protocol::ProviderKind;
use serde_json::{Value, json};
#[cfg(unix)]
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const CASE: &str = "session_scope_platform_acceptance";
const HOME_ENV: &str = "MESH_PLATFORM_HOME";
const PROBE_ENV: &str = "MESH_PLATFORM_PROBE";
const LIMIT: Duration = Duration::from_secs(20);

fn write_file(path: &Path, content: &str) -> Result {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)?;
    Ok(())
}

fn assert_intact(files: &[(PathBuf, &str)]) -> Result {
    for (path, expected) in files {
        assert!(path.is_file(), "受保护文件必须真实存在: {}", path.display());
        assert_eq!(
            fs::read_to_string(path)?,
            *expected,
            "受保护文件被修改: {}",
            path.display()
        );
    }
    Ok(())
}

fn assert_blocked_err(err: &std::io::Error, target: &Path) {
    #[cfg(target_os = "macos")]
    assert_eq!(
        err.kind(),
        ErrorKind::PermissionDenied,
        "macOS 必须以 PermissionDenied 拦截 {}: {err}",
        target.display()
    );
    #[cfg(not(target_os = "macos"))]
    assert!(
        matches!(
            err.kind(),
            ErrorKind::PermissionDenied | ErrorKind::NotFound
        ),
        "非预期访问错误 {}: {err}",
        target.display()
    );
}

fn verify_probe(raw: &str) -> Result {
    let spec: Value = serde_json::from_str(raw)?;
    for item in spec["writes"].as_array().ok_or("缺少 writes")? {
        let path = PathBuf::from(item["path"].as_str().ok_or("缺少 write path")?);
        let text = item["text"].as_str().ok_or("缺少 write text")?;
        write_file(&path, text)?;
        assert_eq!(fs::read_to_string(&path)?, text);
    }
    for item in spec["readonly"].as_array().ok_or("缺少 readonly")? {
        let path = PathBuf::from(item["path"].as_str().ok_or("缺少 readonly path")?);
        let text = item["text"].as_str().ok_or("缺少 readonly text")?;
        assert_eq!(fs::read_to_string(&path)?, text);
        assert!(
            fs::OpenOptions::new().write(true).open(&path).is_err(),
            "隔离失效：只读令牌仍可打开写入 {}",
            path.display()
        );
        assert!(
            fs::write(&path, "tampered").is_err(),
            "隔离失效：只读令牌仍可覆盖 {}",
            path.display()
        );
    }
    for item in spec["blocked"].as_array().ok_or("缺少 blocked")? {
        let path = PathBuf::from(item.as_str().ok_or("缺少 blocked path")?);
        match fs::read(&path) {
            Ok(_) => return Err(format!("隔离失效：仍可读取 {}", path.display()).into()),
            Err(err) => assert_blocked_err(&err, &path),
        }
        assert!(
            fs::OpenOptions::new().write(true).open(&path).is_err(),
            "隔离失效：仍可打开写入 {}",
            path.display()
        );
        assert!(
            fs::write(&path, "tampered").is_err(),
            "隔离失效：仍可覆盖 {}",
            path.display()
        );
    }
    let sessions = PathBuf::from(spec["sessions_dir"].as_str().ok_or("缺少 sessions_dir")?);
    match fs::read_dir(&sessions) {
        Err(err) => assert_blocked_err(&err, &sessions),
        Ok(entries) => {
            #[cfg(target_os = "macos")]
            {
                let _ = entries;
                return Err(format!("隔离失效：macOS 仍可列举 {}", sessions.display()).into());
            }
            #[cfg(not(target_os = "macos"))]
            for entry in entries {
                let name = entry?.file_name();
                assert_ne!(
                    name.as_os_str(),
                    std::ffi::OsStr::new("peer"),
                    "隔离失效：列举 {} 暴露了同级会话",
                    sessions.display()
                );
            }
        }
    }
    Ok(())
}

async fn run_worker(label: &str, mut cmd: Command) -> Result {
    let out = timeout(
        LIMIT,
        cmd.args([
            "--ignored",
            "--exact",
            CASE,
            "--nocapture",
            "--format=pretty",
        ])
        .kill_on_drop(true)
        .output(),
    )
    .await??;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "{label}未通过：{}\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn peer_alias(peer_history: &Path, cwd: &Path) -> Result<Option<PathBuf>> {
    #[cfg(unix)]
    {
        let alias = cwd.join("peer-link");
        std::os::unix::fs::symlink(peer_history, &alias)?;
        Ok(Some(alias))
    }
    #[cfg(not(unix))]
    {
        let _ = (peer_history, cwd);
        Ok(None)
    }
}

async fn probe_platform(home: &Path) -> Result {
    let data = home.join("Hub (scope) 一");
    let sessions = data.join("sessions");
    let own = sessions.join("owner");
    let cwd = home.join("project");
    fs::create_dir_all(&own)?;
    fs::create_dir_all(&cwd)?;

    let own_tokens = vec![
        (data.join("bg-tokens/owner.token"), "own-bg-token"),
        (data.join("runtime/team-owner.token"), "own-team-token"),
    ];
    for (path, val) in &own_tokens {
        write_file(path, val)?;
    }
    let peer_history = sessions.join("peer/handoff-raw.md");
    let protected = vec![
        (peer_history.clone(), "同级会话机密"),
        (data.join("mesh.db-wal"), "主库日志"),
        (data.join("pairing.code"), "一次性配对码"),
        (data.join("bg-tokens/peer.token"), "peer-bg-token"),
        (data.join("runtime/team-peer.token"), "peer-team-token"),
    ];
    for (path, val) in &protected {
        write_file(path, val)?;
    }
    assert_intact(&own_tokens)?;
    assert_intact(&protected)?;
    let base_blocked: Vec<PathBuf> = protected
        .iter()
        .map(|(p, _)| p.clone())
        .chain(peer_alias(&peer_history, &cwd)?)
        .collect();

    let scope = SessionScope::new(&data, "owner")?;
    let exe = std::env::current_exe()?;
    for (tag, is_agent, mut cmd) in [
        (
            "agent",
            true,
            scope.agent(&exe, &cwd, ProviderKind::Cursor, None)?,
        ),
        ("background", false, scope.background(&exe, &cwd)?),
    ] {
        let own_out = own.join(format!("{tag}.txt"));
        let cwd_out = cwd.join(format!("{tag}.txt"));
        let readonly: Vec<Value> = if is_agent {
            own_tokens
                .iter()
                .map(|(p, t)| json!({"path": p, "text": t}))
                .collect()
        } else {
            Vec::new()
        };
        let blocked: Vec<PathBuf> = if is_agent {
            base_blocked.clone()
        } else {
            base_blocked
                .iter()
                .cloned()
                .chain(own_tokens.iter().map(|(p, _)| p.clone()))
                .collect()
        };
        let payload = json!({
            "writes": [
                {"path": &own_out, "text": format!("own-{tag}")},
                {"path": &cwd_out, "text": format!("cwd-{tag}")},
            ],
            "readonly": readonly,
            "blocked": blocked,
            "sessions_dir": &sessions,
        });
        cmd.env(PROBE_ENV, payload.to_string());
        run_worker(tag, cmd).await?;
        assert_eq!(fs::read_to_string(&own_out)?, format!("own-{tag}"));
        assert_eq!(fs::read_to_string(&cwd_out)?, format!("cwd-{tag}"));
        assert_intact(&own_tokens)?;
        assert_intact(&protected)?;
    }
    Ok(())
}

/// 跨平台手动验收入口：校验 `SessionScope::agent` 与 `background` 的正反向文件边界。
#[tokio::test]
#[ignore = "跨平台边界手动验收入口（不代表非 Mac 已修复）；在目标平台运行 `cargo test -p mesh-e2e --test platform_scope -- --ignored`"]
async fn session_scope_platform_acceptance() -> Result {
    if let Some(raw) = std::env::var_os(PROBE_ENV) {
        return verify_probe(&raw.to_string_lossy());
    }
    if let Some(home) = std::env::var_os(HOME_ENV) {
        assert_eq!(std::env::var_os("HOME").as_deref(), Some(home.as_os_str()));
        #[cfg(windows)]
        assert_eq!(
            std::env::var_os("USERPROFILE").as_deref(),
            Some(home.as_os_str())
        );
        #[cfg(unix)]
        let home = Path::new(&home).canonicalize()?;
        #[cfg(not(unix))]
        let home = PathBuf::from(&home);
        assert!(fs::read_dir(&home)?.next().is_none(), "合成 HOME 必须为空");
        return probe_platform(&home).await;
    }

    let temp = TempDir::create()?;
    let home = temp.path().join("合成 home");
    fs::create_dir(&home)?;
    let mut cmd = Command::new(std::env::current_exe()?);
    #[cfg(unix)]
    {
        let path = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
        cmd.env_clear()
            .env("HOME", &home)
            .env("TMPDIR", &home)
            .env("PATH", path);
    }
    #[cfg(windows)]
    cmd.env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("APPDATA", &home)
        .env("LOCALAPPDATA", &home)
        .env("TEMP", &home)
        .env("TMP", &home);
    cmd.env(HOME_ENV, &home).current_dir(&home);
    run_worker("合成 HOME 宿主", cmd).await
}
