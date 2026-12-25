//! 第 3 阶段端到端测试：会话中途切换 Agent（不注入复杂历史转录正文）+ 厂商额度来源。

use crate::common::{
    EVENT_TIMEOUT, Running, rpc_expect, send_text, session_cmd, temp_dir, wait_for_event,
    wait_turn_ok,
};
use mesh_protocol::{Command, Event, ModelSelection, ProviderKind, Reply};

#[tokio::test]
async fn agent_switch_handoff_and_provider_quotas() -> Result<(), String> {
    let data = temp_dir()?;
    let mut running = Running::boot(data.path()).await?;

    let (pool, mut events) = running.connect("e2e-p3").await?;

    let session = rpc_expect!(
        &pool,
        "e2e-p3",
        session_cmd(
            ProviderKind::Mock,
            None,
            Some("中途切 Agent 会话"),
            ModelSelection::default(),
        ),
        Reply::Session(session) => session
    );
    let sid = session.id.clone();

    send_text(&pool, "e2e-p3", &sid, "第一轮上下文锚点XYZ", false).await?;
    wait_turn_ok(&mut events, &sid, EVENT_TIMEOUT).await?;

    let switched = rpc_expect!(
        &pool,
        "e2e-p3",
        Command::SwitchSessionAgent {
            session_id: sid.clone(),
            provider: ProviderKind::Mock,
            selection: ModelSelection {
                model: Some("mock-pro".into()),
                ..ModelSelection::default()
            },
        },
        Reply::Session(switched) => switched
    );
    assert_eq!(switched.model, "mock-pro");
    assert!(
        switched.external_id.is_some(),
        "同厂商切模型必须保留原生线程 external_id，避免丢失历史上下文"
    );

    wait_for_event(&mut events, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(sid.as_str())
            && matches!(&env.event, Event::SessionUpdated { session } if session.model == "mock-pro")
    })
    .await?;

    // 第 2 轮直接在新模型/驱动上执行，验证无复杂上下文交接注入且新模型正常响应
    send_text(&pool, "e2e-p3", &sid, "第二轮继续", false).await?;
    let second_turn =
        crate::common::collect_own_turn(&mut events, &sid, "第二轮继续", EVENT_TIMEOUT).await?;
    crate::common::ensure_finished_ok(&second_turn, &sid)?;
    let second_turn_text = crate::common::joined_text(&second_turn);
    assert!(
        second_turn_text.contains("[model=mock-pro]") && second_turn_text.contains("第二轮继续"),
        "切换后的新 Agent 应直接在新模型上响应本轮消息，实际回复: {second_turn_text}"
    );
    assert!(
        !second_turn_text.contains("第一轮上下文锚点XYZ"),
        "移除复杂跨 Agent 交接后不应再注入历史转录正文，实际回复: {second_turn_text}"
    );

    let quotas = rpc_expect!(
        &pool,
        "e2e-p3",
        Command::ProbeProviderQuotas {
            provider: Some(ProviderKind::Mock),
        },
        Reply::Quotas { quotas } => quotas
    );
    let qm = quotas
        .iter()
        .find(|q| q.provider == ProviderKind::Mock)
        .ok_or("未找到 Mock 厂商额度")?;
    // 有两轮本机用量，但模拟驱动没有官方额度，不能用本机累计冒充。
    assert!(qm.buckets.is_empty(), "缺少厂商额度时不应拼接本机统计");

    let _ = pool.disconnect("e2e-p3").await;
    running.shutdown_async().await;
    Ok(())
}
