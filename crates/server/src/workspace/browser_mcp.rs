//! `mesh-server browser-mcp` 轻量外部 MCP 透传进程：
//!
//! - 不内置任何浏览器自动化引擎，透传给标准外部 `@playwright/mcp`（锁定版本）；
//! - 若本机 `~/.npm/_npx` 已缓存非软链 `@playwright/mcp/cli.js`，直接用 `node` 启动，免去常驻包装进程；
//! - bearer 令牌绝不通过进程命令行 `argv` 传递，强制读取 `0600` 令牌文件并写入 `0600` 临时配置。

use std::ffi::OsString;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio_tungstenite::tungstenite::http::Uri;

use crate::fs_util::{
    ensure_runtime_subdir, open_regular_readonly, remove_verified_file, write_private_atomic,
};
use crate::workspace::external_files::strip_verbatim_prefix;
use crate::workspace::web_upload::owner_download_subdir;

const PLAYWRIGHT_MCP_VERSION: &str = "0.0.87";
const BROWSER_MCP_CONFIG_PREFIX: &str = "pw-";
pub(crate) const BROWSER_TOKEN_FILE_ENV: &str = "MESH_BROWSER_CDP_TOKEN_FILE";
pub(crate) const BROWSER_OWNER_ID_ENV: &str = "MESH_BROWSER_OWNER_ID";
const MESHAGENT_NODE_BIN_ENV: &str = "MESHAGENT_NODE_BIN";
const MESHAGENT_PLAYWRIGHT_MCP_CLI_ENV: &str = "MESHAGENT_PLAYWRIGHT_MCP_CLI";

/// 启动时清理上次异常退出遗留的 `runtime/browser-mcp/pw-*.json` 普通文件（跳过软链）。
pub(crate) fn sweep_orphan_configs(cfg_dir: &Path) {
    crate::workspace::loopback_mcp::sweep_orphan_files(cfg_dir, BROWSER_MCP_CONFIG_PREFIX, ".json");
}

struct TempConfigGuard(PathBuf);

impl Drop for TempConfigGuard {
    fn drop(&mut self) {
        let _ = remove_verified_file(&self.0);
    }
}

fn build_playwright_config_json(full_endpoint: &str, output_dir: &Path) -> serde_json::Value {
    let clean_output = strip_verbatim_prefix(&output_dir.to_string_lossy());
    json!({
        "browser": { "cdpEndpoint": full_endpoint },
        "outputDir": clean_output,
    })
}

/// 启动默认共享浏览器 MCP 透明桥接进程（stdin/stdout 对接 Agent CLI，下游对接 `@playwright/mcp`）。
pub async fn run_browser_mcp(data_dir: &Path, cdp_endpoint: &str) -> Result<(), String> {
    let full_endpoint = resolve_cdp_endpoint(cdp_endpoint)?;
    let owner_id = read_owner_id_from_env()?;
    let enriched_path = mesh_execution::tool_search_path().unwrap_or_default();
    let output_dir = owner_download_subdir(data_dir, &owner_id)
        .map_err(|err| format!("准备会话浏览器输出目录失败: {err}"))?;

    let cfg_dir = ensure_runtime_subdir(data_dir, Some("browser-mcp"))
        .map_err(|err| format!("准备浏览器配置目录失败: {err}"))?;
    let cfg_path = cfg_dir.join(format!("pw-{}.json", uuid::Uuid::new_v4().simple()));
    let cfg_body = serde_json::to_vec(&build_playwright_config_json(&full_endpoint, &output_dir))
        .map_err(|err| format!("序列化浏览器配置失败: {err}"))?;
    write_private_atomic(&cfg_path, &cfg_body)
        .map_err(|err| format!("写出私有浏览器配置失败: {err}"))?;
    let _cfg_guard = TempConfigGuard(cfg_path.clone());

    let mut cmd = build_playwright_command(&enriched_path, &cfg_path)?;
    cmd.env("PATH", &enriched_path)
        .env_remove(BROWSER_TOKEN_FILE_ENV)
        .env_remove(BROWSER_OWNER_ID_ENV)
        .env_remove(MESHAGENT_NODE_BIN_ENV)
        .env_remove(MESHAGENT_PLAYWRIGHT_MCP_CLI_ENV)
        .env_remove("PLAYWRIGHT_MCP_ALLOW_UNRESTRICTED_FILE_ACCESS")
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy")
        .env_remove("NODE_OPTIONS")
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
    let term_sig = wait_termination_signal();
    let (result, drained, exit_status) = tokio::select! {
        _ = term_sig => (Ok(()), false, None),
        r = forward_stdin(child_stdin) => (r, false, None),
        r = &mut output => (r, true, None),
        r = child.wait() => match r {
            Ok(status) => (Ok(()), false, Some(status)),
            Err(err) => (Err(err), false, None),
        },
    };
    if !drained {
        let _ = tokio::time::timeout(Duration::from_secs(1), output).await;
    }
    let final_status = match exit_status {
        Some(status) => Some(status),
        None if drained => tokio::time::timeout(Duration::from_secs(1), child.wait())
            .await
            .ok()
            .and_then(Result::ok),
        None => None,
    };
    mesh_execution::terminate(&mut child).await;
    result.map_err(|err| format!("浏览器 MCP 转发失败: {err}"))?;
    if let Some(status) = final_status
        && !status.success()
    {
        return Err(format!("@playwright/mcp 异常退出: {status}"));
    }
    Ok(())
}

/// 等待外部终止信号（Unix: `SIGTERM` / `SIGINT`），确保 `_cfg_guard` 析构删除 `pw-*.json` 并终止子进程组（BUG-080 / BUG-461）。
async fn wait_termination_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sigint = signal(SignalKind::interrupt()).ok();
        tokio::select! {
            _ = async {
                match sigterm.as_mut() {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
            _ = async {
                match sigint.as_mut() {
                    Some(s) => { s.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn env_existing_file(name: &str) -> Option<PathBuf> {
    let raw = std::env::var_os(name)?;
    let s = raw.to_str()?.trim();
    if s.is_empty() {
        return None;
    }
    let path = PathBuf::from(s);
    path.is_file().then_some(path)
}

fn build_playwright_command(
    enriched_path: &OsString,
    config_path: &Path,
) -> Result<Command, String> {
    let override_node = env_existing_file(MESHAGENT_NODE_BIN_ENV);
    let override_cli = env_existing_file(MESHAGENT_PLAYWRIGHT_MCP_CLI_ENV);
    build_playwright_command_with_overrides(
        enriched_path,
        config_path,
        override_node.as_deref(),
        override_cli.as_deref(),
    )
}

fn build_playwright_command_with_overrides(
    enriched_path: &OsString,
    config_path: &Path,
    override_node: Option<&Path>,
    override_cli: Option<&Path>,
) -> Result<Command, String> {
    if let Some(cli_js) = override_cli {
        if let Some(node_bin) = override_node {
            let mut cmd = Command::new(node_bin);
            cmd.env("ELECTRON_RUN_AS_NODE", "1")
                .arg(cli_js)
                .arg("--config")
                .arg(config_path);
            return Ok(cmd);
        }
        let node = mesh_execution::find_binary_in_path("node", enriched_path)
            .ok_or_else(|| "未找到 Node.js 可执行文件以运行内置 @playwright/mcp".to_owned())?;
        let mut cmd = Command::new(node);
        cmd.arg(cli_js).arg("--config").arg(config_path);
        return Ok(cmd);
    }
    if let Some(cli_js) = find_cached_playwright_cli() {
        if let Some(node_bin) = override_node {
            let mut cmd = Command::new(node_bin);
            cmd.env("ELECTRON_RUN_AS_NODE", "1")
                .arg(cli_js)
                .arg("--config")
                .arg(config_path);
            return Ok(cmd);
        }
        if let Some(node) = mesh_execution::find_binary_in_path("node", enriched_path) {
            let mut cmd = Command::new(node);
            cmd.arg(cli_js).arg("--config").arg(config_path);
            return Ok(cmd);
        }
    }
    let npx = mesh_execution::find_binary_in_path("npx", enriched_path)
        .ok_or_else(|| "未找到 npx（请安装 Node.js 以启用默认浏览器 MCP）".to_owned())?;
    let package = format!("@playwright/mcp@{PLAYWRIGHT_MCP_VERSION}");
    let mut cmd = Command::new(npx);
    cmd.args(["-y", &package, "--config"]).arg(config_path);
    Ok(cmd)
}

fn find_cached_playwright_cli() -> Option<PathBuf> {
    let home = crate::util::home_dir()?;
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
    const MAX_PKG_JSON_BYTES: usize = 64 * 1024;
    let Ok(file) = open_regular_readonly(&pkg_dir.join("package.json")) else {
        return false;
    };
    let mut buf = Vec::new();
    if file
        .take(MAX_PKG_JSON_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .is_err()
        || buf.len() > MAX_PKG_JSON_BYTES
    {
        return false;
    }
    serde_json::from_slice::<serde_json::Value>(&buf)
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

fn validate_token_str(raw: &str, err_msg: &str) -> Result<String, String> {
    let token = raw.trim();
    if token.is_empty()
        || token
            .bytes()
            .any(|b| b <= 0x20 || b == b'/' || b == b'?' || b == b'#' || b == 0x7f)
    {
        return Err(err_msg.to_owned());
    }
    Ok(token.to_owned())
}

fn read_token_from_file(path: &Path) -> Result<String, String> {
    const MAX_TOKEN_FILE_BYTES: usize = 4096;
    let file = open_regular_readonly(path)
        .map_err(|err| format!("浏览器令牌文件无效或无法打开: {err}"))?;
    let mut buf = Vec::new();
    file.take(MAX_TOKEN_FILE_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|err| format!("读取令牌文件失败: {err}"))?;
    if buf.len() > MAX_TOKEN_FILE_BYTES {
        return Err("浏览器令牌文件内容过长".into());
    }
    let raw = String::from_utf8(buf).map_err(|_| "浏览器令牌文件内容无效".to_owned())?;
    validate_token_str(&raw, "浏览器令牌文件内容无效")
}

fn read_token_from_env() -> Result<String, String> {
    let file = std::env::var(BROWSER_TOKEN_FILE_ENV)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "缺少浏览器 CDP 令牌文件（需通过 MESH_BROWSER_CDP_TOKEN_FILE 传递）".to_owned()
        })?;
    read_token_from_file(Path::new(&file))
}

fn resolve_cdp_endpoint_with_token(cdp_endpoint: &str, token: &str) -> Result<String, String> {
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
    if !uri.path().trim_matches('/').is_empty() || uri.query().is_some() || endpoint.contains('#') {
        return Err("CDP 代理地址不得在 URL 命令行中携带路径令牌或片段".into());
    }
    let clean = validate_token_str(token, "浏览器令牌文件内容无效")?;
    Ok(format!("http://{authority}/{clean}"))
}

fn read_owner_id_from_env() -> Result<String, String> {
    std::env::var(BROWSER_OWNER_ID_ENV)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "缺少浏览器会话归属标识（需通过 MESH_BROWSER_OWNER_ID 传递）".to_owned())
}

fn resolve_cdp_endpoint(cdp_endpoint: &str) -> Result<String, String> {
    let token = read_token_from_env()?;
    resolve_cdp_endpoint_with_token(cdp_endpoint, &token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playwright_config_isolates_owner_output_and_disables_unrestricted_file_access() {
        let dir = std::env::temp_dir().join(format!("mesh-bmcp-out-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let out_a = owner_download_subdir(&dir, "sess-a").expect("owner a");
        let out_b = owner_download_subdir(&dir, "sess-b").expect("owner b");
        assert_ne!(out_a, out_b);

        let cfg = build_playwright_config_json("http://127.0.0.1:41234/tok", &out_a);
        assert_eq!(cfg["browser"]["cdpEndpoint"], "http://127.0.0.1:41234/tok");
        assert_eq!(
            cfg["outputDir"].as_str(),
            Some(strip_verbatim_prefix(&out_a.to_string_lossy()).as_str())
        );
        assert_ne!(
            cfg.get("allowUnrestrictedFileAccess")
                .and_then(serde_json::Value::as_bool),
            Some(true),
            "绝不能开启 allowUnrestrictedFileAccess"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn requires_loopback_cdp_endpoint_without_cli_token() {
        for invalid in [
            "http://localhost:0",
            "http://localhost:65536",
            "http://user@localhost:42",
            "https://localhost:42",
            "http://127.0.0.1:41234/tok",
            "http://192.168.1.2:9222",
            "",
            "   ",
        ] {
            assert!(
                resolve_cdp_endpoint_with_token(invalid, "tok").is_err(),
                "{invalid}"
            );
        }
        assert!(resolve_cdp_endpoint_with_token("http://127.0.0.1:41234", "bad/tok").is_err());
        assert_eq!(
            resolve_cdp_endpoint_with_token("http://127.0.0.1:41234", "tok").ok(),
            Some("http://127.0.0.1:41234/tok".to_owned())
        );

        let dir = std::env::temp_dir().join(format!("mesh-bmcp-tok-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let tok_file = dir.join("browser.tok");
        std::fs::write(&tok_file, "secret-token\n").expect("write");
        assert_eq!(
            read_token_from_file(&tok_file).ok(),
            Some("secret-token".to_owned())
        );
        #[cfg(unix)]
        {
            let link = dir.join("link.tok");
            std::os::unix::fs::symlink(&tok_file, &link).expect("symlink");
            assert!(read_token_from_file(&link).is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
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
            let evil_pkg = dir.join("evil-package.json");
            std::fs::write(
                &evil_pkg,
                format!(r#"{{"version":"{PLAYWRIGHT_MCP_VERSION}"}}"#),
            )
            .expect("write evil pkg");
            let pkg_path = pkg_dir.join("package.json");
            std::fs::remove_file(&pkg_path).expect("rm pkg");
            std::os::unix::fs::symlink(&evil_pkg, &pkg_path).expect("symlink pkg");
            assert_eq!(find_cached_playwright_cli_in(&dir), None);
            std::fs::remove_file(&pkg_path).expect("rm pkg link");
            std::fs::write(
                &pkg_path,
                format!(r#"{{"version":"{PLAYWRIGHT_MCP_VERSION}"}}"#),
            )
            .expect("restore pkg");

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

    #[test]
    fn endpoint_and_token_reject_fragments_and_query_delimiters() {
        assert!(resolve_cdp_endpoint_with_token("http://127.0.0.1:9222#frag", "tok").is_err());
        assert!(resolve_cdp_endpoint_with_token("http://127.0.0.1:9222", "tok?a=1").is_err());
        assert!(resolve_cdp_endpoint_with_token("http://127.0.0.1:9222", "tok#frag").is_err());
        assert_eq!(
            resolve_cdp_endpoint_with_token("http://127.0.0.1:9222", "good-tok").ok(),
            Some("http://127.0.0.1:9222/good-tok".to_owned())
        );
    }

    #[test]
    fn prefers_electron_node_and_bundled_playwright_cli_overrides() {
        let dir = std::env::temp_dir().join(format!("mesh-bmcp-ovr-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let node = dir.join("electron-bin");
        let cli = dir.join("cli.js");
        let cfg = dir.join("pw.json");
        std::fs::write(&node, "").expect("node");
        std::fs::write(&cli, "").expect("cli");
        std::fs::write(&cfg, "{}").expect("cfg");

        let cmd = build_playwright_command_with_overrides(
            &OsString::new(),
            &cfg,
            Some(&node),
            Some(&cli),
        )
        .expect("override cmd");
        let std_cmd = cmd.as_std();
        assert_eq!(std_cmd.get_program(), node.as_os_str());
        let args: Vec<&std::ffi::OsStr> = std_cmd.get_args().collect();
        assert_eq!(
            args,
            vec![
                cli.as_os_str(),
                std::ffi::OsStr::new("--config"),
                cfg.as_os_str()
            ]
        );
        let has_run_as_node = std_cmd
            .get_envs()
            .any(|(k, v)| k == "ELECTRON_RUN_AS_NODE" && v == Some(std::ffi::OsStr::new("1")));
        assert!(has_run_as_node);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
