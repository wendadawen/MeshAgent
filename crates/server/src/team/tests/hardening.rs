//! 协作加固：子会话列表只返回最近轮次、事件滞后后补挂唤醒、授权探测瞬时失败保留状态。

use std::collections::BTreeMap;
use std::time::Duration;

use mesh_protocol::{Event, PermissionMode, ProviderKind};
use serde_json::{Value, json};

use super::question_lifecycle::{err, system_turn_count, wait_awaiting_question};
use super::{create_parent, make_harness, set_delegated_models, spawn_mock_child, wait_session_ev};
use crate::storage::Store;
use crate::team::events::recover_after_lag;

fn mock_models() -> BTreeMap<ProviderKind, Vec<String>> {
    BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".to_owned()])])
}

#[tokio::test]
async fn list_children_returns_only_recent_turns_with_total() -> Result<(), String> {
    let (store, sessions, coord, work, base) = make_harness(Duration::from_secs(30)).await?;
    set_delegated_models(&store, &sessions, &coord, mock_models()).await?;
    let parent = create_parent(&sessions, &work, "主会话", PermissionMode::Auto).await?;
    let mut rx = sessions.subscribe();

    let (child, _) = spawn_mock_child(&coord, &parent.id, "多轮子会话", "首轮").await?;
    let finished = |ev: &Event| matches!(ev, Event::TurnFinished { .. });
    wait_session_ev(&mut rx, &child, finished).await?;
    for round in 0..22 {
        let args = json!({ "child_id": child, "message": format!("第 {round} 轮") });
        // 上一轮刚结束时子会话可能还在收尾，短暂重试直至可派发。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while let Err(reason) = coord
            .call_tool(&parent.id, "mesh_team_send_to_child", &args)
            .await
        {
            if tokio::time::Instant::now() >= deadline {
                return Err(reason);
            }
            tokio::task::yield_now().await;
        }
        wait_session_ev(&mut rx, &child, finished).await?;
    }

    let listed: Value = serde_json::from_str(
        &coord
            .call_tool(&parent.id, "mesh_team_list_children", &json!({}))
            .await?,
    )
    .map_err(err)?;
    let entry = &listed["children"][0];
    assert_eq!(entry["total_turns"], 23);
    let turns = entry["turns"].as_array().ok_or("缺少 turns")?;
    assert_eq!(turns.len(), 20, "每个子会话只返回最近 20 轮");
    assert_eq!(turns[0]["round"], 4);
    assert_eq!(turns[19]["round"], 23);
    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn lag_recovery_rewakes_pending_question_that_was_never_notified() -> Result<(), String> {
    let (store, sessions, coord, work, base) = make_harness(Duration::from_secs(30)).await?;
    set_delegated_models(&store, &sessions, &coord, mock_models()).await?;
    let parent = create_parent(&sessions, &work, "主会话", PermissionMode::Auto).await?;
    let mut rx = sessions.subscribe();

    let (child, _) = spawn_mock_child(&coord, &parent.id, "提问子会话", "[ask_question]").await?;
    wait_awaiting_question(&mut rx, &child).await?;
    // 首次事件驱动的唤醒：父会话跑一轮系统回合。
    let parent_done = |ev: &Event| matches!(ev, Event::TurnFinished { ok: true, .. });
    wait_session_ev(&mut rx, &parent.id, parent_done).await?;
    assert_eq!(system_turn_count(&sessions, &parent.id).await?, 1);

    // 模拟事件订阅滞后丢失了通知：清空已唤醒记录，再按存储真源补挂。
    coord.notified_questions.lock().await.clear();
    recover_after_lag(&coord).await;
    wait_session_ev(&mut rx, &parent.id, parent_done).await?;
    assert_eq!(
        system_turn_count(&sessions, &parent.id).await?,
        2,
        "滞后补挂应对仍待决的提问重新唤醒父会话"
    );
    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn refresh_keeps_previous_state_when_probe_gives_no_result() -> Result<(), String> {
    let (store, sessions, coord, work, base) = make_harness(Duration::from_secs(30)).await?;
    set_delegated_models(&store, &sessions, &coord, mock_models()).await?;
    let parent = create_parent(&sessions, &work, "主会话", PermissionMode::Auto).await?;
    assert!(!coord.mcp_for_session(&parent).is_empty());

    // 授权改为一个未注册驱动的厂商：探测得不到结果，属瞬时失败，必须保留 mesh_team。
    let unprobed = BTreeMap::from([(ProviderKind::Codex, vec!["gpt-x".to_owned()])]);
    store
        .set_meta(
            "delegated_models",
            &serde_json::to_string(&unprobed).map_err(err)?,
        )
        .await
        .map_err(err)?;
    assert!(coord.refresh_delegation().await, "探测无结果时不得误拆授权");
    assert!(!coord.mcp_for_session(&parent).is_empty());

    // 真正撤销授权仍应关闭。
    store
        .set_meta("delegated_models", "{}")
        .await
        .map_err(err)?;
    assert!(!coord.refresh_delegation().await);
    assert!(coord.mcp_for_session(&parent).is_empty());
    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}
