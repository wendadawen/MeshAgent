//! `mesh-server` 可执行入口：解析参数、启动后台服务并响应 Ctrl-C 优雅退出。

use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use mesh_server::{DriverSet, ServerConfig, fs_util, logging, start_server_with_cancel};

const MAX_TOKEN_FILE_BYTES: u64 = 16 * 1024;
const SERVER_FLAGS: &[&str] = &[
    "--bind",
    "--data-dir",
    "--name",
    "--enable-mock",
    "--mock-only",
    "--help",
    "--version",
];
const BRIDGE_FLAGS: &[&str] = &["--addr", "--token-file", "--help"];
const BROWSER_MCP_FLAGS: &[&str] = &["--data-dir", "--cdp-endpoint", "--help"];

#[tokio::main]
async fn main() {
    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let first = raw_args.first().and_then(|s| s.to_str());
    if first == Some("mcp-bridge") {
        if let Err(err) = run_loopback_bridge_cli(&raw_args[1..], "总控", "mcp-bridge", true).await
        {
            eprintln!("mesh-server mcp-bridge 失败: {err}");
            std::process::exit(1);
        }
        return;
    }
    if first == Some("browser-mcp") {
        if let Err(err) = run_browser_mcp_cli(&raw_args[1..]).await {
            eprintln!("mesh-server browser-mcp 失败: {err}");
            std::process::exit(1);
        }
        return;
    }
    if first == Some("bg-mcp") {
        if let Err(err) = run_loopback_bridge_cli(&raw_args[1..], "后台任务", "bg-mcp", false).await
        {
            eprintln!("mesh-server bg-mcp 失败: {err}");
            std::process::exit(1);
        }
        return;
    }
    if matches!(first, Some("--help" | "-h")) && raw_args.len() == 1 {
        print_server_help();
        return;
    }
    if matches!(first, Some("--version" | "-V")) && raw_args.len() == 1 {
        println!("{}", mesh_server::server_version());
        return;
    }

    let config = match parse_config_os(&raw_args, std::env::var_os("MESHAGENT_HOME").as_deref()) {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return,
        Err(err) => {
            eprintln!("{err}，请运行 mesh-server --help");
            std::process::exit(2);
        }
    };
    // 先仅挂 stderr 日志，待 `start_server` 成功抢占数据目录独占锁后再挂载 `server.log`，
    // 防止双实例启动失败时踩坏在运 Hub 的日志文件与轮转备份。
    logging::init_stderr_logging();

    // 在启动服务前先注册 SIGINT/SIGTERM 处理器并透传取消通道，确保启动期被终止时完整执行异步回滚。
    let mut shutdown_sig = register_shutdown_signal();
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let sig_task = tokio::spawn(async move {
        shutdown_sig.wait().await;
        let _ = cancel_tx.send(true);
    });
    let handle = match start_server_with_cancel(config, Some(cancel_rx.clone())).await {
        Ok(Some(handle)) => handle,
        Ok(None) => {
            tracing::info!("启动期间收到退出信号，已完成异步回滚并退出");
            return;
        }
        Err(err) => {
            tracing::error!("MeshAgent 后台服务启动失败: {err}");
            std::process::exit(1);
        }
    };
    tracing::info!(
        ws_url = %handle.ws_url,
        node_id = %handle.info.node_id,
        "MeshAgent 后台服务已启动"
    );
    let mut runtime_cancel = cancel_rx;
    tokio::select! {
        res = runtime_cancel.wait_for(|v| *v) => {
            if res.is_ok() {
                tracing::info!("收到退出信号");
            }
        }
        _ = handle.stop_requested() => tracing::info!("已配对 Link 请求停止 Hub"),
    }
    sig_task.abort();
    tracing::info!("正在优雅关闭后台服务与活跃会话进程");
    handle.shutdown_async().await;
}

fn os_to_utf8(arg: &OsStr) -> Result<&str, String> {
    arg.to_str()
        .ok_or_else(|| "命令行参数包含无效的 UTF-8 编码".to_owned())
}

fn required_value_str<'a>(
    flag: &str,
    args: &mut impl Iterator<Item = &'a OsString>,
    known_flags: &[&str],
) -> Result<&'a str, String> {
    let raw = args.next().ok_or_else(|| format!("{flag} 缺少参数值"))?;
    let val = os_to_utf8(raw)?;
    if val.trim().is_empty() || known_flags.contains(&val) {
        return Err(format!("{flag} 缺少参数值"));
    }
    Ok(val)
}

fn print_server_help() {
    println!(
        "用法：mesh-server [--bind 地址] [--data-dir 目录] [--name 名称] [--enable-mock | --mock-only] [--version] [--help]"
    );
    println!("子命令：mcp-bridge、browser-mcp、bg-mcp");
}

fn required_value_path<'a>(
    flag: &str,
    args: &mut impl Iterator<Item = &'a OsString>,
    known_flags: &[&str],
) -> Result<PathBuf, String> {
    let raw = args.next().ok_or_else(|| format!("{flag} 缺少参数值"))?;
    if raw.is_empty() {
        return Err(format!("{flag} 缺少参数值"));
    }
    if let Some(val) = raw.to_str() {
        let trimmed = val.trim();
        if trimmed.is_empty() || known_flags.contains(&trimmed) {
            return Err(format!("{flag} 缺少参数值"));
        }
        return Ok(PathBuf::from(trimmed));
    }
    Ok(PathBuf::from(raw))
}

fn validate_bind_addr(addr: &str) -> Result<String, String> {
    let trimmed = addr.trim();
    if trimmed.parse::<SocketAddr>().is_ok() {
        return Ok(trimmed.to_owned());
    }
    if let Some((host, port_str)) = trimmed.rsplit_once(':')
        && host.eq_ignore_ascii_case("localhost")
        && !port_str.is_empty()
        && port_str.bytes().all(|b| b.is_ascii_digit())
        && port_str.parse::<u16>().is_ok()
    {
        return Ok(trimmed.to_owned());
    }
    Err(format!(
        "无效监听地址：{addr}（期望 IP:端口 或 localhost:端口）"
    ))
}

#[cfg(test)]
fn parse_config(raw_args: &[String]) -> Result<ServerConfig, String> {
    let os_args: Vec<OsString> = raw_args.iter().map(OsString::from).collect();
    parse_config_os(&os_args, std::env::var_os("MESHAGENT_HOME").as_deref())?
        .ok_or_else(|| "已打印帮助或版本信息".to_owned())
}

fn parse_config_os(
    raw_args: &[OsString],
    env_home: Option<&OsStr>,
) -> Result<Option<ServerConfig>, String> {
    let mut bind_addr = "0.0.0.0:39771".to_owned();
    let mut data_dir: Option<PathBuf> = None;
    let mut node_name = None;
    let mut drivers = DriverSet::Native;

    let mut args = raw_args.iter();
    while let Some(raw) = args.next() {
        let arg = os_to_utf8(raw)?;
        match arg {
            "--help" | "-h" => {
                print_server_help();
                return Ok(None);
            }
            "--version" | "-V" => {
                println!("{}", mesh_server::server_version());
                return Ok(None);
            }
            "--bind" => {
                bind_addr = validate_bind_addr(required_value_str(arg, &mut args, SERVER_FLAGS)?)?
            }
            "--data-dir" => {
                if data_dir.is_some() {
                    return Err("--data-dir 参数重复指定".into());
                }
                data_dir = Some(required_value_path(arg, &mut args, SERVER_FLAGS)?);
            }
            "--name" => {
                node_name = Some(ServerConfig::normalize_node_name(required_value_str(
                    arg,
                    &mut args,
                    SERVER_FLAGS,
                )?)?)
            }
            "--enable-mock" => drivers = DriverSet::NativeAndMock,
            "--mock-only" => drivers = DriverSet::MockOnly,
            _ => return Err(format!("未知参数：{arg}")),
        }
    }

    let data_dir = match data_dir {
        Some(dir) => dir,
        None => resolve_default_data_dir(env_home)?,
    };

    Ok(Some(ServerConfig {
        bind_addr,
        data_dir,
        node_name: node_name.unwrap_or_else(default_node_name),
        drivers,
    }))
}

/// 解析默认本机数据目录（`$MESHAGENT_HOME` 去首尾空白或用户目录下的 `.meshagent/v4`）。
/// 若 `MESHAGENT_HOME` 含非法 UTF-8 字节则显式报错，绝不静默切换回主目录。
fn resolve_default_data_dir(env_home: Option<&OsStr>) -> Result<PathBuf, String> {
    if let Some(raw) = env_home {
        let text = raw
            .to_str()
            .ok_or_else(|| "环境变量 MESHAGENT_HOME 包含无效的 UTF-8 编码".to_owned())?;
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    if let Some(home) = mesh_server::util::home_dir() {
        return Ok(home.join(mesh_protocol::DEFAULT_HUB_SUBDIR));
    }
    Ok(PathBuf::from(mesh_protocol::DEFAULT_HUB_SUBDIR))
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

/// 在启动前同步注册 `SIGINT` 与 Unix `SIGTERM` 处理器，避免启动窗口丢失终止信号。
struct ShutdownSignal {
    #[cfg(unix)]
    sigint: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    sigterm: Option<tokio::signal::unix::Signal>,
}

fn register_shutdown_signal() -> ShutdownSignal {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        ShutdownSignal {
            sigint: signal(SignalKind::interrupt()).ok(),
            sigterm: signal(SignalKind::terminate()).ok(),
        }
    }
    #[cfg(not(unix))]
    ShutdownSignal {}
}

impl ShutdownSignal {
    async fn wait(&mut self) {
        #[cfg(unix)]
        {
            match (self.sigint.as_mut(), self.sigterm.as_mut()) {
                (Some(sigint), Some(sigterm)) => {
                    tokio::select! {
                        _ = sigint.recv() => {}
                        _ = sigterm.recv() => {}
                    }
                    return;
                }
                (None, Some(sigterm)) => {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = sigterm.recv() => {}
                    }
                    return;
                }
                (Some(sigint), None) => {
                    let _ = sigint.recv().await;
                    return;
                }
                (None, None) => {}
            }
        }
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn read_token_file(path: &Path, label: &str) -> Result<String, String> {
    // 复用 `fs_util::open_regular_readonly` 单一真源（含 O_NOFOLLOW | O_NONBLOCK、nlink<=1、dev/ino 一致性）。
    let file = fs_util::open_regular_readonly(path)
        .map_err(|err| format!("打开{label}令牌文件失败: {err}"))?;
    let opened_meta = file
        .metadata()
        .map_err(|err| format!("校验{label}令牌文件句柄失败: {err}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if opened_meta.permissions().mode() & 0o077 != 0 {
            return Err(format!("{label}令牌文件权限过宽，必须仅属主可访问（0600）"));
        }
    }
    if opened_meta.len() > MAX_TOKEN_FILE_BYTES {
        return Err(format!(
            "{label}令牌文件过大（超过 {MAX_TOKEN_FILE_BYTES} 字节）"
        ));
    }
    let mut buf = Vec::with_capacity(opened_meta.len().min(MAX_TOKEN_FILE_BYTES) as usize);
    file.take(MAX_TOKEN_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|err| format!("读取{label}令牌文件失败: {err}"))?;
    if buf.len() as u64 > MAX_TOKEN_FILE_BYTES {
        return Err(format!(
            "{label}令牌文件过大（超过 {MAX_TOKEN_FILE_BYTES} 字节）"
        ));
    }
    let content =
        String::from_utf8(buf).map_err(|_| format!("{label}令牌文件包含无效的 UTF-8 编码"))?;
    let token = content.trim().to_owned();
    if token.is_empty() {
        return Err(format!("{label}令牌文件内容为空"));
    }
    Ok(token)
}

async fn run_loopback_bridge_cli(
    raw: &[OsString],
    label: &str,
    subcmd: &str,
    is_team: bool,
) -> Result<(), String> {
    let mut addr: Option<&str> = None;
    let mut token_file: Option<PathBuf> = None;
    let mut args = raw.iter();
    while let Some(raw_flag) = args.next() {
        let flag = os_to_utf8(raw_flag)?;
        match flag {
            "--help" | "-h" => {
                println!("用法：mesh-server {subcmd} --addr <地址> --token-file <令牌文件>");
                return Ok(());
            }
            "--addr" => addr = Some(required_value_str(flag, &mut args, BRIDGE_FLAGS)?),
            "--token-file" => {
                token_file = Some(required_value_path(flag, &mut args, BRIDGE_FLAGS)?)
            }
            _ => return Err(format!("未知参数：{flag}")),
        }
    }
    let (Some(addr), Some(token_file)) = (addr, token_file) else {
        return Err("缺少 --addr 或 --token-file 凭据".into());
    };
    let label_owned = label.to_owned();
    let token = tokio::task::spawn_blocking(move || read_token_file(&token_file, &label_owned))
        .await
        .map_err(|err| format!("读取{label}令牌文件任务异常: {err}"))??;
    if is_team {
        mesh_server::run_mcp_bridge(addr, &token).await
    } else {
        mesh_server::run_bg_mcp(addr, &token).await
    }
}

async fn run_browser_mcp_cli(raw: &[OsString]) -> Result<(), String> {
    let mut data_dir: Option<PathBuf> = None;
    let mut cdp_endpoint: Option<&str> = None;
    let mut args = raw.iter();
    while let Some(raw_flag) = args.next() {
        let flag = os_to_utf8(raw_flag)?;
        match flag {
            "--help" | "-h" => {
                println!(
                    "用法：mesh-server browser-mcp [--data-dir <目录>] --cdp-endpoint <CDP 地址>"
                );
                return Ok(());
            }
            "--data-dir" => {
                data_dir = Some(required_value_path(flag, &mut args, BROWSER_MCP_FLAGS)?)
            }
            "--cdp-endpoint" => {
                cdp_endpoint = Some(required_value_str(flag, &mut args, BROWSER_MCP_FLAGS)?)
            }
            _ => return Err(format!("未知参数：{flag}")),
        }
    }
    let Some(cdp_endpoint) = cdp_endpoint else {
        return Err("缺少必填参数 --cdp-endpoint".into());
    };
    let data_dir = match data_dir {
        Some(dir) => dir,
        None => resolve_default_data_dir(std::env::var_os("MESHAGENT_HOME").as_deref())?,
    };
    mesh_server::run_browser_mcp(&data_dir, cdp_endpoint).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_unknown_bridge_flags_and_invalid_values() {
        let unknown = [OsString::from("--unknown")];
        assert!(
            run_loopback_bridge_cli(&unknown, "测试", "bg-mcp", false)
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
        let args = ["--mock-only", "--name", "测试", "--data-dir", "."].map(OsString::from);
        let isolated = parse_config_os(&args, None).unwrap().unwrap();
        assert_eq!(isolated.drivers, DriverSet::MockOnly);
    }

    #[tokio::test]
    async fn subcommand_help_and_dash_node_names_work() {
        assert!(
            run_loopback_bridge_cli(&[OsString::from("--help")], "测试", "bg-mcp", false)
                .await
                .is_ok()
        );
        assert!(
            run_loopback_bridge_cli(&[OsString::from("-h")], "总控", "mcp-bridge", true)
                .await
                .is_ok()
        );
        assert!(
            run_browser_mcp_cli(&[OsString::from("--help")])
                .await
                .is_ok()
        );

        for name in ["-h", "--foo"] {
            let cfg = parse_config(&["--name".into(), name.into()]).unwrap();
            assert_eq!(cfg.node_name, name);
        }
        for (arg, expected) in [
            ("--mock-only", DriverSet::MockOnly),
            ("--enable-mock", DriverSet::NativeAndMock),
        ] {
            let args = [arg, "--data-dir", "test", "--name", "test"].map(OsString::from);
            let cfg = parse_config_os(&args, None).unwrap().unwrap();
            assert_eq!(cfg.drivers, expected);
        }
        assert!(parse_config(&["--bind".into(), "not-a-valid-addr".into()]).is_err());
        assert!(parse_config(&["--bind".into(), "127.0.0.1:99999".into()]).is_err());
        assert!(parse_config(&["--bind".into(), "localhost:+0".into()]).is_err());
        assert!(parse_config(&["--bind".into(), "localhost:0".into()]).is_ok());
        assert!(parse_config(&["--bind".into(), "[::1]:0".into()]).is_ok());
        assert_eq!(
            parse_config(&["--data-dir".into(), "  /tmp/mesh-trimmed  ".into()])
                .unwrap()
                .data_dir,
            PathBuf::from("/tmp/mesh-trimmed")
        );
        assert!(
            parse_config(&[
                "--data-dir".into(),
                "/tmp/a".into(),
                "--data-dir".into(),
                "/tmp/b".into()
            ])
            .is_err()
        );
        let multi_help = parse_config_os(
            &[
                OsString::from("--bind"),
                OsString::from("127.0.0.1:0"),
                OsString::from("--help"),
            ],
            None,
        )
        .unwrap();
        assert!(multi_help.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn handles_non_utf8_args_and_meshagent_home_safely() {
        use std::os::unix::ffi::OsStringExt as _;

        let bad_utf8 = OsString::from_vec(vec![0xff, 0xfe]);
        assert!(parse_config_os(std::slice::from_ref(&bad_utf8), None).is_err());
        assert!(parse_config_os(&[], Some(bad_utf8.as_os_str())).is_err());

        // 显式 --data-dir 覆盖时，非 UTF-8 环境变量不阻断启动
        let explicit = parse_config_os(
            &[
                OsString::from("--data-dir"),
                OsString::from("/tmp/explicit"),
            ],
            Some(bad_utf8.as_os_str()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(explicit.data_dir, PathBuf::from("/tmp/explicit"));

        // 首尾空格 MESHAGENT_HOME 必须 trim，防止在 CWD 下创建相对目录
        let padded = OsString::from("  /tmp/mesh-trimmed-home  ");
        let cfg = parse_config_os(&[], Some(padded.as_os_str()))
            .unwrap()
            .unwrap();
        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/mesh-trimmed-home"));
    }

    #[cfg(unix)]
    #[test]
    fn read_token_file_blocks_symlink_fifo_and_oversized_file() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("mesh-tok-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let real = dir.join("real.tok");
        std::fs::write(&real, "  secret-token-123 \n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_token_file(&real, "测试").is_err(), "0644 权限必须被拒");

        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_token_file(&real, "测试").unwrap(), "secret-token-123");

        let hard = dir.join("hard.tok");
        std::fs::hard_link(&real, &hard).unwrap();
        assert!(read_token_file(&hard, "测试").is_err(), "硬链接必须被拒");
        assert!(read_token_file(&real, "测试").is_err(), "nlink>1 必须被拒");
        std::fs::remove_file(&hard).unwrap();

        let link = dir.join("link.tok");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read_token_file(&link, "测试").is_err());

        let big = dir.join("big.tok");
        std::fs::write(&big, vec![b'a'; (MAX_TOKEN_FILE_BYTES + 1) as usize]).unwrap();
        std::fs::set_permissions(&big, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_token_file(&big, "测试").is_err());

        let fifo = dir.join("pipe.tok");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(read_token_file(&fifo, "测试").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
