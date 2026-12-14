//! `mesh-server` 可执行入口：解析参数、启动后台服务并响应 Ctrl-C 优雅退出。

use std::path::PathBuf;

use mesh_server::{DriverSet, ServerConfig, logging, start_server};

#[tokio::main]
async fn main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.first().map(String::as_str) == Some("mcp-bridge") {
        if let Err(err) = run_loopback_bridge_cli(&raw_args[1..], "总控", true).await {
            eprintln!("mesh-server mcp-bridge 失败: {err}");
            std::process::exit(1);
        }
        return;
    }
    if raw_args.first().map(String::as_str) == Some("browser-mcp") {
        if let Err(err) = run_browser_mcp_cli(&raw_args[1..]).await {
            eprintln!("mesh-server browser-mcp 失败: {err}");
            std::process::exit(1);
        }
        return;
    }
    if raw_args.first().map(String::as_str) == Some("bg-mcp") {
        if let Err(err) = run_loopback_bridge_cli(&raw_args[1..], "后台任务", false).await {
            eprintln!("mesh-server bg-mcp 失败: {err}");
            std::process::exit(1);
        }
        return;
    }
    if matches!(raw_args.as_slice(), [flag] if flag == "--help" || flag == "-h") {
        println!("用法：mesh-server [--bind 地址] [--data-dir 目录] [--name 名称] [--enable-mock]");
        println!("子命令：mcp-bridge、browser-mcp、bg-mcp");
        return;
    }

    let config = parse_config(&raw_args).unwrap_or_else(|err| {
        eprintln!("{err}，请运行 mesh-server --help");
        std::process::exit(2);
    });
    logging::init_server_logging(&config.data_dir);

    match start_server(config).await {
        Ok(handle) => {
            tracing::info!(
                ws_url = %handle.ws_url,
                node_id = %handle.info.node_id,
                "MeshAgent 后台服务已启动"
            );
            tokio::select! {
                _ = wait_shutdown_signal() => tracing::info!("收到退出信号"),
                _ = handle.stop_requested() => tracing::info!("已配对 Link 请求停止 Hub"),
            }
            tracing::info!("正在优雅关闭后台服务与活跃会话进程");
            handle.shutdown_async().await;
        }
        Err(err) => {
            tracing::error!("MeshAgent 后台服务启动失败: {err}");
            std::process::exit(1);
        }
    }
}

fn required_value<'a>(
    flag: &str,
    args: &mut impl Iterator<Item = &'a str>,
) -> Result<&'a str, String> {
    args.next()
        .filter(|v| !v.trim().is_empty() && !v.starts_with("--") && *v != "-h")
        .ok_or_else(|| format!("{flag} 缺少参数值"))
}

fn parse_config(raw_args: &[String]) -> Result<ServerConfig, String> {
    let mut bind_addr = "0.0.0.0:39771".to_owned();
    let mut data_dir = default_data_dir();
    let mut node_name = None;
    let mut drivers = DriverSet::Native;

    let mut args = raw_args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--bind" => bind_addr = required_value(arg, &mut args)?.to_owned(),
            "--data-dir" => data_dir = PathBuf::from(required_value(arg, &mut args)?),
            "--name" => {
                node_name = Some(ServerConfig::normalize_node_name(required_value(
                    arg, &mut args,
                )?)?)
            }
            "--enable-mock" => {
                drivers = DriverSet::NativeAndMock;
            }
            _ => return Err(format!("未知参数：{arg}")),
        }
    }

    Ok(ServerConfig {
        bind_addr,
        data_dir,
        node_name: node_name.unwrap_or_else(default_node_name),
        drivers,
    })
}

/// 获取默认本机数据目录（`$MESHAGENT_HOME` 或用户目录下的 `.meshagent/v4`）。
fn default_data_dir() -> PathBuf {
    if let Ok(home) = std::env::var("MESHAGENT_HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home);
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(mesh_protocol::DEFAULT_HUB_SUBDIR);
    }
    if let Ok(home) = std::env::var("USERPROFILE")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(mesh_protocol::DEFAULT_HUB_SUBDIR);
    }
    PathBuf::from(mesh_protocol::DEFAULT_HUB_SUBDIR)
}

/// 默认 Hub 名称：本机电脑名（macOS 即「关于本机」里的名称），取不到时用「MeshAgent Hub」。
fn default_node_name() -> String {
    computer_name()
        .and_then(|name| ServerConfig::normalize_node_name(&name).ok())
        .unwrap_or_else(|| "MeshAgent Hub".to_owned())
}

/// GUI 拉起的进程没有 `HOSTNAME` 环境变量，macOS 需向系统查询电脑名。
#[cfg(target_os = "macos")]
fn computer_name() -> Option<String> {
    let out = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(windows)]
fn computer_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

#[cfg(all(unix, not(target_os = "macos")))]
fn computer_name() -> Option<String> {
    std::fs::read_to_string("/etc/hostname").ok()
}

/// 同时监听 `SIGINT`（Ctrl-C）与 Unix `SIGTERM`（桌面端停止按钮），保证优雅退场与清理发现文件。
async fn wait_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn run_loopback_bridge_cli(raw: &[String], label: &str, is_team: bool) -> Result<(), String> {
    let (mut addr, mut token_file) = ("", "");
    let mut args = raw.iter().map(String::as_str);
    while let Some(flag) = args.next() {
        match flag {
            "--addr" => addr = required_value(flag, &mut args)?,
            "--token-file" => token_file = required_value(flag, &mut args)?,
            _ => return Err(format!("未知参数：{flag}")),
        }
    }
    if addr.is_empty() || token_file.is_empty() {
        return Err("缺少 --addr 或 --token-file 凭据".into());
    }
    let token = tokio::fs::read_to_string(token_file)
        .await
        .map_err(|err| format!("读取{label}令牌文件失败: {err}"))?
        .trim()
        .to_owned();
    if token.is_empty() {
        return Err(format!("{label}令牌文件内容为空"));
    }
    if is_team {
        mesh_server::run_mcp_bridge(addr, &token).await
    } else {
        mesh_server::run_bg_mcp(addr, &token).await
    }
}

async fn run_browser_mcp_cli(raw: &[String]) -> Result<(), String> {
    let mut data_dir = default_data_dir();
    let mut cdp_endpoint = "";
    let mut args = raw.iter().map(String::as_str);
    while let Some(flag) = args.next() {
        match flag {
            "--data-dir" => data_dir = PathBuf::from(required_value(flag, &mut args)?),
            "--cdp-endpoint" => cdp_endpoint = required_value(flag, &mut args)?,
            _ => return Err(format!("未知参数：{flag}")),
        }
    }
    if cdp_endpoint.trim().is_empty() {
        return Err("缺少必填参数 --cdp-endpoint".into());
    }
    mesh_server::run_browser_mcp(&data_dir, cdp_endpoint).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_unknown_bridge_flags_and_invalid_values() {
        let unknown = ["--unknown".to_owned()];
        assert!(
            run_loopback_bridge_cli(&unknown, "测试", false)
                .await
                .unwrap_err()
                .contains("未知")
        );
        assert!(
            run_browser_mcp_cli(&unknown)
                .await
                .unwrap_err()
                .contains("未知")
        );
        for bad in ["  ", "--bind", &"名".repeat(33)] {
            assert!(parse_config(&["--name".into(), bad.into()]).is_err());
        }
        let cfg = parse_config(&["--name".into(), " 测试 ".into()]).unwrap();
        assert_eq!(cfg.node_name, "测试");
    }
}
