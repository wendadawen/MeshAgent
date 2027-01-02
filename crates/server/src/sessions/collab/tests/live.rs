//! `Event::CollabTurnUpdated` 实时增量、顺序一致、状态脱敏、断线补齐与隔离边界测试。

use std::collections::HashMap;

use mesh_protocol::{
    CollabChild, CollabTurn,
    CollabTurnStatus::{self, Done, Error, Running},
    Event, EventEnvelope, PermissionMode, TurnKind,
};
use tokio::sync::broadcast::Receiver;
use uuid::Uuid;

use super::{
    CollabHarness, TestResult, batch_prompt, create_child, create_parent_and_child, set_delegated,
    setup, wait_event, wait_turn_finished,
};
use crate::sessions::SessionError;
use crate::sessions::collab::CollabTurnOutput;
use crate::sessions::test_support::mock_delegation_map;

/// 共享主会话、测试夹具与事件订阅，减少多场景重复样板。
struct LiveCtx {
    h: CollabHarness,
    parent: String,
    rx: Receiver<EventEnvelope>,
}

impl LiveCtx {
    async fn new(child_title: &str) -> TestResult<(Self, String)> {
        let h = setup().await?;
        set_delegated(&h, mock_delegation_map(&["mock-a"])).await?;
        let (parent, child) = create_parent_and_child(&h, child_title).await?;
        let rx = h.manager.subscribe();
        Ok((Self { h, parent, rx }, child))
    }

    async fn add_child(&self, title: &str) -> TestResult<String> {
        create_child(&self.h, &self.parent, title, "mock-a", PermissionMode::Auto).await
    }

    async fn seq(&self) -> TestResult<u64> {
        Ok(self.h.store.latest_seq().await?)
    }

    async fn events_since(&self, seq: u64) -> TestResult<Vec<EventEnvelope>> {
        Ok(self.h.store.list_events_since(seq, 500).await?)
    }

    /// 收集实时广播直到满足条件，同时校验广播序号严格递增。
    async fn collect_until(
        &mut self,
        mut pred: impl FnMut(&EventEnvelope) -> bool,
    ) -> TestResult<Vec<EventEnvelope>> {
        let (mut out, mut prev_seq) = (Vec::new(), 0u64);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                match self.rx.recv().await {
                    Ok(env) => {
                        assert!(env.seq > prev_seq, "广播序号必须严格递增");
                        prev_seq = env.seq;
                        let matched = pred(&env);
                        out.push(env);
                        if matched {
                            return Ok::<_, Box<dyn std::error::Error>>(out);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(err) => return Err(err.into()),
                }
            }
        })
        .await?
    }

    fn collab_events<'a>(&self, events: &'a [EventEnvelope]) -> Vec<&'a CollabTurn> {
        events
            .iter()
            .filter_map(|env| match &env.event {
                Event::CollabTurnUpdated { turn } => {
                    assert_eq!(env.session_id.as_deref(), Some(self.parent.as_str()));
                    Some(turn)
                }
                _ => None,
            })
            .collect()
    }

    async fn collab_since(&self, seq: u64) -> TestResult<Vec<CollabTurn>> {
        let evs = self.events_since(seq).await?;
        Ok(self.collab_events(&evs).into_iter().cloned().collect())
    }

    async fn children(&self) -> TestResult<Vec<CollabChild>> {
        Ok(self.h.manager.list_collab_children(&self.parent).await?)
    }

    async fn read_turn(
        &self,
        cid: &str,
        tid: Option<&str>,
    ) -> Result<CollabTurnOutput, SessionError> {
        self.h
            .manager
            .read_collab_turn(&self.parent, cid, tid, None)
            .await
    }

    async fn turn_events(
        &self,
        cid: &str,
        tid: &str,
        since: Option<u64>,
    ) -> TestResult<Vec<EventEnvelope>> {
        Ok(self
            .h
            .manager
            .list_collab_turn_events(&self.parent, cid, tid, since, 100)
            .await?
            .0)
    }

    async fn dispatch(
        &mut self,
        cid: &str,
        prompt: &str,
        status: CollabTurnStatus,
    ) -> TestResult<String> {
        let tid = Uuid::new_v4();
        let tid_str = tid.to_string();
        self.h
            .manager
            .dispatch_collab_turn(&self.parent, cid, tid, prompt)
            .await?;
        wait_event(&mut self.rx, |e| {
            matches!(&e.event, Event::CollabTurnUpdated { turn } if turn.turn_id == tid_str && turn.status == status)
        })
        .await?;
        Ok(tid_str)
    }

    async fn send_direct(&mut self, sid: &str, text: &str) -> TestResult<u64> {
        self.h
            .manager
            .send_message(sid, text, Vec::new(), false)
            .await?;
        Ok(wait_turn_finished(&mut self.rx, sid, None).await?.seq)
    }

    async fn continue_once(&mut self, expected: usize) -> TestResult {
        let merged = self
            .h
            .manager
            .try_collab_continue_batch(&self.parent, |items| batch_prompt("merged", items))
            .await?;
        assert_eq!(merged.len(), expected);
        let parent = &self.parent;
        wait_event(&mut self.rx, |e| {
            e.session_id.as_deref() == Some(parent.as_str())
                && matches!(
                    e.event,
                    Event::TurnStarted {
                        kind: TurnKind::System,
                        ..
                    }
                )
        })
        .await?;
        wait_turn_finished(&mut self.rx, &self.parent, None).await?;
        assert!(
            self.h
                .manager
                .try_collab_continue_batch(&self.parent, |items| batch_prompt("no-rewake", items))
                .await?
                .is_empty()
        );
        Ok(())
    }
}

#[tokio::test]
async fn live_events_and_list_snapshots_strip_payloads_while_turn_read_keeps_error() -> TestResult {
    let (mut ctx, child_id) = LiveCtx::new("实时子").await?;
    let base_seq = ctx.seq().await?;

    // 1. 开始与成功终态紧随子事件同锁按序落盘广播。
    let t_done = Uuid::new_v4();
    let t_done_str = t_done.to_string();
    ctx.h
        .manager
        .dispatch_collab_turn(&ctx.parent, &child_id, t_done, "SECRET_BODY_ALPHA")
        .await?;
    let batch = ctx
        .collect_until(|e| {
            matches!(&e.event, Event::CollabTurnUpdated { turn } if turn.turn_id == t_done_str && turn.status == Done)
        })
        .await?;
    let started = batch
        .iter()
        .find(|e| matches!(&e.event, Event::TurnStarted { turn_id, .. } if turn_id == &t_done_str))
        .ok_or("缺少 TurnStarted")?;
    let running = batch
        .iter()
        .find(|e| matches!(&e.event, Event::CollabTurnUpdated { turn } if turn.turn_id == t_done_str && turn.status == Running))
        .ok_or("缺少 Running 事件")?;
    let finished = batch
        .iter()
        .find(|e| matches!(&e.event, Event::TurnFinished { turn_id, .. } if turn_id == &t_done_str))
        .ok_or("缺少 TurnFinished")?;
    assert_eq!(running.seq, started.seq + 1);
    assert_eq!(batch.last().ok_or("缺少 Done 事件")?.seq, finished.seq + 1);

    // 2. 人工直聊不发 CollabTurnUpdated；失败轮实时事件与列表快照不带原始错误，按轮读取仍可看详情。
    let seq_before_direct = ctx.seq().await?;
    ctx.send_direct(&child_id, "HUMAN_PRIVATE_SECRET").await?;
    assert!(ctx.collab_since(seq_before_direct).await?.is_empty());

    let t_fail = ctx.dispatch(&child_id, "[FAIL]", Error).await?;
    let t_run = ctx.dispatch(&child_id, "[HOLD]", Running).await?;

    // 3. 精确处理回执：去重、忽略 Running/未知 ID、幂等重调不重复推送。
    let seq_before_mark = ctx.seq().await?;
    let ids = [
        t_done_str.clone(),
        t_done_str.clone(),
        t_run,
        "missing".into(),
    ];
    assert_eq!(
        ctx.h
            .manager
            .mark_collab_turns_handled(&ctx.parent, &ids)
            .await?,
        1
    );
    wait_event(&mut ctx.rx, |e| {
        matches!(&e.event, Event::CollabTurnUpdated { turn } if turn.turn_id == t_done_str && turn.handled_at.is_some())
    })
    .await?;
    assert_eq!(
        ctx.h
            .manager
            .mark_collab_turns_handled(&ctx.parent, std::slice::from_ref(&t_done_str))
            .await?,
        0
    );
    assert_eq!(ctx.collab_since(seq_before_mark).await?.len(), 1);

    // 4. 实时事件与列表快照均不含 原始 error 字符串；授权按轮读取与事件回放保留错误详情。
    for turn in ctx.collab_since(base_seq).await? {
        assert!(turn.error.is_none());
        let raw = serde_json::to_string(&turn)?;
        assert!(!raw.contains("\"summary\""));
        assert!(!raw.contains("SECRET_BODY_ALPHA") && !raw.contains("子任务执行失败"));
    }
    let listed = ctx
        .h
        .manager
        .list_collab_turns(&ctx.parent, Some(&child_id), false)
        .await?;
    let children = ctx.children().await?;
    for turn in listed.iter().chain(children[0].turns.iter()) {
        assert!(turn.error.is_none());
        assert!(serde_json::to_value(turn)?.get("summary").is_none());
    }
    assert_eq!(
        ctx.read_turn(&child_id, Some(&t_fail))
            .await?
            .error
            .as_deref(),
        Some("子任务执行失败")
    );
    let fail_evs = ctx.turn_events(&child_id, &t_fail, None).await?;
    assert!(fail_evs.iter().any(|e| matches!(
        &e.event,
        Event::TurnFinished { turn_id, error: Some(err), .. }
            if turn_id == &t_fail && err.detail == "子任务执行失败"
    )));
    Ok(())
}

#[tokio::test]
async fn catchup_restores_snapshot_keeps_legacy_and_blocks_post_detach_leak() -> TestResult {
    let (mut ctx, c1) = LiveCtx::new("补齐子1").await?;
    let c2 = ctx.add_child("补齐子2").await?;
    let since_seq = ctx.seq().await?;

    // 1. 断线期间完成 Done + Error 两轮并保留 1 轮运行中，合并续跑只触发 1 次。
    for (text, want) in [("part-one", Done), ("[FAIL]", Error)] {
        ctx.dispatch(&c1, text, want).await?;
    }
    let t_hold = Uuid::new_v4();
    ctx.h
        .manager
        .dispatch_collab_turn(&ctx.parent, &c2, t_hold, "[HOLD]")
        .await?;
    wait_event(&mut ctx.rx, |e| {
        e.session_id.as_deref() == Some(c2.as_str())
            && matches!(&e.event, Event::TextDelta { text } if text.contains("before-detach"))
    })
    .await?;
    ctx.continue_once(2).await?;

    // 2. 断线补齐折叠后与权威快照 list_collab_children 完全一致。
    let folded: HashMap<String, CollabTurn> = ctx
        .collab_since(since_seq)
        .await?
        .into_iter()
        .map(|t| (t.turn_id.clone(), t))
        .collect();
    let snapshot: HashMap<String, CollabTurn> = ctx
        .children()
        .await?
        .into_iter()
        .flat_map(|c| c.turns)
        .map(|t| (t.turn_id.clone(), t))
        .collect();
    assert_eq!(folded, snapshot);

    // 3. 终止运行中的子会话并验证旧版已归档记录可从快照只读还原，读取不写新事件。
    ctx.h
        .manager
        .interrupt_owned_child(&ctx.parent, &c2)
        .await?;
    wait_turn_finished(&mut ctx.rx, &c2, Some(&t_hold.to_string())).await?;
    let legacy_id = ctx.add_child("旧归档子").await?;
    let mut legacy = ctx.h.manager.get_session(&legacy_id).await?;
    legacy.archived = true;
    ctx.h.store.save_session(&legacy).await?;
    let seq_before_read = ctx.seq().await?;
    assert!(
        ctx.children()
            .await?
            .iter()
            .any(|c| c.child_id == legacy_id && c.archived)
    );
    assert!(ctx.events_since(seq_before_read).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn collab_turn_updated_never_enters_chat_user_messages_or_rewakes() -> TestResult {
    let (mut ctx, child_id) = LiveCtx::new("隔离验证子").await?;
    let parent_id = ctx.parent.clone();

    ctx.send_direct(&parent_id, "hello-parent").await?;
    let _tid = ctx.dispatch(&child_id, "child-work", Done).await?;
    ctx.continue_once(1).await?;

    let detail = ctx
        .h
        .manager
        .get_session_detail(&parent_id, Some(200))
        .await?;
    assert_eq!(ctx.collab_events(&detail.events).len(), 3);
    let user_msgs: Vec<&str> = detail
        .events
        .iter()
        .filter_map(|e| match &e.event {
            Event::UserMessage { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(user_msgs, vec!["hello-parent"]);
    Ok(())
}

#[tokio::test]
async fn read_collab_turn_filters_rollback_in_desc_and_guards_running_next_turn() -> TestResult {
    let (ctx, child_id) = LiveCtx::new("读取边界子").await?;
    let child = ctx.h.manager.get_session(&child_id).await?;

    // 1) 回滚草稿字数超过 char_limit 时，倒序过滤先消掉草稿，不得挤出已提交前缀。
    let saved = ctx
        .h
        .store
        .save_session_events(
            &child,
            vec![
                Event::TurnStarted {
                    turn_id: "t-rb".into(),
                    kind: TurnKind::Chat,
                },
                Event::TextDelta {
                    text: "COMMITTED.".into(),
                },
                Event::TextDelta {
                    text: "DRAFT_1234567890".into(),
                },
                Event::StreamRollback {
                    channel: mesh_protocol::StreamChannel::Text,
                    chars: 16,
                },
                Event::TextDelta {
                    text: "END_DROP".into(),
                },
                Event::StreamRollback {
                    channel: mesh_protocol::StreamChannel::Text,
                    chars: 5,
                },
                Event::TurnFinished {
                    turn_id: "t-rb".into(),
                    ok: true,
                    interrupted: false,
                    error: None,
                    duration_ms: 10,
                    wait_ms: 0,
                    model: None,
                    provider: None,
                    usage: None,
                    suppress_notify: false,
                    git_base_sha: None,
                    git_head_sha: None,
                    unseen_steers: Vec::new(),
                },
            ],
        )
        .await?;
    let rb_turn = CollabTurn {
        turn_id: "t-rb".into(),
        parent_id: ctx.parent.clone(),
        child_id: child_id.clone(),
        round: 1,
        status: Done,
        start_seq: Some(saved[0].seq),
        end_seq: saved.last().map(|e| e.seq),
        error: None,
        handled_at: None,
        created_at: 1,
        finished_at: Some(2),
    };
    ctx.h.store.upsert_collab_turn(&rb_turn).await?;
    let out = ctx
        .h
        .manager
        .read_collab_turn(&ctx.parent, &child_id, Some("t-rb"), Some(15))
        .await?;
    assert_eq!(out.text, "COMMITTED.END");
    assert!(!out.truncated);

    // 2) end_seq 未知时并发开启的下一轮写出超过 256 事件：提前 break 前须核对区间边界，绝不串入下轮正文。
    let mut race_events = vec![
        Event::TurnStarted {
            turn_id: "t-run".into(),
            kind: TurnKind::Chat,
        },
        Event::TextDelta {
            text: "T1-ONLY-BODY".into(),
        },
        Event::TurnFinished {
            turn_id: "t-run".into(),
            ok: true,
            interrupted: false,
            error: None,
            duration_ms: 10,
            wait_ms: 0,
            model: None,
            provider: None,
            usage: None,
            suppress_notify: false,
            git_base_sha: None,
            git_head_sha: None,
            unseen_steers: Vec::new(),
        },
        Event::TurnStarted {
            turn_id: "t-next".into(),
            kind: TurnKind::Chat,
        },
    ];
    for i in 0..270 {
        race_events.push(Event::TextDelta {
            text: format!("NEXT-NOISE-{i}|"),
        });
    }
    let saved_race = ctx.h.store.save_session_events(&child, race_events).await?;
    let run_start = saved_race[0].seq;
    let running_turn = CollabTurn {
        turn_id: "t-run".into(),
        parent_id: ctx.parent.clone(),
        child_id: child_id.clone(),
        round: 2,
        status: Running,
        start_seq: Some(run_start),
        end_seq: None,
        error: None,
        handled_at: None,
        created_at: 3,
        finished_at: None,
    };
    let (text, truncated, _) = ctx
        .h
        .manager
        .collect_bounded_turn_text(&running_turn, run_start, None, 16)
        .await?;
    assert_eq!(text, "T1-ONLY-BODY");
    assert!(!truncated);
    Ok(())
}

#[tokio::test]
async fn finalize_and_archive_preserve_terminal_done_and_error_turns() -> TestResult {
    let (ctx, child_id) = LiveCtx::new("终态保留子").await?;
    let child_session = ctx.h.manager.get_session(&child_id).await?;
    let t_done = Uuid::new_v4().to_string();
    let t_err = Uuid::new_v4().to_string();
    let t_run = Uuid::new_v4().to_string();
    for (tid, round, status, finished_at) in [
        (&t_done, 1, Done, Some(10)),
        (&t_err, 2, Error, Some(20)),
        (&t_run, 3, Running, None),
    ] {
        ctx.h
            .store
            .upsert_collab_turn(&CollabTurn {
                turn_id: tid.clone(),
                parent_id: ctx.parent.clone(),
                child_id: child_id.clone(),
                round,
                status,
                start_seq: Some(1),
                end_seq: finished_at.map(|_| 2),
                error: (status == Error).then(|| "boom".into()),
                handled_at: None,
                created_at: round as i64,
                finished_at,
            })
            .await?;
    }

    for tid in [&t_done, &t_err] {
        let fin = crate::sessions::live::FinishedTurn {
            released_answer: None,
            receipts: Vec::new(),
            unseen_steers: Vec::new(),
            quiet: false,
            session: child_session.clone(),
            turn_id: tid.clone(),
            model_label: "mock".into(),
            provider: mesh_protocol::ProviderKind::Mock,
            duration_ms: 1,
            wait_ms: 0,
            rev: 1,
            emit_compact_boundary: false,
            git_base_sha: None,
        };
        let out = crate::sessions::turn::TurnOutcome {
            ok: false,
            interrupted: true,
            error: None,
            usage: None,
            git_base_sha: None,
            git_head_sha: None,
        };
        let live = ctx.h.manager.live_for(&child_id).await?;
        crate::sessions::collab::settle_turn_atomic(
            &ctx.h.manager.engine,
            &live,
            &fin,
            None,
            out,
            Some(crate::sessions::collab::CollabFinish {
                parent_id: &ctx.parent,
                force_handled: true,
            }),
        )
        .await?;
    }

    let (r_parent, r_child) = tokio::join!(
        ctx.h.manager.archive_session(&ctx.parent, true),
        ctx.h.manager.archive_owned_child(&ctx.parent, &child_id),
    );
    r_parent?;
    r_child?;

    let turns = ctx
        .h
        .store
        .list_collab_turns(&ctx.parent, Some(&child_id), false)
        .await?;
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[0].status, Done);
    assert!(turns[0].handled_at.is_some());
    assert_eq!(turns[1].status, Error);
    assert!(turns[1].handled_at.is_some());
    assert_eq!(turns[2].status, CollabTurnStatus::Interrupted);
    assert!(turns[2].handled_at.is_some());
    Ok(())
}
