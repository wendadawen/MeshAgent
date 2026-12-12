//! 仅对目标会话 A 的临时子进程注入本机回环 CONNECT 代理断流，核验真实厂商错误尾帧、对端会话无影响与续聊恢复。

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use mesh_connector::{HubConnector, HubPool};
use mesh_protocol::{ErrorCode, Event};
use tokio::time::Instant;
use uuid::Uuid;

use crate::common::*;
use crate::{Chat, Result, TURN, proxy};

const DROP_WAIT: Duration = Duration::from_secs(90);

pub async fn run(pool: &HubPool, a: &Chat, b: &Chat) -> Result {
    let upstream = proxy::upstream_from_env()?;
    let fault = proxy::FaultProxy::bind(upstream).await?;
    fs::create_dir_all(&a.dir)?;
    fs::set_permissions(&a.dir, fs::Permissions::from_mode(0o700))?;
    fs::write(
        a.dir.join("proxy.json"),
        serde_json::to_vec(&serde_json::json!({ "url": fault.url() }))?,
    )?;
    let (id_a, id_b) = tokio::try_join!(a.recall(pool, false), b.recall(pool, false))?;
    if id_a == id_b {
        return Err("复用了另一会话的原生 ID".into());
    }
    if fault.connect_count() == 0 {
        return Err(
            "Cursor CLI 未经进程级 HTTPS_PROXY 发起连接（CONNECT=0），无法在不影响本机网络的前提下实施受控断流".into(),
        );
    }
    eprintln!(
        "基线双会话通过，目标会话代理建连 {} 次",
        fault.connect_count()
    );

    let marker_a2 = format!("N{}", &Uuid::new_v4().simple().to_string()[..10]);
    let drop_prompt = format!(
        "Remember this second code: {marker_a2}. Reply with {marker_a2} on the first line, then list 40 numbered short lines (1 to 40) explaining why event-driven tests avoid fixed sleeps. No tools."
    );
    let mut rx_a = pool.subscribe();
    send_text(pool, "hub", &a.id, &drop_prompt, false).await?;
    let deadline = Instant::now() + TURN;
    let mut saw_user = false;
    loop {
        let env = next_relevant(&mut rx_a, deadline, &a.id).await?;
        if is_user(&env, &a.id, &drop_prompt) {
            saw_user = true;
            continue;
        }
        if !saw_user {
            continue;
        }
        match env.event {
            Event::TextDelta { .. } | Event::ThinkingDelta { .. } => break,
            Event::TurnFinished { .. } => return Err("目标回合在触发受控断流前已结束".into()),
            _ => {}
        }
    }
    let cut = fault.cut_and_block().await?;
    if cut == 0 {
        return Err("未切断任何目标会话活跃隧道，无法证明受控断流生效".into());
    }
    eprintln!("已切断目标会话 {cut} 条活跃隧道并阻断重连，同步验证对端会话");
    let wait_a_drop = async {
        wait_for_event(&mut rx_a, DROP_WAIT, |e| is_turn_finished(e, &a.id))
            .await
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })
    };
    let (turn_a2, id_b2) = tokio::try_join!(wait_a_drop, b.recall(pool, true))?;
    if id_b2 != id_b {
        return Err("对端会话在断流期间原生 ID 发生变化".into());
    }
    let trace_after_drop = fs::read_to_string(a.dir.join("live-acp.log")).unwrap_or_default();
    if trace_after_drop.lines().any(|l| l.starts_with("cli_exit ")) {
        return Err(format!(
            "目标 CLI 进程已退出，不能将进程终止冒充厂商错误尾帧（ACP：{}）",
            trace_after_drop.trim()
        )
        .into());
    }
    match &turn_a2.event {
        Event::TurnFinished {
            ok: false,
            interrupted: false,
            error: Some(err),
            ..
        } if err.code == ErrorCode::AgentConnection => {}
        other => {
            return Err(format!(
                "受控断流未产生 AgentConnection 失败回执（实际：{other:?}；ACP：{}）",
                trace_after_drop.trim()
            )
            .into());
        }
    }
    if !trace_after_drop
        .lines()
        .any(|l| l == "vendor_error_tail connection")
    {
        return Err(format!(
            "未观测到 Cursor 厂商连接错误尾帧，不将其他失败冒充尾帧（ACP：{}）",
            trace_after_drop.trim()
        )
        .into());
    }
    eprintln!("已证实真实厂商连接错误尾帧（进程存活、对端会话无影响），恢复代理并验证续聊");

    fault.restore();
    let resume_prompt = "Continue from my previous interrupted request. Reply with ONLY the two exact codes from this conversation separated by a single comma (first_code,second_code). No formatting or tools.";
    let mut rx_resume = pool.subscribe();
    send_text(pool, "hub", &a.id, resume_prompt, false).await?;
    let resumed = collect_own_turn(&mut rx_resume, &a.id, resume_prompt, TURN).await?;
    ensure_finished_ok(&resumed, &a.id)?;
    let reply = joined_text(&resumed);
    if !reply.contains(&a.marker)
        || !reply.contains(&marker_a2)
        || reply.contains(&b.marker)
        || resumed.iter().any(|e| {
            matches!(
                e.event,
                Event::ToolStarted { .. } | Event::ApprovalRequested { .. }
            )
        })
    {
        return Err(format!(
            "断流续聊校验失败：含首轮标记 {}，含断流轮标记 {}，含对端标记 {}",
            reply.contains(&a.marker),
            reply.contains(&marker_a2),
            reply.contains(&b.marker)
        )
        .into());
    }
    if a.assert_native_store(pool).await? != id_a {
        return Err("断流续聊后目标会话原生 ID 发生变化".into());
    }
    eprintln!("受控断流与限域续聊恢复通过");
    Ok(())
}
