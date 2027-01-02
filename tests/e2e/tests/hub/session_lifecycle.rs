//! 第 1 阶段端到端测试：基础对话、排队打断、审批问答、日常操作与 Link 配对权限。

use std::path::Path;

use crate::common::*;
use mesh_connector::{ConnectionState, HubEvent, HubPool};
use mesh_protocol::{
    ApprovalDecision, Command, ContextResetKind, ErrorCode, Event, PermissionMode, ProviderKind,
    Reply, TurnKind,
};
use mesh_server::gateway::auth::FIRST_PAIRING_FILE;
use mesh_transport::PAIRING_PREFIX;
use tokio::sync::broadcast;
use tokio::time::Instant;

async fn verify_baseline(pool: &HubPool, hub_id: &str) -> Result<(), String> {
    match pool.state(hub_id).await {
        Some(ConnectionState::Connected { server, .. })
            if server.name == "e2e-mac" && !server.node_id.is_empty() => {}
        other => return Err(format!("握手节点信息不正确: {other:?}")),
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
    match rpc(
        pool,
        hub_id,
        Command::ListDirs {
            path: None,
            after: None,
        },
    )
    .await?
    {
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
    let queued = send_text(pool, hub_id, session_id, "[slow]", false).await?;
    if queued {
        return Err("空闲时 [slow] 不应排队".into());
    }
    wait_turn_started(events, session_id, "[slow]", EVENT_TIMEOUT).await?;
    let queued = send_text(pool, hub_id, session_id, "请排队", false).await?;
    if !queued {
        return Err("执行中的普通消息应返回 queued=true".into());
    }
    let update=wait_for_event(events,EVENT_TIMEOUT,|env|{
        env.session_id.as_deref()==Some(session_id)&&matches!(&env.event, Event::QueueUpdated{queue,..} if queue.iter().any(|q|q.text=="请排队"))
    }).await?;
    let Event::QueueUpdated { queue, .. } = update.event else {
        return Err("未收到排队更新".into());
    };
    let queue_id = queue
        .into_iter()
        .find(|q| q.text == "请排队")
        .ok_or("找不到待撤回项")?
        .id;
    rpc(
        pool,
        hub_id,
        Command::CancelQueuedMessage {
            session_id: session_id.to_owned(),
            queue_id: queue_id.clone(),
            idempotency_key: None,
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
            turn_id: observed_turn(pool, hub_id, session_id).await?,
            session_id: session_id.to_owned(),
        },
    )
    .await?;
    let (ok, interrupted) = wait_turn_finished(&mut *events, session_id, EVENT_TIMEOUT).await?;
    if ok || !interrupted {
        return Err(format!(
            "打断后期望 ok=false 且 interrupted=true，实际 ok={ok} interrupted={interrupted}"
        ));
    }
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
    let queued = send_text(pool, hub_id, session_id, "[need_approval]", false).await?;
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
                        reason: None,
                        idempotency_key: None,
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
    let queued = send_text(pool, hub_id, session_id, "探测模型", false).await?;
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
            },
        )
        .await?,
    )?;
    match found.iter().find(|session| session.id == session_id) {
        Some(session) if session.title == "e2e-renamed-marker" => {}
        Some(session) => return Err(format!("标题未更新: {}", session.title)),
        None => return Err("列表未找到已更名的会话".into()),
    }

    let (before_compact, _) = session_events(pool, hub_id, session_id).await?;
    let used_before = before_compact
        .context_used
        .ok_or("CompactSession 前会话缺少 context_used")?;
    let reply = rpc(
        pool,
        hub_id,
        Command::CompactSession {
            session_id: session_id.to_owned(),
        },
    )
    .await?;
    if !matches!(reply, Reply::Ok) {
        return Err(format!("CompactSession 返回意外结果: {reply:?}"));
    }
    let compact_deadline = Instant::now() + EVENT_TIMEOUT;
    let (mut saw_compact_turn, mut saw_compacted, mut used_after, mut compact_finished) =
        (false, false, None, false);
    while !saw_compact_turn || !saw_compacted || used_after.is_none() || !compact_finished {
        let env = next_relevant(events, compact_deadline, session_id).await?;
        match env.event {
            Event::TurnStarted {
                kind: TurnKind::Compact,
                ..
            } => saw_compact_turn = true,
            Event::ContextUpdated {
                reset: Some(ContextResetKind::Compact),
                measured: Some(false),
                ..
            } => saw_compacted = true,
            Event::ContextUpdated {
                used,
                measured: Some(true),
                reset: None,
                ..
            } => used_after = Some(used),
            Event::TurnFinished {
                ok: true,
                interrupted: false,
                ..
            } => compact_finished = true,
            _ => {}
        }
    }
    let after = used_after.ok_or("CompactSession 后缺少 ContextUpdated")?;
    if after >= used_before {
        return Err(format!(
            "CompactSession 未降低上下文占用: before={used_before}, after={after}"
        ));
    }
    rpc(
        pool,
        hub_id,
        Command::ArchiveSession {
            session_id: session_id.to_owned(),
            archived: true,
        },
    )
    .await?;
    // 已归档会话必须拒绝任何工作区与写入操作，防止重开会话资源。
    pairing::assert_remote_code(
        pool,
        hub_id,
        Command::WorkspaceListFiles {
            session_id: session_id.into(),
            path: None,
            after: None,
        },
        ErrorCode::SessionArchived,
    )
    .await?;
    let active = expect_sessions(
        rpc(
            pool,
            hub_id,
            Command::ListSessions {
                include_archived: false,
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
    first: &HubPool,
    hub_id: &str,
    ws_url: &str,
    pub_key: &str,
    first_token: &str,
) -> Result<(), String> {
    if data_dir.join(FIRST_PAIRING_FILE).exists() {
        return Err("首次配对码核销后应立即作废删除".into());
    }
    let first_info = current_link(first, hub_id).await?;

    // 未配对连接只能兑换配对码，其他任意指令一律返回 Unauthorized。
    pairing::assert_unpaired_unauthorized(
        ws_url,
        pub_key,
        [
            Command::ListLinks,
            Command::CreatePairingCode,
            Command::GetHubSettings,
            Command::ListSessions {
                include_archived: true,
            },
        ],
    )
    .await?;

    // 已退役的带 level 配对指令与改级指令在线路上必须被拒绝，不静默放行。
    pairing::assert_retired_role_commands_rejected(ws_url, pub_key, first_token, &first_info.id)
        .await?;

    // 新配对码无等级参数，核销后返回无 level 字段的平等 Link，并防止重放。
    let Reply::PairingCode { code, .. } = rpc(first, hub_id, Command::CreatePairingCode).await?
    else {
        return Err("CreatePairingCode 返回类型不符".into());
    };
    if !code.starts_with(PAIRING_PREFIX) {
        return Err(format!("配对码前缀不正确: {code}"));
    }

    let (pair_pool, _events) = connect(ws_url, pub_key, None, "e2e-pair").await?;
    let reply = rpc(
        &pair_pool,
        "e2e-pair",
        Command::RedeemPairingCode {
            code: code.clone(),
            link_name: "e2e-phone".into(),
        },
    )
    .await?;
    let Reply::Paired { token } = reply else {
        return Err(format!("兑换配对码失败: {reply:?}"));
    };
    if token.trim().is_empty() {
        return Err("新配对未返回凭证".into());
    }
    let _ = pair_pool.disconnect("e2e-pair").await;

    // 同一一次性配对码不得重放。
    let (replay_pool, _) = connect(ws_url, pub_key, None, "e2e-pair-replay").await?;
    let replay_check = pairing::assert_remote_code(
        &replay_pool,
        "e2e-pair-replay",
        Command::RedeemPairingCode {
            code,
            link_name: "e2e-phone-dup".into(),
        },
        ErrorCode::PairingCodeInvalid,
    )
    .await;
    let _ = replay_pool.disconnect("e2e-pair-replay").await;
    replay_check?;

    // 已配对两端完全平等：新端握手 Welcome.link 不含 level，可执行会话/设备管理与签发配对码，但同样禁止撤销自身。
    let (peer, mut peer_events) = connect(ws_url, pub_key, Some(&token), "e2e-peer").await?;
    let link = current_link(&peer, "e2e-peer").await?;
    let link_json = serde_json::to_value(&link).map_err(|err| err.to_string())?;
    if link_json.get("level").is_some() || link.name != "e2e-phone" {
        return Err(format!("新配对应返回无等级平等 Link 信息: {link:?}"));
    }
    let links = rpc_expect!(
        &peer,
        "e2e-peer",
        Command::ListLinks,
        Reply::Links { links } => links
    );
    if !links.iter().any(|item| item.id == first_info.id)
        || !links.iter().any(|item| item.id == link.id)
    {
        return Err(format!("ListLinks 缺少任一已配对端: {links:?}"));
    }
    if !matches!(
        rpc(
            &peer,
            "e2e-peer",
            Command::ListSessions {
                include_archived: true,
            },
        )
        .await?,
        Reply::Sessions { .. }
    ) {
        return Err("新配对平等 Link 无法列出会话".into());
    }
    if !matches!(
        rpc(&peer, "e2e-peer", Command::CreatePairingCode).await?,
        Reply::PairingCode { .. }
    ) {
        return Err("新配对平等 Link 无法生成配对码".into());
    }
    let renamed = rpc_expect!(
        &peer,
        "e2e-peer",
        Command::RenameCurrentLink {
            name: "e2e-phone-2".into(),
        },
        Reply::Link(renamed) => renamed
    );
    if renamed.name != "e2e-phone-2" {
        return Err(format!("Link 重命名未生效: {renamed:?}"));
    }
    // 目标端禁止自撤；另一端撤销后在线连接立刻退出且旧凭证无法重连；剩余唯一端同样禁止自撤。
    pairing::revoke_and_verify_kicked(
        pairing::RevokeCheck {
            revoker: first,
            revoker_hub: hub_id,
            target_id: &link.id,
            target_token: &token,
            target_pool: &peer,
            target_hub: "e2e-peer",
            ws_url,
            pub_key,
        },
        &mut peer_events,
    )
    .await?;

    let links = rpc_expect!(
        first,
        hub_id,
        Command::ListLinks,
        Reply::Links { links } => links
    );
    if links.len() != 1 || links[0].id != first_info.id {
        return Err(format!("撤销后应只剩发起端，实际: {links:?}"));
    }
    pairing::assert_remote_code(
        first,
        hub_id,
        Command::RevokeLink {
            link_id: first_info.id,
        },
        ErrorCode::Forbidden,
    )
    .await?;
    Ok(())
}

async fn verify_lifecycle(data_dir: &Path, running: &Running, cwd: &Path) -> Result<(), String> {
    let (pool, mut events) = running.connect("e2e-admin").await?;
    verify_baseline(&pool, "e2e-admin").await?;
    let session_id = create_session(&pool, "e2e-admin", cwd).await?;
    let queued = send_text(&pool, "e2e-admin", &session_id, "你好 MeshAgent", false).await?;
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
        running.token(),
    )
    .await?;
    pool.disconnect("e2e-admin")
        .await
        .map_err(|err| format!("断开连接失败: {err}"))?;
    Ok(())
}

#[tokio::test]
async fn full_session_lifecycle() -> Result<(), String> {
    let temp = temp_dir()?;
    let work = temp_dir()?;
    let mut running = Running::boot(temp.path()).await?;
    let result = verify_lifecycle(temp.path(), &running, work.path()).await;
    running.shutdown_async().await;
    result
}
