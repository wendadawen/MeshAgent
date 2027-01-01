//! 协作加固：子会话列表只返回最近轮次、事件滞后后补挂唤醒、授权探测瞬时失败保留状态。

use std::collections::BTreeMap;
use std::time::Duration;

use mesh_protocol::{PermissionMode, ProviderKind};
use serde_json::json;

use super::{
    count_system_turns, err, make_harness, wait_question_request, wait_turn_done,
    wait_turn_finished,
};
use crate::sessions::{CreateChildParams, CreateSessionParams, PendingCollabQuestion};
use crate::team::events::recover_after_lag;
use crate::team::prompts::format_question_wake_prompt;

#[tokio::test]
async fn list_children_returns_only_recent_turns_with_total() -> Result<(), String> {
    let h = make_harness(Duration::from_secs(30)).await?;
    h.grant_mock_fast().await?;
    let parent = h.create_parent("主会话", PermissionMode::Auto).await?;
    let mut rx = h.manager.subscribe();

    let (child, _) = h.spawn_mock_child(&parent.id, "多轮子会话", "首轮").await?;
    wait_turn_finished(&mut rx, &child, None).await?;
    for round in 0..22 {
        let args = json!({ "child_id": child, "message": format!("第 {round} 轮") });
        // 上一轮刚结束时子会话可能还在收尾，短暂重试直至可派发。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while let Err(reason) = h
            .coord
            .call_tool(&parent.id, "mesh_team_send_to_child", &args)
            .await
        {
            if tokio::time::Instant::now() >= deadline {
                return Err(reason);
            }
            tokio::task::yield_now().await;
        }
        wait_turn_finished(&mut rx, &child, None).await?;
    }

    let listed = h
        .call_json(&parent.id, "mesh_team_list_children", &json!({}))
        .await?;
    let entry = &listed["children"][0];
    assert_eq!(entry["total_turns"], 23);
    let turns = entry["turns"].as_array().ok_or("缺少 turns")?;
    assert_eq!(turns.len(), 20, "每个子会话只返回最近 20 轮");
    assert_eq!(turns[0]["round"], 4);
    assert_eq!(turns[19]["round"], 23);
    Ok(())
}

#[tokio::test]
async fn lag_recovery_rewakes_pending_question_that_was_never_notified() -> Result<(), String> {
    let h = make_harness(Duration::from_secs(30)).await?;
    h.grant_mock_fast().await?;
    let parent = h.create_parent("主会话", PermissionMode::Auto).await?;
    let mut rx = h.manager.subscribe();

    let (child, _) = h
        .spawn_mock_child(&parent.id, "提问子会话", "[ask_question]")
        .await?;
    wait_question_request(&mut rx, &child, Some(true)).await?;
    // 首次事件驱动的唤醒：父会话跑一轮系统回合。
    wait_turn_done(&mut rx, &parent.id, false).await?;
    assert_eq!(count_system_turns(&h.manager, &parent.id).await?, 1);

    // 模拟事件订阅滞后丢失了通知：清空已唤醒记录，再按存储真源补挂。
    crate::util::lock_unpoisoned(&h.coord.questions)
        .notified
        .clear();
    recover_after_lag(&h.coord).await;
    wait_turn_done(&mut rx, &parent.id, false).await?;
    assert_eq!(
        count_system_turns(&h.manager, &parent.id).await?,
        2,
        "滞后补挂应对仍待决的提问重新唤醒父会话"
    );
    Ok(())
}

#[tokio::test]
async fn refresh_keeps_previous_state_when_probe_gives_no_result() -> Result<(), String> {
    let h = make_harness(Duration::from_secs(30)).await?;
    h.grant_mock_fast().await?;
    let parent = h.create_parent("主会话", PermissionMode::Auto).await?;
    assert!(!h.coord.mcp_for_session(&parent).is_empty());

    // 授权改为一个未注册驱动的厂商：探测得不到结果，属瞬时失败，必须保留 mesh_team。
    let unprobed = BTreeMap::from([(ProviderKind::Codex, vec!["gpt-x".to_owned()])]);
    h.hub.set_delegated(unprobed).await?;
    assert!(
        h.coord.refresh_delegation().await,
        "探测无结果时不得误拆授权"
    );
    assert!(!h.coord.mcp_for_session(&parent).is_empty());

    // 真正撤销授权仍应关闭。
    h.store
        .set_meta("delegated_models", "{}")
        .await
        .map_err(err)?;
    assert!(!h.coord.refresh_delegation().await);
    assert!(h.coord.mcp_for_session(&parent).is_empty());
    Ok(())
}

#[test]
fn question_wake_prompt_truncates_long_body_and_preserves_tail_instruction() {
    let long_prompt = format!("第一行\n{}\n结尾部分", "长".repeat(20_000));
    let item = PendingCollabQuestion {
        parent_id: "p1".into(),
        child_id: "c1".into(),
        child_title: "测试子会话".into(),
        request_id: "req-1".into(),
        prompt: long_prompt,
        deferred: false,
        created_at: 100,
    };
    let wake = format_question_wake_prompt(&item, 90);
    assert!(
        wake.chars().count() < 16_000,
        "唤醒提示不得触及 16k 截断上限"
    );
    assert!(wake.contains("第一行\n"), "应保留问题多行结构");
    assert!(
        wake.contains("mesh_team_decide_request") && wake.contains("90 秒内未处理将自动上报给人"),
        "末尾工具调用与超时指令必须完整保留: {wake}"
    );
}

#[tokio::test]
async fn spawn_child_resolves_relative_cwd_against_parent_and_stores_canonical()
-> Result<(), String> {
    let h = make_harness(Duration::from_secs(30)).await?;
    h.grant_mock_fast().await?;
    let sub = h.work_dir.join("nested").join("pkg");
    tokio::fs::create_dir_all(&sub).await.map_err(err)?;
    let expected_canonical = tokio::fs::canonicalize(&sub)
        .await
        .map_err(err)?
        .to_string_lossy()
        .into_owned();

    let parent = h.create_parent("主会话", PermissionMode::Auto).await?;
    let mut rx = h.manager.subscribe();
    let parsed = h
        .call_json(
            &parent.id,
            "mesh_team_spawn_child",
            &json!({
                "provider": "mock",
                "model": "mock-fast",
                "task": "测试相对目录",
                "cwd": "./nested/pkg"
            }),
        )
        .await?;
    let child_id = parsed["child_id"].as_str().ok_or("缺少 child_id")?;
    wait_turn_finished(&mut rx, child_id, None).await?;
    assert_eq!(parsed["cwd"].as_str(), Some(expected_canonical.as_str()));
    let stored = h
        .store
        .get_session(child_id)
        .await
        .map_err(err)?
        .ok_or("缺少子会话落盘记录")?;
    assert_eq!(stored.cwd.as_deref(), Some(expected_canonical.as_str()));

    // 相对路径逃逸到数据目录必须被拒。
    assert!(
        h.coord
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &json!({
                    "provider": "mock",
                    "model": "mock-fast",
                    "task": "越界目录",
                    "cwd": "../data"
                }),
            )
            .await
            .is_err()
    );

    // 无项目父会话传入相对路径必须拒绝，避免相对 Hub 进程工作目录解析。
    let no_proj = h
        .manager
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: Some("mock-fast".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            title: Some("无项目父".into()),
            permission: Some(PermissionMode::Auto),
        })
        .await
        .map_err(err)?;
    assert!(
        h.coord
            .call_tool(
                &no_proj.id,
                "mesh_team_spawn_child",
                &json!({
                    "provider": "mock",
                    "model": "mock-fast",
                    "task": "无项目相对路径",
                    "cwd": "./nested"
                }),
            )
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn spawn_child_allows_over_64_completed_and_caps_concurrent_running_dynamically()
-> Result<(), String> {
    let h = make_harness(Duration::from_secs(30)).await?;
    h.grant_mock_fast().await?;
    assert_eq!(
        h.manager.max_running_children(),
        mesh_protocol::DEFAULT_MAX_RUNNING_CHILDREN as usize
    );
    let parent = h.create_parent("主会话", PermissionMode::Auto).await?;
    let mut rx = h.manager.subscribe();

    // 1. 构造 64 个历史已完成子会话（空闲态 + Done 协作轮次），第 65 次 spawn 必须正常放行。
    for idx in 0..64 {
        let child = h
            .manager
            .create_child_session(CreateChildParams {
                id: uuid::Uuid::new_v4().to_string(),
                parent_id: parent.id.clone(),
                title: format!("历史子{idx}"),
                provider: ProviderKind::Mock,
                model: "mock-fast".into(),
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                cwd: parent.cwd.clone(),
                permission: PermissionMode::Auto,
            })
            .await
            .map_err(err)?;
        h.store
            .upsert_collab_turn(&mesh_protocol::CollabTurn {
                turn_id: format!("hist-{idx}"),
                parent_id: parent.id.clone(),
                child_id: child.id,
                round: 1,
                status: mesh_protocol::CollabTurnStatus::Done,
                start_seq: Some(1),
                end_seq: Some(2),
                summary: None,
                error: None,
                handled_at: Some(10),
                created_at: 5,
                finished_at: Some(10),
            })
            .await
            .map_err(err)?;
    }
    let (child65, _) = h.spawn_mock_child(&parent.id, "第65子", "正常执行").await?;
    wait_turn_finished(&mut rx, &child65, None).await?;

    // 2. 默认上限 32：同时拉起 32 个运行中/待提问子会话，第 33 个被拦截；调高至 33 立即放行，停掉 1 个释放名额。
    let mut running_ids = Vec::new();
    for idx in 0..32 {
        let (cid, _) = h
            .spawn_mock_child(&parent.id, &format!("并发子{idx}"), "[ask_question]")
            .await?;
        wait_question_request(&mut rx, &cid, Some(true)).await?;
        running_ids.push(cid);
    }
    let cap_err = h
        .spawn_mock_child(&parent.id, "第33并发子", "应被拒")
        .await
        .err()
        .ok_or("第 33 个并发运行子会话应被默认上限 32 拒绝")?;
    assert!(cap_err.contains("上限 32"), "应提示默认上限 32: {cap_err}");

    h.manager.set_max_running_children(33);
    let (cid33, _) = h
        .spawn_mock_child(&parent.id, "调高后第33子", "[ask_question]")
        .await?;
    wait_question_request(&mut rx, &cid33, Some(true)).await?;
    let cap34_err = h
        .spawn_mock_child(&parent.id, "第34并发子", "应被拒")
        .await
        .err()
        .ok_or("第 34 个并发运行子会话应被动态上限 33 拒绝")?;
    assert!(
        cap34_err.contains("上限 33"),
        "应提示新上限 33: {cap34_err}"
    );

    h.coord
        .call_tool(
            &parent.id,
            "mesh_team_stop_child",
            &json!({ "child_id": running_ids[0] }),
        )
        .await?;
    wait_turn_finished(&mut rx, &running_ids[0], None).await?;
    let (child_after_stop, _) = h
        .spawn_mock_child(&parent.id, "释放后新子", "释放后放行")
        .await?;
    wait_turn_finished(&mut rx, &child_after_stop, None).await?;

    h.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn spawn_child_inherits_model_default_thinking_when_omitted_and_respects_explicit_false()
-> Result<(), String> {
    let h = make_harness(Duration::from_secs(30)).await?;
    h.set_delegated(super::mock_delegation_map(&["mock-pro"]))
        .await?;
    let parent = h.create_parent("默认思考父", PermissionMode::Auto).await?;
    let mut rx = h.manager.subscribe();

    let inherited = h
        .call_json(
            &parent.id,
            "mesh_team_spawn_child",
            &json!({
                "provider": "mock",
                "model": "mock-pro",
                "task": "省略 thinking 应继承默认开启"
            }),
        )
        .await?;
    let child_default = inherited["child_id"].as_str().ok_or("缺少 child_id")?;
    wait_turn_finished(&mut rx, child_default, None).await?;
    assert!(
        h.manager
            .get_session(child_default)
            .await
            .map_err(err)?
            .thinking,
        "省略 thinking 时应继承 mock-pro 的 default_thinking = true"
    );

    let disabled = h
        .call_json(
            &parent.id,
            "mesh_team_spawn_child",
            &json!({
                "provider": "mock",
                "model": "mock-pro",
                "task": "显式关闭 thinking",
                "thinking": false
            }),
        )
        .await?;
    let child_off = disabled["child_id"].as_str().ok_or("缺少 child_id")?;
    wait_turn_finished(&mut rx, child_off, None).await?;
    assert!(
        !h.manager
            .get_session(child_off)
            .await
            .map_err(err)?
            .thinking,
        "显式传入 thinking = false 时必须关闭思考模式"
    );

    h.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn concurrent_child_completion_prioritizes_unnotified_question_over_continue()
-> Result<(), String> {
    use super::{TestHub, make_manual_coordinator, wait_session_ev};
    use crate::team::events::on_turn_finished;
    use mesh_protocol::{Event, TurnKind};
    use mesh_providers::{MockDriver, SessionDriver};
    use std::sync::Arc;

    let hub = TestHub::with_drivers(
        "team-q-prio",
        vec![Arc::new(MockDriver::new()) as Arc<dyn SessionDriver>],
    )
    .await?;
    let coord = make_manual_coordinator(&hub, Duration::from_secs(30)).await?;
    let parent = hub
        .create_session(
            ProviderKind::Mock,
            Some("mock-fast"),
            Some("优先提问父"),
            Some(PermissionMode::Auto),
        )
        .await?;
    let mut rx = hub.manager.subscribe();

    let (done_child, done_turn) =
        super::spawn_mock_child(&coord, &parent.id, "完工子", "quick").await?;
    wait_turn_finished(&mut rx, &done_child, None).await?;
    let (q_child, _) =
        super::spawn_mock_child(&coord, &parent.id, "提问子", "[ask_question]").await?;
    let q = wait_question_request(&mut rx, &q_child, Some(true)).await?;

    // 子会话完成回调先到达 try_continue_parent 时，必须优先唤醒尚未通知的待决子提问。
    on_turn_finished(&coord, &done_child, &done_turn, true).await;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(
            ev,
            Event::TurnStarted {
                kind: TurnKind::System,
                ..
            }
        )
    })
    .await?;
    let mut wake_text = String::new();
    loop {
        let ev = wait_session_ev(&mut rx, &parent.id, |ev| {
            matches!(ev, Event::TextDelta { .. } | Event::TurnFinished { .. })
        })
        .await?;
        match ev.event {
            Event::TextDelta { text } => wake_text.push_str(&text),
            Event::TurnFinished { ok: true, .. } => break,
            other => return Err(format!("意外事件: {other:?}")),
        }
    }
    assert!(
        wake_text.contains(&q.id) && wake_text.contains("mesh_team_decide_request"),
        "应优先唤醒待决子提问而非被续跑抢占，实际: {wake_text}"
    );
    assert_eq!(
        hub.manager
            .list_collab_turns(&parent.id, Some(&done_child), true)
            .await
            .map_err(err)?
            .len(),
        1,
        "完工轮次应保留未处理，待提问回合结束后再合并交付"
    );
    coord.shutdown();
    hub.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn lag_recovery_escalates_already_notified_question_for_error_parent_and_keeps_concurrent_keys()
-> Result<(), String> {
    use super::{TestHub, make_manual_coordinator, question_lifecycle, wait_session_ev};
    use mesh_protocol::{Event, SessionStatus};
    use std::collections::HashSet;
    use std::sync::Arc;
    use tokio::sync::Notify;

    let release = Arc::new(Notify::new());
    let hub = TestHub::with_drivers(
        "team-lag-err",
        vec![question_lifecycle::scripted_mock_driver(Arc::clone(
            &release,
        ))],
    )
    .await?;
    let coord = make_manual_coordinator(&hub, Duration::from_secs(30)).await?;
    let parent = hub
        .create_session(
            ProviderKind::Mock,
            Some("mock-fast"),
            Some("出错父会话"),
            Some(PermissionMode::Auto),
        )
        .await?;
    let mut rx = hub.manager.subscribe();

    // 1. 差集裁剪校验：查询真源期间并发新增的 Q2 绝不被 prev_keys \ active_keys 误删。
    let stale_key = ("c-old".to_owned(), "q-old".to_owned(), 1i64);
    let fresh_key = ("c-new".to_owned(), "q-new".to_owned(), 2i64);
    {
        let mut q = crate::util::lock_unpoisoned(&coord.questions);
        q.notified.insert(stale_key.clone());
        q.armed.insert(stale_key.clone(), (1, None));
    }
    let prev = coord.snapshot_question_keys();
    {
        let mut q = crate::util::lock_unpoisoned(&coord.questions);
        q.notified.insert(fresh_key.clone());
        q.armed.insert(fresh_key.clone(), (2, None));
    }
    coord.retain_notified_questions(&prev, &HashSet::new());
    {
        let q = crate::util::lock_unpoisoned(&coord.questions);
        assert!(!q.notified.contains(&stale_key));
        assert!(!q.armed.contains_key(&stale_key));
        assert!(q.notified.contains(&fresh_key));
        assert!(q.armed.contains_key(&fresh_key));
    }

    // 2. 已通知过的待决提问，若滞后期间父会话真实失败转为 Error，补扫必须直接上报给人并清理去重键。
    let (child_id, _) =
        super::spawn_mock_child(&coord, &parent.id, "滞后提问子", "[ask_question]").await?;
    let q = wait_question_request(&mut rx, &child_id, Some(true)).await?;
    let q_key = (child_id.clone(), q.id.clone(), q.created_at);
    crate::util::lock_unpoisoned(&coord.questions)
        .notified
        .insert(q_key.clone());
    hub.manager
        .send_message(&parent.id, "[fail_on_signal]", Vec::new(), false)
        .await
        .map_err(err)?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnStarted { .. })
    })
    .await?;
    release.notify_one();
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: false, .. })
    })
    .await?;
    assert_eq!(
        hub.manager
            .get_session(&parent.id)
            .await
            .map_err(err)?
            .status,
        SessionStatus::Error
    );

    recover_after_lag(&coord).await;
    wait_session_ev(
        &mut rx,
        &child_id,
        |ev| matches!(ev, Event::RequestEscalated { request_id } if request_id == &q.id),
    )
    .await?;
    assert!(
        !crate::util::lock_unpoisoned(&coord.questions)
            .notified
            .contains(&q_key)
    );
    assert!(
        hub.manager
            .list_collab_pending_questions(Some(&parent.id))
            .await
            .is_empty()
    );

    // 3. 已通知过的待决提问，若滞后期间空闲父会话处于 auto_continue_paused，补扫同样必须直通上报给人。
    let paused_parent = hub
        .create_session(
            ProviderKind::Mock,
            Some("mock-fast"),
            Some("暂停父会话"),
            Some(PermissionMode::Auto),
        )
        .await?;
    let (paused_child, _) =
        super::spawn_mock_child(&coord, &paused_parent.id, "暂停提问子", "[ask_question]").await?;
    let pq = wait_question_request(&mut rx, &paused_child, Some(true)).await?;
    let pq_key = (paused_child.clone(), pq.id.clone(), pq.created_at);
    crate::util::lock_unpoisoned(&coord.questions)
        .notified
        .insert(pq_key.clone());
    hub.store
        .set_auto_continue_paused(&paused_parent.id, true)
        .await
        .map_err(err)?;

    recover_after_lag(&coord).await;
    wait_session_ev(
        &mut rx,
        &paused_child,
        |ev| matches!(ev, Event::RequestEscalated { request_id } if request_id == &pq.id),
    )
    .await?;
    assert!(
        !crate::util::lock_unpoisoned(&coord.questions)
            .notified
            .contains(&pq_key)
    );
    assert!(
        hub.manager
            .list_collab_pending_questions(Some(&paused_parent.id))
            .await
            .is_empty()
    );

    coord.shutdown();
    hub.manager.shutdown_all().await;
    Ok(())
}
