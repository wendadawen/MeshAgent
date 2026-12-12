//! 第 1 阶段端到端测试：基础对话、排队打断、审批问答、日常操作与 Link 配对权限。

use std::path::Path;

use crate::common::*;
use mesh_connector::{ConnectorError, HubConnector, HubEvent, HubPool};
use mesh_protocol::{
    ApprovalDecision, Command, ErrorCode, Event, LinkLevel, PAIRING_PREFIX, PermissionMode,
    ProviderKind, Reply,
};
use tokio::sync::broadcast;
use tokio::time::Instant;

async fn verify_baseline(pool: &HubPool, hub_id: &str) -> Result<(), String> {
    match rpc(pool, hub_id, Command::Ping).await? {
        Reply::Pong { .. } => {}
        other => return Err(format!("Ping 失败: {other:?}")),
    }
    match rpc(pool, hub_id, Command::ServerInfo).await? {
        Reply::ServerInfo(info) if info.name == "e2e-mac" && !info.node_id.is_empty() => {}
        Reply::ServerInfo(info) => return Err(format!("节点信息不正确: {info:?}")),
        other => return Err(format!("ServerInfo 失败: {other:?}")),
    }
    match rpc(
        pool,
        hub_id,
        Command::ListProviders {
            force_refresh: false,
        },
    )
    .await?
    {
        Reply::Providers { providers } => {
            let [mock] = providers.as_slice() else {
                return Err("普通 Hub 测试不应该注册真实 Agent".into());
            };
            // 用真实列表接口验证默认模型和切换目标；顺序和列表长度不属于契约。
            if mock.kind != ProviderKind::Mock
                || !mock.available
                || mock.default_model.as_deref() != Some("mock-fast")
                || !["mock-fast", "mock-pro"]
                    .iter()
                    .all(|id| mock.models.iter().any(|m| m.id == *id))
            {
                return Err(format!("Mock 厂商状态不正确: {mock:?}"));
            }
        }
        other => return Err(format!("ListProviders 失败: {other:?}")),
    }
    match rpc(pool, hub_id, Command::ListDirs { path: None }).await? {
        Reply::Dirs { current, .. } if !current.is_empty() => Ok(()),
        Reply::Dirs { .. } => Err("目录列表缺少当前路径".into()),
        other => Err(format!("ListDirs 失败: {other:?}")),
    }
}

async fn verify_queue_interrupt(
    pool: &HubPool,
    events: &mut broadcast::Receiver<HubEvent>,
    hub_id: &str,
    session_id: &str,
) -> Result<(), String> {
    let (queued, _) = send_text(pool, hub_id, session_id, "[slow]", false).await?;
    if queued {
        return Err("空闲时 [slow] 不应排队".into());
    }
    wait_turn_started(events, session_id, "[slow]", EVENT_TIMEOUT).await?;
    let (queued, queue_id) = send_text(pool, hub_id, session_id, "请排队", false).await?;
    if !queued {
        return Err("执行中的普通消息应返回 queued=true".into());
    }
    let Some(queue_id) = queue_id else {
        return Err("排队结果缺少 queue_id".into());
    };
    wait_for_event(events, EVENT_TIMEOUT, |env| {
        queue_contains(env, session_id, &queue_id)
    })
    .await?;
    rpc(
        pool,
        hub_id,
        Command::CancelQueuedMessage {
            session_id: session_id.to_owned(),
            queue_id: queue_id.clone(),
        },
    )
    .await?;
    wait_for_event(events, EVENT_TIMEOUT, |env| {
        queue_without(env, session_id, &queue_id)
    })
    .await?;
    rpc(
        pool,
        hub_id,
        Command::InterruptSession {
            session_id: session_id.to_owned(),
        },
    )
    .await?;
    wait_for_event(events, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(session_id)
            && matches!(env.event, Event::TurnFinished { ok: false, .. })
    })
    .await?;
    Ok(())
}

async fn verify_approval(
    pool: &HubPool,
    events: &mut broadcast::Receiver<HubEvent>,
    hub_id: &str,
    session_id: &str,
) -> Result<(), String> {
    rpc(
        pool,
        hub_id,
        Command::SetSessionPermission {
            session_id: session_id.to_owned(),
            permission: PermissionMode::Ask,
        },
    )
    .await?;
    let (queued, _) = send_text(pool, hub_id, session_id, "[need_approval]", false).await?;
    if queued {
        return Err("空闲会话的审批消息不应排队".into());
    }
    let deadline = Instant::now() + EVENT_TIMEOUT;
    let mut approval_id = None;
    let mut text = String::new();
    let mut resolved = false;
    let mut finished_ok = false;
    while approval_id.is_none() || !resolved || !text.contains("已允许") || !finished_ok {
        let env = next_relevant(events, deadline, session_id).await?;
        if approval_id.is_none() {
            if let Event::ApprovalRequested { request } = &env.event
                && request.session_id == session_id
            {
                let id = request.id.clone();
                rpc(
                    pool,
                    hub_id,
                    Command::RespondApproval {
                        session_id: session_id.to_owned(),
                        approval_id: id.clone(),
                        decision: ApprovalDecision::Allow,
                    },
                )
                .await?;
                approval_id = Some(id);
            }
            continue;
        }
        match &env.event {
            Event::ApprovalResolved {
                approval_id: id,
                decision,
                ..
            } if approval_id.as_ref() == Some(id) && *decision == ApprovalDecision::Allow => {
                resolved = true;
            }
            Event::TextDelta { text: delta } if env.session_id.as_deref() == Some(session_id) => {
                text.push_str(delta);
            }
            Event::TurnFinished { ok: true, .. }
                if env.session_id.as_deref() == Some(session_id) =>
            {
                finished_ok = true;
            }
            _ => {}
        }
    }
    Ok(())
}

async fn verify_daily(
    pool: &HubPool,
    events: &mut broadcast::Receiver<HubEvent>,
    hub_id: &str,
    session_id: &str,
) -> Result<(), String> {
    rpc(
        pool,
        hub_id,
        Command::SetSessionModel {
            session_id: session_id.to_owned(),
            model: "mock-pro".into(),
            effort: Some("high".into()),
            fast: Some(false),
            thinking: Some(true),
            context_tier: Some("1m".into()),
        },
    )
    .await?;
    let (queued, _) = send_text(pool, hub_id, session_id, "探测模型", false).await?;
    if queued {
        return Err("切换模型后的消息不应排队".into());
    }
    let window = collect_own_turn(events, session_id, "探测模型", EVENT_TIMEOUT).await?;
    let text = joined_text(&window);
    if !text.contains("[model=mock-pro]") {
        return Err(format!("缺少模型回显: {text}"));
    }
    ensure_finished_ok(&window, session_id)?;

    rpc(
        pool,
        hub_id,
        Command::RenameSession {
            session_id: session_id.to_owned(),
            title: "e2e-renamed-marker".into(),
        },
    )
    .await?;
    let found = expect_sessions(
        rpc(
            pool,
            hub_id,
            Command::ListSessions {
                include_archived: false,
                query: Some("e2e-renamed-marker".into()),
            },
        )
        .await?,
    )?;
    match found.iter().find(|session| session.id == session_id) {
        Some(session) if session.title == "e2e-renamed-marker" => {}
        Some(session) => return Err(format!("标题未更新: {}", session.title)),
        None => return Err("按标题搜索未找到会话".into()),
    }

    rpc(
        pool,
        hub_id,
        Command::CompactSession {
            session_id: session_id.to_owned(),
        },
    )
    .await?;
    rpc(
        pool,
        hub_id,
        Command::ArchiveSession {
            session_id: session_id.to_owned(),
            archived: true,
        },
    )
    .await?;
    let active = expect_sessions(
        rpc(
            pool,
            hub_id,
            Command::ListSessions {
                include_archived: false,
                query: Some("e2e-renamed-marker".into()),
            },
        )
        .await?,
    )?;
    if active.iter().any(|session| session.id == session_id) {
        return Err("归档后仍出现在未归档列表".into());
    }
    let archived = expect_sessions(
        rpc(
            pool,
            hub_id,
            Command::ListSessions {
                include_archived: true,
                query: Some("e2e-renamed-marker".into()),
            },
        )
        .await?,
    )?;
    match archived.iter().find(|session| session.id == session_id) {
        Some(session) if session.archived => Ok(()),
        Some(_) => Err("归档标记未生效".into()),
        None => Err("归档列表未找到会话".into()),
    }
}

async fn verify_pairing(
    data_dir: &Path,
    admin: &HubPool,
    hub_id: &str,
    ws_url: &str,
    pub_key: &str,
) -> Result<(), String> {
    // 显式请求旧版低权限配对码必须返回 InvalidInput，禁止换出 Admin。
    match admin
        .send_command(
            hub_id,
            Command::CreatePairingCode {
                level: LinkLevel::Write,
            },
        )
        .await
    {
        Err(ConnectorError::Remote(ref e)) if e.code == ErrorCode::InvalidInput => {}
        other => return Err(format!("请求旧版低权限配对码应被拒绝: {other:?}")),
    }

    // 新配对统一签发平等 Admin 凭证，可独立访问管理接口并可被另一端撤销。
    let (code, _) = match rpc(
        admin,
        hub_id,
        Command::CreatePairingCode {
            level: LinkLevel::Admin,
        },
    )
    .await?
    {
        Reply::PairingCode { code, expires_at } => (code, expires_at),
        other => return Err(format!("期望配对码，实际 {other:?}")),
    };
    if !code.starts_with(PAIRING_PREFIX) {
        return Err(format!("配对码前缀不正确: {code}"));
    }

    let (pair_pool, _events) = connect(ws_url, pub_key, None, "e2e-pair").await?;
    let reply = rpc(
        &pair_pool,
        "e2e-pair",
        Command::RedeemPairingCode {
            code,
            link_name: "e2e-phone".into(),
        },
    )
    .await?;
    let (link, token) = match reply {
        Reply::Paired { link, token } => (link, token),
        other => return Err(format!("兑换配对码失败: {other:?}")),
    };
    if link.level != LinkLevel::Admin || link.name != "e2e-phone" || token.trim().is_empty() {
        return Err(format!("新配对应返回平等管理级凭证: {link:?}"));
    }
    pair_pool
        .disconnect("e2e-pair")
        .await
        .map_err(|err| format!("断开配对连接失败: {err}"))?;

    let (peer, _events) = connect(ws_url, pub_key, Some(&token), "e2e-peer").await?;
    if !matches!(
        rpc(&peer, "e2e-peer", Command::ListLinks).await?,
        Reply::Links { .. }
    ) {
        return Err("新配对平等 Link 无法调用管理接口".into());
    }
    peer.disconnect("e2e-peer")
        .await
        .map_err(|err| format!("断开平等连接失败: {err}"))?;

    // 历史库中的旧版 Write 凭证保持受限，不静默提权，仍可被正常撤销。
    let (legacy, _legacy_token, writer, _events) = legacy_link::connect_legacy_write_link(
        data_dir,
        ws_url,
        pub_key,
        "e2e-writer",
        "e2e-legacy-phone",
    )
    .await?;
    match rpc(
        &writer,
        "e2e-writer",
        Command::ListSessions {
            include_archived: true,
            query: None,
        },
    )
    .await?
    {
        Reply::Sessions { .. } => {}
        other => return Err(format!("旧版读写 Link 无法列出会话: {other:?}")),
    }
    match writer
        .send_command(
            "e2e-writer",
            Command::CreatePairingCode {
                level: LinkLevel::Admin,
            },
        )
        .await
    {
        Err(ConnectorError::Remote(ref e)) if e.code == ErrorCode::Forbidden => {}
        Ok(reply) => return Err(format!("旧版读写 Link 不应创建配对码: {reply:?}")),
        Err(err) => return Err(format!("旧版读写 Link 被拒绝的方式不正确: {err}")),
    }
    writer
        .disconnect("e2e-writer")
        .await
        .map_err(|err| format!("断开旧版读写连接失败: {err}"))?;

    let links = match rpc(admin, hub_id, Command::ListLinks).await? {
        Reply::Links { links } => links,
        other => return Err(format!("ListLinks 失败: {other:?}")),
    };
    if !links.iter().any(|item| item.id == link.id)
        || !links.iter().any(|item| item.id == legacy.id)
    {
        return Err("Link 列表缺少新配对端或历史读写端".into());
    }
    for id in [&link.id, &legacy.id] {
        rpc(
            admin,
            hub_id,
            Command::RevokeLink {
                link_id: id.clone(),
            },
        )
        .await?;
    }
    let links = match rpc(admin, hub_id, Command::ListLinks).await? {
        Reply::Links { links } => links,
        other => return Err(format!("撤销后 ListLinks 失败: {other:?}")),
    };
    if links
        .iter()
        .any(|item| item.id == link.id || item.id == legacy.id)
    {
        return Err("撤销后 Link 仍在列表中".into());
    }
    Ok(())
}

async fn verify_lifecycle(data_dir: &Path, running: &Running, cwd: &Path) -> Result<(), String> {
    let (pool, mut events) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        "e2e-admin",
    )
    .await?;
    verify_baseline(&pool, "e2e-admin").await?;
    let session_id = create_session(&pool, "e2e-admin", cwd).await?;
    let (queued, _) = send_text(&pool, "e2e-admin", &session_id, "你好 MeshAgent", false).await?;
    if queued {
        return Err("空闲会话首条消息不应排队".into());
    }
    let window =
        collect_own_turn(&mut events, &session_id, "你好 MeshAgent", EVENT_TIMEOUT).await?;
    ensure_happy_turn(&window)?;
    verify_queue_interrupt(&pool, &mut events, "e2e-admin", &session_id).await?;
    verify_approval(&pool, &mut events, "e2e-admin", &session_id).await?;
    verify_daily(&pool, &mut events, "e2e-admin", &session_id).await?;
    verify_pairing(
        data_dir,
        &pool,
        "e2e-admin",
        running.ws_url(),
        running.pub_key(),
    )
    .await?;
    pool.disconnect("e2e-admin")
        .await
        .map_err(|err| format!("断开管理连接失败: {err}"))?;
    Ok(())
}

#[tokio::test]
async fn full_phase1_session_lifecycle() -> Result<(), String> {
    let temp = TempDir::create()?;
    let work = TempDir::create()?;
    let mut running = Running::boot(temp.path()).await?;
    let result = verify_lifecycle(temp.path(), &running, work.path()).await;
    running.shutdown();
    result
}
