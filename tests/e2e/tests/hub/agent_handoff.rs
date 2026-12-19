//! 第 3 阶段端到端测试：会话中途切换 Agent（不注入复杂历史转录正文）+ 厂商额度来源。

use crate::common::{EVENT_TIMEOUT, Running, TempDir, connect, send_text, wait_for_event};
use mesh_protocol::{Command, Event, ModelSelection, ProviderKind, Reply};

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
                selection: ModelSelection::default(),
                cwd: None,
                title: Some("中途切 Agent 会话".into()),
                permission: None,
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
                selection: ModelSelection {
                    model: Some("mock-pro".into()),
                    ..ModelSelection::default()
                },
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

    // 第 2 轮直接在新模型/驱动上执行，验证无复杂上下文交接注入且新模型正常响应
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
        second_turn_text.contains("[model=mock-pro]") && second_turn_text.contains("第二轮继续"),
        "切换后的新 Agent 应直接在新模型上响应本轮消息，实际回复: {second_turn_text}"
    );
    assert!(
        !second_turn_text.contains("第一轮上下文锚点XYZ"),
        "移除复杂跨 Agent 交接后不应再注入历史转录正文，实际回复: {second_turn_text}"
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
    // 有两轮本机用量，但模拟驱动没有官方额度，不能用本机累计冒充。
    assert!(qm.buckets.is_empty(), "缺少厂商额度时不应拼接本机统计");

    let _ = pool.disconnect("e2e-p3").await;
    Ok(())
}
