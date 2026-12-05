//! `mesh` 命令行客户端：发现本机后台、配对设备，并在终端里调试会话。

mod args;
mod discovery;
mod present;

use std::sync::Arc;
use std::time::Duration;

use mesh_connector::{ConnectionState, HostConfig, HostConnector, HostEvent, HostPool};
use mesh_protocol::{Command, Event, EventEnvelope, PermissionMode, Reply};
use mesh_transport::{LanTransport, Transport};
use tokio::sync::broadcast;

use args::{CliArgs, CliCommand, parse_args, print_help};
use discovery::connect_target_from_env;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli = match parse_args(&args) {
        Ok(cli) => cli,
        Err(err) => {
            eprintln!("错误: {err}");
            eprintln!("运行 `mesh help` 查看用法");
            std::process::exit(2);
        }
    };
    match execute(cli).await {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(err) => {
            eprintln!("错误: {err}");
            std::process::exit(1);
        }
    }
}

async fn execute(cli: CliArgs) -> Result<bool, String> {
    let CliArgs {
        url,
        token,
        data_dir,
        json,
        command,
    } = cli;
    if matches!(command, CliCommand::Help) {
        print_help();
        return Ok(true);
    }
    let target = connect_target_from_env(url, token, data_dir.as_deref())?;
    let (pool, mut events) =
        open_pool(&target.host_id, &target.name, &target.ws_url, &target.token).await?;
    let result = dispatch(&pool, &mut events, &target.host_id, json, command).await;
    let _ = pool.disconnect(&target.host_id).await;
    result
}

async fn dispatch(
    pool: &HostPool,
    events: &mut broadcast::Receiver<HostEvent>,
    host_id: &str,
    json: bool,
    command: CliCommand,
) -> Result<bool, String> {
    match command {
        CliCommand::Help => Ok(true),
        CliCommand::Status => {
            show_status(pool, host_id, json).await?;
            Ok(true)
        }
        CliCommand::Pair { level } => {
            let reply = rpc(pool, host_id, Command::CreatePairingCode { level }).await?;
            present::reply(&reply, json)?;
            Ok(true)
        }
        CliCommand::Devices => {
            let reply = rpc(pool, host_id, Command::ListDevices).await?;
            present::reply(&reply, json)?;
            Ok(true)
        }
        CliCommand::Revoke { device_id } => {
            let reply = rpc(
                pool,
                host_id,
                Command::RevokeDevice {
                    device_id: device_id.clone(),
                },
            )
            .await?;
            if json {
                present::reply(&reply, true)?;
            } else {
                println!("已撤销 {device_id}");
            }
            Ok(true)
        }
        CliCommand::Sessions {
            include_archived,
            query,
        } => {
            let reply = rpc(
                pool,
                host_id,
                Command::ListSessions {
                    include_archived,
                    query,
                },
            )
            .await?;
            present::reply(&reply, json)?;
            Ok(true)
        }
        CliCommand::New {
            provider,
            model,
            cwd,
            title,
            ask,
        } => {
            let cwd = match cwd {
                Some(dir) => dir,
                None => std::env::current_dir()
                    .map_err(|err| format!("无法获取当前目录: {err}"))?
                    .display()
                    .to_string(),
            };
            let permission = if ask { Some(PermissionMode::Ask) } else { None };
            let reply = rpc(
                pool,
                host_id,
                Command::CreateSession {
                    provider,
                    model,
                    cwd,
                    title,
                    permission,
                },
            )
            .await?;
            present::reply(&reply, json)?;
            Ok(true)
        }
        CliCommand::Send {
            session_id,
            message,
            steer,
        } => {
            let reply = rpc(
                pool,
                host_id,
                Command::SendMessage {
                    session_id: session_id.clone(),
                    text: message.clone(),
                    steer,
                },
            )
            .await?;
            if json {
                let line = serde_json::to_string(&reply)
                    .map_err(|err| format!("JSON 序列化失败: {err}"))?;
                println!("{line}");
            }
            let (queued, queue_id) = message_accepted(reply)?;
            if queued && !json {
                match queue_id {
                    Some(id) => println!("消息已排队 ({id})"),
                    None => println!("消息已排队"),
                }
            }
            stream_until_own_turn(events, &session_id, &message, json).await
        }
        CliCommand::ResumeCmd { session_id } => {
            let reply = rpc(pool, host_id, Command::GetResumeCommand { session_id }).await?;
            present::reply(&reply, json)?;
            Ok(true)
        }
    }
}

async fn show_status(pool: &HostPool, host_id: &str, json: bool) -> Result<(), String> {
    match rpc(pool, host_id, Command::Ping).await? {
        Reply::Pong { .. } => {}
        other => return Err(unexpected(&other)),
    }
    let info = match rpc(pool, host_id, Command::ServerInfo).await? {
        Reply::ServerInfo(info) => info,
        other => return Err(unexpected(&other)),
    };
    let providers = match rpc(pool, host_id, Command::ListProviders).await? {
        Reply::Providers { providers } => providers,
        other => return Err(unexpected(&other)),
    };
    present::status(&info, &providers, json)
}

async fn open_pool(
    host_id: &str,
    name: &str,
    ws_url: &str,
    token: &str,
) -> Result<(HostPool, broadcast::Receiver<HostEvent>), String> {
    let transport: Arc<dyn Transport> = Arc::new(LanTransport::new());
    let pool = HostPool::new(transport);
    let mut events = pool.subscribe();
    pool.connect(HostConfig {
        host_id: host_id.to_owned(),
        name: name.to_owned(),
        lan_urls: vec![ws_url.to_owned()],
        relay_url: None,
        token: Some(token.to_owned()),
    })
    .await
    .map_err(|err| err.to_string())?;
    wait_until_connected(&pool, host_id, &mut events).await?;
    Ok((pool, events))
}

async fn wait_until_connected(
    pool: &HostPool,
    host_id: &str,
    events: &mut broadcast::Receiver<HostEvent>,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    loop {
        if matches!(
            pool.state(host_id).await,
            Some(ConnectionState::Connected { .. })
        ) {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err("连接后台超时".into());
        }
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Ok(HostEvent::StateChanged { host_id: id, state })) if id == host_id => {
                match state {
                    ConnectionState::Connected { .. } => return Ok(()),
                    ConnectionState::Disconnected => return Err("后台连接已断开".into()),
                    ConnectionState::Connecting | ConnectionState::Reconnecting { .. } => {}
                }
            }
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) => return Err("连接事件通道已关闭".into()),
            Err(_) => return Err("连接后台超时".into()),
        }
    }
}

/// 等到与本次发送文本对应的 `UserMessage` 之后的 `TurnFinished` 再退出。
async fn stream_until_own_turn(
    events: &mut broadcast::Receiver<HostEvent>,
    session_id: &str,
    message: &str,
    json: bool,
) -> Result<bool, String> {
    let mut armed = false;
    let mut stream = present::StreamState::default();
    loop {
        let envelope = next_envelope(events).await?;
        let own_session = envelope.session_id.as_deref() == Some(session_id);
        if !own_session && !matches!(envelope.event, Event::Notice { .. }) {
            continue;
        }
        if own_session && matches!(&envelope.event, Event::UserMessage { text } if text == message)
        {
            armed = true;
        }
        if let Some(ok) = present::event(&envelope, json, &mut stream)?
            && armed
            && own_session
        {
            return Ok(ok);
        }
    }
}

async fn next_envelope(
    events: &mut broadcast::Receiver<HostEvent>,
) -> Result<EventEnvelope, String> {
    loop {
        match events.recv().await {
            Ok(HostEvent::Envelope { envelope, .. }) => return Ok(envelope),
            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return Err("事件通道已关闭".into()),
        }
    }
}

async fn rpc(pool: &HostPool, host_id: &str, command: Command) -> Result<Reply, String> {
    pool.send_command(host_id, command)
        .await
        .map_err(|err| err.to_string())
}

fn message_accepted(reply: Reply) -> Result<(bool, Option<String>), String> {
    match reply {
        Reply::MessageAccepted { queued, queue_id } => Ok((queued, queue_id)),
        other => Err(unexpected(&other)),
    }
}

fn unexpected(reply: &Reply) -> String {
    match serde_json::to_string(reply) {
        Ok(text) => format!("收到意外响应: {text}"),
        Err(_) => "收到意外响应".to_owned(),
    }
}
