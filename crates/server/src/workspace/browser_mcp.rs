//! `mesh-server browser-mcp` 轻量外部 MCP 代理：
//!
//! - 不内置任何浏览器自动化引擎，完全透传给标准外部 `@playwright/mcp@latest`；
//! - 会话未调用浏览器工具时不拉起 Chrome（零内存占用）；
//! - Agent 首次发起 `tools/call` 时自动按需拉起/复用宿主机共享 Chrome（`~/.meshagent/browser-profile`），
//!   让 Agent 与桌面/手机「网页」标签始终操控同一持久化浏览器。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::workspace::web_browser::{
    discover_existing_cdp, ensure_detached_browser_on_port, pick_cdp_port,
};

/// 启动默认共享浏览器 MCP 透明桥接进程（stdin/stdout 对接 Agent CLI，下游对接 `@playwright/mcp`）。
///
/// 若传入 Hub 签发的会话专属 `cdp_endpoint`（回环代理），则直接透传给 `@playwright/mcp`，
/// 由代理按需确保 Chrome 就绪并按根会话隔离标签页；否则回退至旧版端口自动探测模式。
pub async fn run_browser_mcp(data_dir: &Path, cdp_endpoint: Option<&str>) -> Result<(), String> {
    let (endpoint, managed_local_port) = match cdp_endpoint.map(str::trim).filter(|s| !s.is_empty())
    {
        Some(custom) => {
            if !custom.starts_with("http://127.0.0.1:") && !custom.starts_with("http://localhost:")
            {
                return Err(format!("安全策略拒绝非本机回环 CDP 代理地址: {custom}"));
            }
            (custom.to_owned(), None)
        }
        None => {
            let port = match discover_existing_cdp().await {
                Some((p, _)) => p,
                None => pick_cdp_port().map_err(|err| err.to_string())?,
            };
            (format!("http://127.0.0.1:{port}"), Some(port))
        }
    };
    let enriched_path = build_enriched_path();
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
        &endpoint,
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
            if n == 0 {
                break;
            }
            if out.write_all(&buf[..n]).await.is_err() || out.flush().await.is_err() {
                break;
            }
        }
    });

    let mut stdin_lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = stdin_lines.next_line().await {
        if let Some(port) = managed_local_port
            && is_tools_call_line(&line)
            && let Err(err) = ensure_detached_browser_on_port(data_dir, port).await
        {
            eprintln!("mesh-server browser-mcp 拉起宿主机 Chrome 失败: {err}");
        }
        if child_stdin.write_all(line.as_bytes()).await.is_err()
            || child_stdin.write_all(b"\n").await.is_err()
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

fn is_tools_call_line(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.contains("tools/call") {
        return false;
    }
    serde_json::from_str::<Value>(trimmed)
        .ok()
        .and_then(|v| v.get("method").and_then(Value::as_str).map(str::to_owned))
        .is_some_and(|m| m == "tools/call")
}

/// 补齐 GUI 应用启动时缺失的常见 Node/Homebrew/nvm PATH 目录，确保能找到 `npx` 与 `node`。
fn build_enriched_path() -> OsString {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let mut extras: Vec<PathBuf> = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        extras.push(home.join(".volta/bin"));
        extras.push(home.join(".fnm/current/bin"));
        extras.push(home.join(".local/bin"));
        if let Some(nvm_bin) = newest_nvm_node_bin(&home) {
            extras.push(nvm_bin);
        }
    }
    for dir in extras {
        if dir.is_dir() && !dirs.iter().any(|d| d == &dir) {
            dirs.push(dir);
        }
    }
    std::env::join_paths(dirs).unwrap_or_else(|_| std::env::var_os("PATH").unwrap_or_default())
}

fn newest_nvm_node_bin(home: &Path) -> Option<PathBuf> {
    let versions = home.join(".nvm/versions/node");
    let entries = std::fs::read_dir(&versions).ok()?;
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|item| item.path().join("bin")))
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs.pop()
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
    fn detects_only_jsonrpc_tools_call_requests() {
        assert!(is_tools_call_line(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"browser_navigate"}}"#
        ));
        assert!(!is_tools_call_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#
        ));
        assert!(!is_tools_call_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#
        ));
        assert!(!is_tools_call_line(
            r#"{"jsonrpc":"2.0","id":4,"result":{"note":"mentions tools/call in text"}}"#
        ));
    }
}
