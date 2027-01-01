//! 模拟 ACP 根进程退出、后代继承管道。测试自身充当 CLI，不使用本机助手或配置。
use mesh_protocol::PermissionMode;
use mesh_providers::{AgyDriver, DriverEvent, SessionDriver, SessionLaunchSpec, TurnInput};
use serde_json::{Value, json};
use std::{
    env,
    io::{self, BufRead, Read},
    process::Command,
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> Result<()> {
    let exe = env::current_exe()?;
    match env::args().nth(1).as_deref() {
        Some("acp") => mock_cli(),
        Some("worker") => {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = io::stdin().read(&mut [0]);
                let _ = tx.send(());
            });
            let _ = rx.recv_timeout(Duration::from_secs(10));
            Ok(())
        }
        Some("run") => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(run()),
        _ => {
            let status = Command::new(&exe)
                .arg("run")
                .current_dir(exe.parent().ok_or("测试目录")?)
                .env(
                    "MESHAGENT_AGY_BIN",
                    std::path::Path::new(".").join(exe.file_name().ok_or("入口")?),
                )
                .status()?;
            if !status.success() {
                return Err("模拟 CLI 退出回归失败".into());
            }
            Ok(())
        }
    }
}

fn mock_cli() -> Result<()> {
    for line in io::stdin().lock().lines() {
        let req: Value = serde_json::from_str(&line?)?;
        let result = match req["method"].as_str() {
            Some("initialize") => json!({"protocolVersion":1}),
            Some("session/new") => {
                json!({"sessionId":"sid","models":{"currentModelId":"test","availableModels":[{"modelId":"test","name":"test"}]}})
            }
            Some("session/prompt") => {
                let worker = Command::new(env::current_exe()?).arg("worker").spawn()?;
                println!(
                    "{}",
                    json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sid","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":worker.id().to_string()}}}})
                );
                std::process::exit(0);
            }
            _ => json!({}),
        };
        println!(
            "{}",
            json!({"jsonrpc":"2.0","id":req["id"],"result":result})
        );
    }
    Ok(())
}

async fn run() -> Result<()> {
    let (session, mut rx) = AgyDriver::default()
        .open(SessionLaunchSpec {
            cwd: env::current_dir()?.join(".."),
            model: "test".into(),
            effort: None,
            thinking: false,
            fast: false,
            context_tier: None,
            permission: PermissionMode::Ask,
            external_id: None,
            mcp_servers: vec![],
            auto_compact: None,
            claude_cache_ttl: None,
            system_prompt: None,
        })
        .await?;
    session.warm_up().await?;
    let pid = session.process_status().await.pid.ok_or("未启动")?;
    session.send_turn(TurnInput::text("test")).await?;
    let mut worker = None;
    let finished = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(event) = rx.recv().await {
            match event {
                DriverEvent::TextDelta { text } => worker = text.parse::<u32>().ok(),
                DriverEvent::TurnFinished { ok, .. } => return Some(ok),
                _ => {}
            }
        }
        None
    })
    .await;
    let alive = mesh_execution::is_process_alive(pid);
    let status = session.process_status().await;
    session.stop().await?;
    let worker = worker.ok_or("丢失退出前的正文")?;
    tokio::time::timeout(Duration::from_secs(2), async {
        while mesh_execution::is_process_alive(worker) {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(
        matches!(finished, Ok(Some(false))) && !alive && !status.alive,
        "回合 {finished:?}，根进程仍在 {alive}，状态 {status:?}"
    );
    Ok(())
}
