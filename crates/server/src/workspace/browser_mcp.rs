//! `mesh-server browser-mcp` 轻量外部 MCP 透传进程：
//!
//! - 不内置任何浏览器自动化引擎，完全透传给标准外部 `@playwright/mcp@latest`；
//! - 强制使用 Hub 签发的会话隔离回环 `--cdp-endpoint`，由 Hub 独占拉起隔离 Chrome for Testing / Chromium 并按根会话隔离标签页。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

/// 启动默认共享浏览器 MCP 透明桥接进程（stdin/stdout 对接 Agent CLI，下游对接 `@playwright/mcp`）。
///
/// 强制要求传入 Hub 签发的回环 `--cdp-endpoint` 代理地址，拒绝无代理端口探测与非本机地址。
pub async fn run_browser_mcp(data_dir: &Path, cdp_endpoint: Option<&str>) -> Result<(), String> {
    let endpoint = validate_cdp_endpoint(cdp_endpoint)?;
    let enriched_path = mesh_execution::tool_search_path().unwrap_or_default();
    let npx = find_npx_binary(&enriched_path)
        .ok_or_else(|| "未找到 npx（请安装 Node.js 以启用默认浏览器 MCP）".to_owned())?;

    let output_dir = data_dir.join("browser-output");
    let _ = tokio::fs::create_dir_all(&output_dir).await;
    let output_dir_str = output_dir.to_string_lossy().into_owned();
    let mut cmd = Command::new(&npx);
    cmd.args([
        "-y",
        "@playwright/mcp@latest",
        "--cdp-endpoint",
        endpoint,
        "--output-dir",
        &output_dir_str,
    ])
    .env("PATH", &enriched_path)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("启动 @playwright/mcp 失败: {err}"))?;
    let mut child_stdin = child
        .stdin
        .take()
        .ok_or_else(|| "获取 @playwright/mcp stdin 失败".to_owned())?;
    let mut child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| "获取 @playwright/mcp stdout 失败".to_owned())?;

    let stdout_task = tokio::spawn(async move {
        let mut out = tokio::io::stdout();
        let mut buf = [0u8; 16 * 1024];
        while let Ok(n) = child_stdout.read(&mut buf).await {
            if n == 0 || out.write_all(&buf[..n]).await.is_err() || out.flush().await.is_err() {
                break;
            }
        }
    });

    let mut stdin = tokio::io::stdin();
    let mut buf = [0u8; 16 * 1024];
    while let Ok(n) = stdin.read(&mut buf).await {
        if n == 0
            || child_stdin.write_all(&buf[..n]).await.is_err()
            || child_stdin.flush().await.is_err()
        {
            break;
        }
    }

    drop(child_stdin);
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let _ = Command::new("/bin/kill")
            .args(["-KILL", &format!("-{pid}")])
            .status()
            .await;
    }
    let _ = child.kill().await;
    stdout_task.abort();
    Ok(())
}

fn validate_cdp_endpoint(cdp_endpoint: Option<&str>) -> Result<&str, String> {
    let endpoint = cdp_endpoint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "缺少 Hub 签发的 --cdp-endpoint 回环代理地址".to_owned())?;
    if !endpoint.starts_with("http://127.0.0.1:") && !endpoint.starts_with("http://localhost:") {
        return Err(format!("安全策略拒绝非本机回环 CDP 代理地址: {endpoint}"));
    }
    Ok(endpoint)
}

fn find_npx_binary(enriched_path: &OsString) -> Option<PathBuf> {
    #[cfg(windows)]
    let names = ["npx.cmd", "npx.exe", "npx"];
    #[cfg(not(windows))]
    let names = ["npx"];

    for dir in std::env::split_paths(enriched_path) {
        for name in names {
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
        assert!(validate_cdp_endpoint(None).is_err());
        assert!(validate_cdp_endpoint(Some("   ")).is_err());
        assert!(validate_cdp_endpoint(Some("http://192.168.1.2:9222/tok")).is_err());
        assert_eq!(
            validate_cdp_endpoint(Some("http://127.0.0.1:41234/tok")).ok(),
            Some("http://127.0.0.1:41234/tok")
        );
    }
}
