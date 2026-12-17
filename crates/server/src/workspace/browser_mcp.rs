//! `mesh-server browser-mcp` 轻量外部 MCP 透传进程：
//!
//! - 不内置任何浏览器自动化引擎，透传给标准外部 `@playwright/mcp`；
//! - 若本机 `~/.npm/_npx` 已缓存 `@playwright/mcp/cli.js`，直接用 `node` 启动，免去常驻 ~94MB 的 `npm exec` 包装进程；
//! - 强制使用 Hub 签发的回环 `--cdp-endpoint`，按需唤醒宿主机单一托管 Chrome。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio_tungstenite::tungstenite::http::Uri;

/// 启动默认共享浏览器 MCP 透明桥接进程（stdin/stdout 对接 Agent CLI，下游对接 `@playwright/mcp`）。
pub async fn run_browser_mcp(data_dir: &Path, cdp_endpoint: &str) -> Result<(), String> {
    let endpoint = validate_cdp_endpoint(cdp_endpoint)?;
    let enriched_path = mesh_execution::tool_search_path().unwrap_or_default();
    let output_dir = data_dir.join("browser-output");
    let _ = tokio::fs::create_dir_all(&output_dir).await;

    let mut cmd = build_playwright_command(&enriched_path, endpoint, &output_dir)?;
    cmd.env("PATH", &enriched_path)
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
    endpoint: &str,
    output_dir: &Path,
) -> Result<Command, String> {
    if let Some(node) = find_binary(enriched_path, &["node.exe", "node"])
        && let Some(cli_js) = find_cached_playwright_cli()
    {
        let mut cmd = Command::new(node);
        cmd.arg(cli_js)
            .args(["--cdp-endpoint", endpoint, "--output-dir"])
            .arg(output_dir);
        return Ok(cmd);
    }
    let npx = find_binary(enriched_path, &["npx.cmd", "npx.exe", "npx"])
        .ok_or_else(|| "未找到 npx（请安装 Node.js 以启用默认浏览器 MCP）".to_owned())?;
    let mut cmd = Command::new(npx);
    cmd.args([
        "-y",
        "@playwright/mcp@latest",
        "--cdp-endpoint",
        endpoint,
        "--output-dir",
    ])
    .arg(output_dir);
    Ok(cmd)
}

fn find_cached_playwright_cli() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    find_cached_playwright_cli_in(&home.join(".npm/_npx"))
}

fn find_cached_playwright_cli_in(npx_root: &Path) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    let entries = std::fs::read_dir(npx_root).ok()?;
    for entry in entries.flatten() {
        let cli = entry.path().join("node_modules/@playwright/mcp/cli.js");
        if !cli.is_file() {
            continue;
        }
        let mtime = std::fs::metadata(&cli)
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

fn validate_cdp_endpoint(cdp_endpoint: &str) -> Result<&str, String> {
    let endpoint = cdp_endpoint.trim();
    if endpoint.is_empty() {
        return Err("缺少 Hub 签发的 --cdp-endpoint 回环代理地址".to_owned());
    }
    let uri = endpoint.parse::<Uri>().map_err(|_| "无效的 CDP 代理地址")?;
    if uri.scheme_str() != Some("http")
        || !matches!(uri.host(), Some("127.0.0.1" | "localhost" | "[::1]"))
        || uri.authority().is_none_or(|a| a.as_str().contains('@'))
        || uri.port_u16().is_none_or(|port| port == 0)
        || uri.path().trim_matches('/').is_empty()
    {
        return Err("需要带有效端口和路径的本机回环 HTTP 代理地址".into());
    }
    Ok(endpoint)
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
            assert!(validate_cdp_endpoint(invalid).is_err(), "{invalid}");
        }
        assert!(validate_cdp_endpoint("").is_err());
        assert!(validate_cdp_endpoint("   ").is_err());
        assert!(validate_cdp_endpoint("http://192.168.1.2:9222/tok").is_err());
        assert_eq!(
            validate_cdp_endpoint("http://127.0.0.1:41234/tok").ok(),
            Some("http://127.0.0.1:41234/tok")
        );
    }

    #[test]
    fn finds_cached_playwright_cli_under_npx_cache() {
        let dir = std::env::temp_dir().join(format!("mesh-bmcp-{}", uuid::Uuid::new_v4()));
        let cli = dir.join("abc123/node_modules/@playwright/mcp/cli.js");
        std::fs::create_dir_all(cli.parent().expect("parent")).expect("mkdir");
        std::fs::write(&cli, "// stub").expect("write");
        assert_eq!(find_cached_playwright_cli_in(&dir), Some(cli));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
