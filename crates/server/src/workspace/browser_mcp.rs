//! `mesh-server browser-mcp` 轻量外部 MCP 透传进程：
//!
//! - 不内置任何浏览器自动化引擎，透传给标准外部 `@playwright/mcp`（锁定版本）；
//! - 若本机 `~/.npm/_npx` 已缓存非软链 `@playwright/mcp/cli.js`，直接用 `node` 启动，免去常驻包装进程；
//! - bearer 令牌绝不通过进程命令行 `argv` 传递，改为读取 `0600` 令牌文件或环境变量并写入 `0600` 临时配置。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio_tungstenite::tungstenite::http::Uri;

use crate::workspace::private_fs::{
    ensure_real_dir, ensure_runtime_subdir, remove_verified_file, write_private_atomic,
};

const PLAYWRIGHT_MCP_VERSION: &str = "0.0.87";
const PLAYWRIGHT_MCP_PACKAGE: &str = "@playwright/mcp@0.0.87";
const BROWSER_MCP_CONFIG_PREFIX: &str = "pw-";
pub(crate) const BROWSER_TOKEN_FILE_ENV: &str = "MESH_BROWSER_CDP_TOKEN_FILE";
pub(crate) const BROWSER_TOKEN_ENV: &str = "MESH_BROWSER_CDP_TOKEN";

/// 启动时清理上次异常退出遗留的 `runtime/browser-mcp/pw-*.json` 普通文件（跳过软链）。
pub(crate) fn sweep_orphan_configs(cfg_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(cfg_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(BROWSER_MCP_CONFIG_PREFIX) || !name_str.ends_with(".json") {
            continue;
        }
        let path = entry.path();
        if is_real_non_symlink_file(&path) {
            let _ = remove_verified_file(&path);
        }
    }
}

struct TempConfigGuard(PathBuf);

impl Drop for TempConfigGuard {
    fn drop(&mut self) {
        let _ = remove_verified_file(&self.0);
    }
}

/// 启动默认共享浏览器 MCP 透明桥接进程（stdin/stdout 对接 Agent CLI，下游对接 `@playwright/mcp`）。
pub async fn run_browser_mcp(data_dir: &Path, cdp_endpoint: &str) -> Result<(), String> {
    let full_endpoint = resolve_cdp_endpoint(cdp_endpoint)?;
    let enriched_path = mesh_execution::tool_search_path().unwrap_or_default();
    ensure_real_dir(data_dir, false).map_err(|err| format!("校验数据目录失败: {err}"))?;
    let output_dir = data_dir.join("browser-output");
    ensure_real_dir(&output_dir, true).map_err(|err| format!("准备浏览器输出目录失败: {err}"))?;

    let cfg_dir = ensure_runtime_subdir(data_dir, Some("browser-mcp"))
        .map_err(|err| format!("准备浏览器配置目录失败: {err}"))?;
    let cfg_path = cfg_dir.join(format!("pw-{}.json", uuid::Uuid::new_v4().simple()));
    let cfg_body = serde_json::to_vec(&json!({
        "browser": { "cdpEndpoint": full_endpoint },
        "outputDir": output_dir.to_string_lossy(),
    }))
    .map_err(|err| format!("序列化浏览器配置失败: {err}"))?;
    write_private_atomic(&cfg_path, &cfg_body)
        .map_err(|err| format!("写出私有浏览器配置失败: {err}"))?;
    let _cfg_guard = TempConfigGuard(cfg_path.clone());

    let mut cmd = build_playwright_command(&enriched_path, &cfg_path)?;
    cmd.env("PATH", &enriched_path)
        .env_remove(BROWSER_TOKEN_ENV)
        .env_remove(BROWSER_TOKEN_FILE_ENV)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("启动 @playwright/mcp 失败: {err}"))?;
    let child_stdin = child
        .stdin
        .take()
        .ok_or_else(|| "获取 @playwright/mcp stdin 失败".to_owned())?;
    let mut child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| "获取 @playwright/mcp stdout 失败".to_owned())?;

    let output = async {
        let mut out = tokio::io::stdout();
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = child_stdout.read(&mut buf).await?;
            if n == 0 {
                return Ok::<(), std::io::Error>(());
            }
            out.write_all(&buf[..n]).await?;
            out.flush().await?;
        }
    };
    tokio::pin!(output);
    let (result, drained) = tokio::select! {
        r = forward_stdin(child_stdin) => (r, false),
        r = &mut output => (r, true),
        r = child.wait() => (r.map(|_| ()), false),
    };
    if !drained {
        let _ = tokio::time::timeout(Duration::from_secs(1), output).await;
    }
    mesh_execution::terminate(&mut child).await;
    result.map_err(|err| format!("浏览器 MCP 转发失败: {err}"))
}

fn build_playwright_command(
    enriched_path: &OsString,
    config_path: &Path,
) -> Result<Command, String> {
    if let Some(node) = find_binary(enriched_path, &["node.exe", "node"])
        && let Some(cli_js) = find_cached_playwright_cli()
    {
        let mut cmd = Command::new(node);
        cmd.arg(cli_js).arg("--config").arg(config_path);
        return Ok(cmd);
    }
    let npx = find_binary(enriched_path, &["npx.cmd", "npx.exe", "npx"])
        .ok_or_else(|| "未找到 npx（请安装 Node.js 以启用默认浏览器 MCP）".to_owned())?;
    let mut cmd = Command::new(npx);
    cmd.args(["-y", PLAYWRIGHT_MCP_PACKAGE, "--config"])
        .arg(config_path);
    Ok(cmd)
}

fn find_cached_playwright_cli() -> Option<PathBuf> {
    let home = crate::workspace::external_files::home_dir().ok()?;
    find_cached_playwright_cli_in(&home.join(".npm/_npx"))
}

fn is_real_non_symlink_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
}

fn is_real_non_symlink_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
}

fn matches_playwright_mcp_version(pkg_dir: &Path) -> bool {
    const MAX_PKG_JSON_BYTES: u64 = 64 * 1024;
    let pkg_json = pkg_dir.join("package.json");
    let Ok(meta) = std::fs::symlink_metadata(&pkg_json) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_PKG_JSON_BYTES {
        return false;
    }
    let Ok(raw) = std::fs::read_to_string(&pkg_json) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(&raw)
        .ok()
        .and_then(|v| {
            v.get("version")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .as_deref()
        == Some(PLAYWRIGHT_MCP_VERSION)
}

fn find_cached_playwright_cli_in(npx_root: &Path) -> Option<PathBuf> {
    if !is_real_non_symlink_dir(npx_root) {
        return None;
    }
    let mut best: Option<(SystemTime, PathBuf)> = None;
    let entries = std::fs::read_dir(npx_root).ok()?;
    for entry in entries.flatten() {
        let base = entry.path();
        let nm = base.join("node_modules");
        let scope = nm.join("@playwright");
        let pkg = scope.join("mcp");
        let cli = pkg.join("cli.js");
        if !is_real_non_symlink_dir(&base)
            || !is_real_non_symlink_dir(&nm)
            || !is_real_non_symlink_dir(&scope)
            || !is_real_non_symlink_dir(&pkg)
            || !is_real_non_symlink_file(&cli)
            || !matches_playwright_mcp_version(&pkg)
        {
            continue;
        }
        let mtime = std::fs::symlink_metadata(&cli)
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
            best = Some((mtime, cli));
        }
    }
    best.map(|(_, path)| path)
}

async fn forward_stdin(mut child_stdin: tokio::process::ChildStdin) -> std::io::Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    std::thread::Builder::new().spawn(move || {
        use std::io::Read;
        let mut input = std::io::stdin().lock();
        let mut buf = [0; 16 * 1024];
        loop {
            let chunk = match input.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => Ok(buf[..n].to_vec()),
                Err(err) => Err(err),
            };
            let failed = chunk.is_err();
            if tx.blocking_send(chunk).is_err() || failed {
                break;
            }
        }
    })?;
    while let Some(bytes) = rx.recv().await {
        child_stdin.write_all(&bytes?).await?;
        child_stdin.flush().await?;
    }
    Ok(())
}

fn read_token_from_env() -> Result<Option<String>, String> {
    if let Ok(file) = std::env::var(BROWSER_TOKEN_FILE_ENV)
        && !file.trim().is_empty()
    {
        let path = Path::new(file.trim());
        if !is_real_non_symlink_file(path) {
            return Err("浏览器令牌文件无效或为符号链接".into());
        }
        let raw =
            std::fs::read_to_string(path).map_err(|err| format!("读取令牌文件失败: {err}"))?;
        let token = raw.trim();
        if token.is_empty() || token.bytes().any(|b| b <= 0x20 || b == b'/' || b == 0x7f) {
            return Err("浏览器令牌文件内容无效".into());
        }
        return Ok(Some(token.to_owned()));
    }
    if let Ok(raw) = std::env::var(BROWSER_TOKEN_ENV) {
        let token = raw.trim();
        if !token.is_empty() {
            if token.bytes().any(|b| b <= 0x20 || b == b'/' || b == 0x7f) {
                return Err("浏览器令牌环境变量无效".into());
            }
            return Ok(Some(token.to_owned()));
        }
    }
    Ok(None)
}

fn resolve_cdp_endpoint(cdp_endpoint: &str) -> Result<String, String> {
    let endpoint = cdp_endpoint.trim();
    if endpoint.is_empty() {
        return Err("缺少 Hub 签发的 --cdp-endpoint 回环代理地址".to_owned());
    }
    let uri = endpoint.parse::<Uri>().map_err(|_| "无效的 CDP 代理地址")?;
    let authority = uri
        .authority()
        .map(|a| a.as_str())
        .ok_or_else(|| "需要带有效端口的本机回环 HTTP 代理地址".to_owned())?;
    if uri.scheme_str() != Some("http")
        || crate::workspace::web_http::parse_loopback_authority(authority).is_err()
    {
        return Err("需要带有效端口的本机回环 HTTP 代理地址".into());
    }
    let path_token = uri.path().trim_matches('/');
    if !path_token.is_empty() {
        return Ok(endpoint.to_owned());
    }
    let token = read_token_from_env()?
        .ok_or_else(|| "缺少浏览器 CDP 令牌（需通过令牌文件或环境变量传递）".to_owned())?;
    Ok(format!("http://{authority}/{token}"))
}

fn find_binary(enriched_path: &OsString, names: &[&str]) -> Option<PathBuf> {
    for dir in std::env::split_paths(enriched_path) {
        for name in names {
            #[cfg(not(windows))]
            if name.ends_with(".exe") || name.ends_with(".cmd") {
                continue;
            }
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_loopback_cdp_endpoint() {
        for invalid in [
            "http://localhost:0/t",
            "http://localhost:65536/t",
            "http://localhost:42/",
            "http://localhost:42",
            "http://user@localhost:42/t",
            "https://localhost:42/t",
        ] {
            assert!(resolve_cdp_endpoint(invalid).is_err(), "{invalid}");
        }
        assert!(resolve_cdp_endpoint("").is_err());
        assert!(resolve_cdp_endpoint("   ").is_err());
        assert!(resolve_cdp_endpoint("http://192.168.1.2:9222/tok").is_err());
        assert_eq!(
            resolve_cdp_endpoint("http://127.0.0.1:41234/tok").ok(),
            Some("http://127.0.0.1:41234/tok".to_owned())
        );
    }

    #[test]
    fn finds_cached_playwright_cli_under_npx_cache_and_rejects_symlink_or_wrong_version() {
        let dir = std::env::temp_dir().join(format!("mesh-bmcp-{}", uuid::Uuid::new_v4()));
        let cli = dir.join("abc123/node_modules/@playwright/mcp/cli.js");
        let pkg_dir = cli.parent().expect("parent");
        std::fs::create_dir_all(pkg_dir).expect("mkdir");
        std::fs::write(&cli, "// stub").expect("write");

        // 缺少 package.json 或版本不匹配时必须拒绝复用。
        assert_eq!(find_cached_playwright_cli_in(&dir), None);
        std::fs::write(pkg_dir.join("package.json"), r#"{"version":"0.0.86"}"#).expect("pkg");
        assert_eq!(find_cached_playwright_cli_in(&dir), None);
        std::fs::write(
            pkg_dir.join("package.json"),
            format!(r#"{{"version":"{PLAYWRIGHT_MCP_VERSION}"}}"#),
        )
        .expect("pkg ok");
        assert_eq!(find_cached_playwright_cli_in(&dir), Some(cli.clone()));

        #[cfg(unix)]
        {
            let evil = dir.join("evil.js");
            std::fs::write(&evil, "// evil").expect("write");
            std::fs::remove_file(&cli).expect("rm");
            std::os::unix::fs::symlink(&evil, &cli).expect("symlink");
            assert_eq!(find_cached_playwright_cli_in(&dir), None);
        }

        // 启动清扫仅删除普通 pw-*.json 文件，保留无关文件。
        let cfg_dir = dir.join("runtime");
        std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");
        let stale = cfg_dir.join("pw-stale.json");
        let keep = cfg_dir.join("other.json");
        std::fs::write(&stale, "{}").expect("stale");
        std::fs::write(&keep, "{}").expect("keep");
        sweep_orphan_configs(&cfg_dir);
        assert!(!stale.exists());
        assert!(keep.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
