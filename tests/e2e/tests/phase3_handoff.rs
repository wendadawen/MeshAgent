//! 第 3 阶段端到端测试：会话中途无损切换 Agent 上下文交接 + 厂商额度汇总。

mod common;

use common::{EVENT_TIMEOUT, Running, TempDir, connect, send_text, wait_for_event};
use mesh_connector::HubConnector;
use mesh_protocol::{Command, Event, ProviderKind, QuotaSource, QuotaWindow, Reply};

#[tokio::test]
async fn agent_switch_handoff_and_provider_quotas() -> Result<(), String> {
    let data = TempDir::create()?;
    let running = Running::boot(data.path()).await?;

    let (pool, mut events) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        "e2e-p3",
    )
    .await?;

    let Reply::Session(session) = pool
        .send_command(
            "e2e-p3",
            Command::CreateSession {
                provider: ProviderKind::Mock,
                model: None,
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                cwd: None,
                title: Some("中途切 Agent 会话".into()),
                permission: None,
                roster: None,
                idempotency_key: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("创建会话失败".into());
    };
    let sid = session.id.clone();

    send_text(&pool, "e2e-p3", &sid, "第一轮上下文锚点XYZ", false).await?;
    wait_for_event(&mut events, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(sid.as_str())
            && matches!(env.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    let Reply::Session(switched) = pool
        .send_command(
            "e2e-p3",
            Command::SwitchSessionAgent {
                session_id: sid.clone(),
                provider: ProviderKind::Mock,
                model: Some("mock-pro".into()),
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
            },
        )
        .await
        .map_err(|e| format!("中途切换 Agent 失败: {e}"))?
    else {
        return Err("SwitchSessionAgent 返回类型不符".into());
    };
    assert_eq!(switched.model, "mock-pro");
    assert!(switched.external_id.is_none());

    wait_for_event(&mut events, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(sid.as_str())
            && matches!(env.event, Event::AgentSwitched { .. })
    })
    .await?;

    // 第 2 轮在新模型/驱动上执行，Mock 驱动回显交接上下文，验证第一轮锚点已无损透传
    send_text(&pool, "e2e-p3", &sid, "第二轮继续", false).await?;
    let mut second_turn_text = String::new();
    wait_for_event(&mut events, EVENT_TIMEOUT, |env| {
        if env.session_id.as_deref() != Some(sid.as_str()) {
            return false;
        }
        if let Event::TextDelta { ref text } = env.event {
            second_turn_text.push_str(text);
        }
        matches!(env.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert!(
        second_turn_text.contains("第一轮上下文锚点XYZ"),
        "切换后的新 Agent 未收到上下文交接内容，实际回复: {second_turn_text}"
    );

    let Reply::Quotas { quotas } = pool
        .send_command(
            "e2e-p3",
            Command::ProbeProviderQuotas {
                provider: Some(ProviderKind::Mock),
            },
        )
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("ProbeProviderQuotas 返回类型不符".into());
    };
    let qm = quotas
        .iter()
        .find(|q| q.provider == ProviderKind::Mock)
        .ok_or("未找到 Mock 厂商额度")?;
    let local_5h = qm
        .buckets
        .iter()
        .find(|b| b.source == QuotaSource::LocalStats && b.window == Some(QuotaWindow::Hours5))
        .ok_or("未找到近 5 小时本地统计")?;
    assert_eq!(local_5h.turns, 2);

    let _ = pool.disconnect("e2e-p3").await;
    Ok(())
}
