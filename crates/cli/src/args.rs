//! `mesh` 命令行参数解析（仅标准库，无第三方解析器）。

use std::path::PathBuf;

use mesh_protocol::{DeviceLevel, ProviderKind};

/// 全局参数与子命令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CliArgs {
    pub url: Option<String>,
    pub token: Option<String>,
    pub data_dir: Option<PathBuf>,
    pub json: bool,
    pub command: CliCommand,
}

/// 子命令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CliCommand {
    Help,
    Status,
    Pair {
        level: DeviceLevel,
    },
    Devices,
    Revoke {
        device_id: String,
    },
    Sessions {
        include_archived: bool,
        query: Option<String>,
    },
    New {
        provider: ProviderKind,
        model: Option<String>,
        cwd: Option<String>,
        title: Option<String>,
        ask: bool,
    },
    Send {
        session_id: String,
        message: String,
        steer: bool,
    },
    ResumeCmd {
        session_id: String,
    },
}

impl CliArgs {
    fn help() -> Self {
        Self {
            url: None,
            token: None,
            data_dir: None,
            json: false,
            command: CliCommand::Help,
        }
    }
}

/// 解析 `argv`（不含程序名）。
pub(crate) fn parse_args(args: &[String]) -> Result<CliArgs, String> {
    if args.is_empty() || args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return Ok(CliArgs::help());
    }
    let mut url = None;
    let mut token = None;
    let mut data_dir = None;
    let mut json = false;
    let mut rest = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        index += 1;
        match arg.as_str() {
            "--url" => url = Some(require_value(args, &mut index, "--url")?),
            "--token" => token = Some(require_value(args, &mut index, "--token")?),
            "--data-dir" => {
                data_dir = Some(PathBuf::from(require_value(
                    args,
                    &mut index,
                    "--data-dir",
                )?));
            }
            "--json" => json = true,
            "--" => {
                rest.extend(args[index..].iter().cloned());
                break;
            }
            _ => rest.push(arg.clone()),
        }
    }
    Ok(CliArgs {
        url,
        token,
        data_dir,
        json,
        command: parse_command(&rest)?,
    })
}

/// 打印简洁中文帮助。
pub(crate) fn print_help() {
    println!(
        "\
mesh — 本机 MeshAgent 命令行客户端

用法:
  mesh [全局参数] <命令> [参数]

全局参数:
  --url <地址>         后台 WebSocket 地址，默认读取数据目录中的 server.json
  --token <令牌>       访问令牌，默认读取数据目录中的 local.token
  --data-dir <目录>    数据目录，默认 $MESHAGENT_HOME 或 ~/.meshagent
  --json               以 JSON 输出

命令:
  status               查看节点信息与各 Agent 厂商可用状态、模型清单
  pair [--level read|write|admin]
                       生成一次性配对码（默认 write）
  devices              列出已配对设备
  revoke <设备ID>      撤销已配对设备
  sessions [--all] [--query <关键词>]
                       列出当前会话，--all 包含已归档
  new [--provider cursor|codex|claude|agy|mock] [--model <模型>] [--cwd <目录>] [--title <标题>] [--ask]
                       新建会话并打印会话 ID
  send <会话ID> <消息...> [--steer]
                       发送消息并流式打印，直到本轮结束
  resume-cmd <会话ID>  打印本机终端续聊命令
  help                 显示本帮助"
    );
}

fn parse_command(args: &[String]) -> Result<CliCommand, String> {
    let Some(name) = args.first() else {
        return Ok(CliCommand::Help);
    };
    match name.as_str() {
        "help" => {
            ensure_no_extra(&args[1..])?;
            Ok(CliCommand::Help)
        }
        "status" => {
            ensure_no_extra(&args[1..])?;
            Ok(CliCommand::Status)
        }
        "devices" => {
            ensure_no_extra(&args[1..])?;
            Ok(CliCommand::Devices)
        }
        "pair" => parse_pair(&args[1..]),
        "revoke" => {
            let device_id = single_value(&args[1..], "revoke <设备ID>")?;
            Ok(CliCommand::Revoke { device_id })
        }
        "sessions" => parse_sessions(&args[1..]),
        "new" => parse_new(&args[1..]),
        "send" => parse_send(&args[1..]),
        "resume-cmd" => {
            let session_id = single_value(&args[1..], "resume-cmd <会话ID>")?;
            Ok(CliCommand::ResumeCmd { session_id })
        }
        other => Err(format!("未知命令: {other}，运行 mesh help 查看用法")),
    }
}

fn single_value(args: &[String], usage: &str) -> Result<String, String> {
    let mut id = None;
    for arg in args {
        if arg.starts_with('-') {
            return Err(format!("未知参数: {arg}"));
        }
        if id.is_some() {
            return Err(format!("用法: mesh {usage}"));
        }
        id = Some(arg.clone());
    }
    id.ok_or_else(|| format!("用法: mesh {usage}"))
}

fn parse_pair(args: &[String]) -> Result<CliCommand, String> {
    let mut level = DeviceLevel::Write;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        index += 1;
        match arg.as_str() {
            "--level" => {
                let value = require_value(args, &mut index, "--level")?;
                level = parse_level(&value)?;
            }
            other => return Err(format!("未知参数: {other}")),
        }
    }
    Ok(CliCommand::Pair { level })
}

fn parse_sessions(args: &[String]) -> Result<CliCommand, String> {
    let mut include_archived = false;
    let mut query = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        index += 1;
        match arg.as_str() {
            "--all" => include_archived = true,
            "--query" => query = Some(require_value(args, &mut index, "--query")?),
            other => return Err(format!("未知参数: {other}")),
        }
    }
    Ok(CliCommand::Sessions {
        include_archived,
        query,
    })
}

fn parse_new(args: &[String]) -> Result<CliCommand, String> {
    let mut provider = ProviderKind::Cursor;
    let mut model = None;
    let mut cwd = None;
    let mut title = None;
    let mut ask = false;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        index += 1;
        match arg.as_str() {
            "--provider" => {
                let value = require_value(args, &mut index, "--provider")?;
                provider = parse_provider(&value)?;
            }
            "--model" => model = Some(require_value(args, &mut index, "--model")?),
            "--cwd" => cwd = Some(require_value(args, &mut index, "--cwd")?),
            "--title" => title = Some(require_value(args, &mut index, "--title")?),
            "--ask" => ask = true,
            other => return Err(format!("未知参数: {other}")),
        }
    }
    Ok(CliCommand::New {
        provider,
        model,
        cwd,
        title,
        ask,
    })
}

fn parse_send(args: &[String]) -> Result<CliCommand, String> {
    let mut steer = false;
    let mut positional = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        index += 1;
        match arg.as_str() {
            "--steer" => steer = true,
            flag if flag.starts_with('-') => return Err(format!("未知参数: {flag}")),
            word => positional.push(word.to_owned()),
        }
    }
    let Some(session_id) = positional.first().cloned() else {
        return Err("用法: mesh send <会话ID> <消息...>".into());
    };
    let words = positional.get(1..).unwrap_or(&[]);
    if words.is_empty() {
        return Err("请提供要发送的消息".into());
    }
    Ok(CliCommand::Send {
        session_id,
        message: words.join(" "),
        steer,
    })
}

fn parse_level(value: &str) -> Result<DeviceLevel, String> {
    match value {
        "read" => Ok(DeviceLevel::Read),
        "write" => Ok(DeviceLevel::Write),
        "admin" => Ok(DeviceLevel::Admin),
        _ => Err("level 仅支持 read、write 或 admin".into()),
    }
}

fn parse_provider(value: &str) -> Result<ProviderKind, String> {
    match value.to_ascii_lowercase().as_str() {
        "cursor" => Ok(ProviderKind::Cursor),
        "codex" => Ok(ProviderKind::Codex),
        "claude" => Ok(ProviderKind::Claude),
        "agy" | "antigravity" => Ok(ProviderKind::Agy),
        "mock" => Ok(ProviderKind::Mock),
        _ => Err("provider 仅支持 cursor、codex、claude、agy 或 mock".into()),
    }
}

fn require_value(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    let Some(value) = args.get(*index) else {
        return Err(format!("{flag} 缺少参数值"));
    };
    if value.starts_with('-') {
        return Err(format!("{flag} 缺少参数值"));
    }
    *index += 1;
    Ok(value.clone())
}

fn ensure_no_extra(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        Ok(())
    } else {
        Err(format!("无法识别的参数: {}", args.join(" ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<CliArgs, String> {
        parse_args(
            &args
                .iter()
                .map(|item| (*item).to_owned())
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn parses_globals_and_status() -> Result<(), String> {
        let cli = parse(&[
            "--url",
            "ws://127.0.0.1:1",
            "status",
            "--json",
            "--token",
            "tok",
        ])?;
        assert!(cli.json);
        assert_eq!(cli.url.as_deref(), Some("ws://127.0.0.1:1"));
        assert_eq!(cli.token.as_deref(), Some("tok"));
        assert_eq!(cli.command, CliCommand::Status);
        assert!(matches!(parse(&[])?.command, CliCommand::Help));
        assert!(matches!(
            parse(&["--help", "status"])?.command,
            CliCommand::Help
        ));
        assert!(parse(&["status", "extra"]).is_err());
        assert!(parse(&["nope"]).is_err());
        Ok(())
    }

    #[test]
    fn parses_pair_devices_and_sessions() -> Result<(), String> {
        assert_eq!(
            parse(&["pair"])?.command,
            CliCommand::Pair {
                level: DeviceLevel::Write
            }
        );
        assert_eq!(
            parse(&["pair", "--level", "read"])?.command,
            CliCommand::Pair {
                level: DeviceLevel::Read
            }
        );
        assert_eq!(
            parse(&["pair", "--level", "admin"])?.command,
            CliCommand::Pair {
                level: DeviceLevel::Admin
            }
        );
        assert!(parse(&["pair", "--level", "root"]).is_err());
        assert_eq!(parse(&["devices"])?.command, CliCommand::Devices);
        assert_eq!(
            parse(&["revoke", "dev-1"])?.command,
            CliCommand::Revoke {
                device_id: "dev-1".into()
            }
        );
        assert!(parse(&["revoke"]).is_err());
        assert_eq!(
            parse(&["sessions", "--all", "--query", "周报"])?.command,
            CliCommand::Sessions {
                include_archived: true,
                query: Some("周报".into()),
            }
        );
        assert!(parse(&["sessions", "--query"]).is_err());
        Ok(())
    }

    #[test]
    fn parses_new_send_and_resume() -> Result<(), String> {
        assert_eq!(
            parse(&["new"])?.command,
            CliCommand::New {
                provider: ProviderKind::Cursor,
                model: None,
                cwd: None,
                title: None,
                ask: false,
            }
        );
        assert_eq!(
            parse(&[
                "--data-dir",
                "/tmp/mesh",
                "new",
                "--provider",
                "mock",
                "--model",
                "mock-pro",
                "--cwd",
                "/work",
                "--title",
                "标题",
                "--ask",
            ])?
            .command,
            CliCommand::New {
                provider: ProviderKind::Mock,
                model: Some("mock-pro".into()),
                cwd: Some("/work".into()),
                title: Some("标题".into()),
                ask: true,
            }
        );
        assert!(matches!(
            parse(&["new", "--provider", "codex"]),
            Ok(CliArgs {
                command: CliCommand::New {
                    provider: ProviderKind::Codex,
                    ..
                },
                ..
            })
        ));
        assert!(parse(&["new", "--provider", "unknown"]).is_err());
        assert_eq!(
            parse(&["send", "--steer", "sid", "你好", "世界"])?.command,
            CliCommand::Send {
                session_id: "sid".into(),
                message: "你好 世界".into(),
                steer: true,
            }
        );
        assert!(parse(&["send", "sid"]).is_err());
        assert_eq!(
            parse(&["resume-cmd", "sid"])?.command,
            CliCommand::ResumeCmd {
                session_id: "sid".into()
            }
        );
        let with_dir = parse(&["--data-dir", "/tmp/mesh", "status"])?;
        assert_eq!(with_dir.data_dir, Some(PathBuf::from("/tmp/mesh")));
        Ok(())
    }
}
