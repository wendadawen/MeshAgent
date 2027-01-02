//! 真实回环 Hub。启动前写历史，启动后只通过正常配对与命令访问。
#[path = "../../git_test_support.rs"]
mod fixture;
#[path = "../tests/common/history.rs"]
mod history;

use history::{seed_collab_turn, seed_session};
use mesh_connector::{ConnectionProfile, FileHubStore, HubClient, HubPool};
use mesh_protocol::{Event, PermissionMode, TurnKind};
use mesh_server::{
    DriverSet, ServerConfig, gateway::auth::LOCAL_PAIR_SECRET_REL_PATH, start_server,
    storage::SqliteStore,
};
use serde_json::json;
use std::{error::Error, fs, io, path::Path, sync::Arc};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// 一个超过 1 MiB 的文件：中间改过一行并提交，查看时要能看到整个文件。
fn seed_repo(project: &Path) -> Result<()> {
    let git = |args: &[&str]| fixture::run_git(project, args);
    let body = |mid: &str| {
        (1..=24_000)
            .map(|i| match i {
                12_000 => format!("{mid}\n"),
                _ => format!("第 {i} 行，用来核对大文件续读和整文件差异\n"),
            })
            .collect::<String>()
    };
    git(&["init", "-b", "main"])?;
    fs::write(project.join("big.txt"), body("改之前"))?;
    git(&["add", "-A"])?;
    git(&["commit", "-m", "第一次提交"])?;
    fs::write(project.join("big.txt"), body("改之后"))?;
    git(&["commit", "-am", "改中间一行"])?;
    Ok(())
}

async fn seed(root: &Path) -> Result<()> {
    let project = root.join("project");
    fs::create_dir(&project)?;
    fs::write(project.join("sample.txt"), "打开了真实文件\n".repeat(240))?;
    seed_repo(&project)?;
    let store = SqliteStore::open(&root.join("hub")).await?;
    let parent = seed_session(&store, None, "协作主会话", PermissionMode::Ask).await?;
    let child = seed_session(&store, Some(&parent), "协作子会话", PermissionMode::Ask).await?;
    seed_collab_turn(&store, &parent, &child, 1, &["子会话历史"]).await?;
    for i in 0..44 {
        let title = match i {
            0 => "网络恢复".into(),
            1 => "双端同步".into(),
            2 => "长对话".into(),
            3 => "交互决策".into(),
            29 => "文件导航".into(),
            _ => format!("列表会话 {i}"),
        };
        let mut s = history::session(None, &title, PermissionMode::Ask);
        s.cwd = Some(project.to_string_lossy().into_owned());
        s.last_user_message_at -= i;
        s.updated_at -= i;
        let mut events = vec![];
        let rounds = match i {
            2 => 220,
            29 => 32,
            _ => 0,
        };
        for n in 1..=rounds {
            let turn_id = format!("{}-{n}", s.id);
            events.extend([
                Event::UserMessage {
                    text: format!("历史问题 {n:03}"),
                    images: vec![],
                    send_key: None,
                },
                Event::TurnStarted {
                    turn_id: turn_id.clone(),
                    kind: TurnKind::Chat,
                },
                Event::TextDelta {
                    text: format!("历史回答 {n:03}，用于核对窗口位置。"),
                },
                history::finished(turn_id),
            ]);
            // 分批提交长历史，让宿主按实际写入进度判断阻塞。
            if n % 40 == 0 || n == rounds {
                store
                    .save_session_events(&s, std::mem::take(&mut events))
                    .await?;
                println!("历史 {i} {n}");
            }
        }
        if rounds == 0 {
            store.save_session(&s).await?;
        }
    }
    store.close().await;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let root = std::env::current_dir()?;
    let port = std::env::args()
        .nth(1)
        .ok_or("缺少代理端口")?
        .parse::<u16>()?;
    if port == 0 || port == 39771 {
        return Err("无效代理端口".into());
    }
    seed(&root).await?;
    println!("seeded");
    let data_dir = root.join("hub");
    let hub = start_server(ServerConfig {
        bind_addr: "127.0.0.1:0".into(),
        data_dir: data_dir.clone(),
        node_name: "浏览器验收".into(),
        drivers: DriverSet::MockOnly,
    })
    .await?;
    let secret = fs::read_to_string(data_dir.join(LOCAL_PAIR_SECRET_REL_PATH))?;
    println!(
        "{}",
        json!({"address":hub.listen_addr,"hubId":hub.info.node_id})
    );
    for name in ["desktop", "phone"] {
        let client = HubClient::new(
            Arc::new(HubPool::default_client(ConnectionProfile::Desktop)),
            Arc::new(FileHubStore::in_app_dir(&root.join(name))),
        );
        let url = if name == "desktop" {
            format!("ws://127.0.0.1:{port}/ws")
        } else {
            hub.ws_url.clone()
        };
        client
            .pair_local_hub(
                &hub.info.name,
                &hub.info.node_id,
                &hub.pub_key,
                &url,
                &secret,
                name,
            )
            .await?;
    }
    println!("ready");
    io::stdin().read_line(&mut String::new())?;
    hub.shutdown_async().await;
    Ok(())
}
