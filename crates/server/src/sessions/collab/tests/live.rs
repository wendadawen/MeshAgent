//! `Event::CollabTurnUpdated` 实时增量、顺序一致、状态脱敏、断线补齐与隔离边界测试。

use std::collections::{BTreeMap, HashMap};

use mesh_protocol::{
    CollabChild, CollabTurn,
    CollabTurnStatus::{self, Done, Error, Running},
    Event, EventEnvelope, PermissionMode, ProviderKind, TurnKind,
};
use tokio::sync::broadcast::Receiver;
use uuid::Uuid;

use super::{
    CollabHarness, TestResult, create_child, create_parent_and_child, set_delegated, setup,
    wait_event, wait_turn_finished,
};
use crate::sessions::SessionError;
use crate::sessions::collab::CollabTurnOutput;
use crate::sessions::handoff_render::render_full_transcript;
use crate::storage::Store;

/// 共享主会话、测试夹具与事件订阅，减少多场景重复样板。
struct LiveCtx {
    h: CollabHarness,
    parent: String,
    rx: Receiver<EventEnvelope>,
}

impl LiveCtx {
    async fn new(child_title: &str) -> TestResult<(Self, String)> {
        let h = setup().await?;
        set_delegated(
            &h.store,
            BTreeMap::from([(ProviderKind::Mock, vec!["mock-a".into()])]),
        )
        .await?;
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
                let env = self.rx.recv().await?;
                assert!(env.seq > prev_seq, "广播序号必须严格递增");
                prev_seq = env.seq;
                let matched = pred(&env);
                out.push(env);
                if matched {
                    return Ok::<_, Box<dyn std::error::Error>>(out);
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
            .await?)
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
            .try_collab_continue(&self.parent, |items| format!("merged-{}", items.len()))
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
                .try_collab_continue(&self.parent, |_| "no-rewake".into())
                .await?
                .is_empty()
        );
        Ok(())
    }

    async fn seed_startless(
        &self,
        cid: &str,
        tid: &str,
        round: u32,
        status: CollabTurnStatus,
        end_seq: Option<u64>,
        error: Option<&str>,
    ) -> TestResult {
        let terminal = status != Running;
        self.h
            .store
            .upsert_collab_turn(&CollabTurn {
                turn_id: tid.into(),
                parent_id: self.parent.clone(),
                child_id: cid.into(),
                round,
                status,
                start_seq: None,
                end_seq,
                summary: None,
                error: error.map(str::to_owned),
                handled_at: terminal.then_some(100),
                created_at: 50,
                finished_at: terminal.then_some(100),
            })
            .await?;
        Ok(())
    }

    async fn assert_read_invalid(&self, cid: &str, tid: Option<&str>) {
        assert!(matches!(
            self.read_turn(cid, tid).await,
            Err(SessionError::InvalidInput(_))
        ));
    }

    async fn assert_replay(
        &self,
        cid: &str,
        tid: &str,
        cutoff: u64,
        has: &str,
        lacks: &str,
    ) -> TestResult {
        let replay = self.turn_events(cid, tid, None).await?;
        let json = serde_json::to_string(&replay)?;
        assert!(!replay.is_empty() && replay.iter().all(|e| e.seq <= cutoff));
        assert!(json.contains(has) && !json.contains(lacks));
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

    // 4. 实时事件与列表快照均不含 summary 或原始 error 字符串；授权按轮读取与事件回放保留错误详情。
    for turn in ctx.collab_since(base_seq).await? {
        assert_eq!((turn.summary.as_ref(), turn.error.as_ref()), (None, None));
        let raw = serde_json::to_string(&turn)?;
        assert!(!raw.contains("SECRET_BODY_ALPHA") && !raw.contains("子任务执行失败"));
    }
    let listed = ctx
        .h
        .manager
        .list_collab_turns(&ctx.parent, Some(&child_id), false)
        .await?;
    let children = ctx.children().await?;
    for turn in listed.iter().chain(children[0].turns.iter()) {
        assert_eq!((turn.summary.as_ref(), turn.error.as_ref()), (None, None));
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

    // 3. 脱离走现有 SessionUpdated，不重复推 CollabTurnUpdated，脱离后新内容零泄露。
    let seq_before_detach = ctx.seq().await?;
    assert_eq!(ctx.h.manager.detach_session(&c2).await?.parent_id, None);
    ctx.h.manager.interrupt_session(&c2).await?;
    wait_turn_finished(&mut ctx.rx, &c2, Some(&t_hold.to_string())).await?;
    ctx.send_direct(&c2, "POST_DETACH_SECRET").await?;

    let post_detach = ctx.events_since(seq_before_detach).await?;
    assert!(post_detach.iter().any(|e| {
        matches!(&e.event, Event::SessionUpdated { session } if session.id == c2 && session.parent_id.is_none())
    }));
    assert!(ctx.collab_events(&post_detach).is_empty());
    let snap_after = ctx.read_turn(&c2, None).await?;
    assert!(snap_after.detached && !snap_after.text.contains("POST_DETACH_SECRET"));

    // 4. 旧版已归档记录可从快照只读还原，读取不写新事件。
    let legacy_id = ctx.add_child("旧归档子").await?;
    let mut legacy = ctx.h.manager.get_session(&legacy_id).await?;
    legacy.archived = true;
    ctx.h.store.save_session(&legacy).await?;
    let seq_before_read = ctx.seq().await?;
    assert!(
        ctx.children()
            .await?
            .iter()
            .any(|c| c.child_id == legacy_id && c.archived && !c.detached)
    );
    assert!(ctx.events_since(seq_before_read).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn collab_turn_updated_never_enters_chat_handoff_history_or_rewake() -> TestResult {
    let (mut ctx, child_id) = LiveCtx::new("隔离验证子").await?;
    let parent_id = ctx.parent.clone();

    ctx.send_direct(&parent_id, "hello-parent").await?;
    let tid = ctx.dispatch(&child_id, "child-work", Done).await?;
    ctx.continue_once(1).await?;

    let detail = ctx
        .h
        .manager
        .get_session_detail(&parent_id, None, Some(200))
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

    let transcript = render_full_transcript(&detail.events);
    assert!(transcript.contains("hello-parent"));
    assert!(!transcript.contains(&tid) && !transcript.contains(&child_id));

    let latest = ctx.seq().await?;
    let dialogue = ctx
        .h
        .store
        .snapshot_dialogue(&parent_id, latest, latest + 1, 200)
        .await?;
    assert!(
        dialogue
            .iter()
            .all(|e| !matches!(e.event, Event::CollabTurnUpdated { .. }))
    );
    Ok(())
}

#[tokio::test]
async fn startless_turns_have_no_replay_and_detach_never_fabricates_history() -> TestResult {
    let (mut ctx, c_hist) = LiveCtx::new("缺起点子").await?;

    // 1. 仅有终点不能证明归属，直聊正文和错误不属于这一轮。
    ctx.send_direct(&c_hist, "LEGACY_DIRECT_SECRET").await?;
    let cutoff_hist = ctx.send_direct(&c_hist, "[FAIL]").await?;
    let legacy_tid = format!("legacy-history:{c_hist}");
    ctx.seed_startless(
        &c_hist,
        &legacy_tid,
        1,
        Error,
        Some(cutoff_hist),
        Some("LEGACY_STORED_ERR"),
    )
    .await?;
    ctx.send_direct(&c_hist, "AFTER_CUTOFF_SECRET").await?;
    for tid in [Some(legacy_tid.as_str()), None] {
        ctx.assert_read_invalid(&c_hist, tid).await;
    }
    assert!(
        ctx.turn_events(&c_hist, &legacy_tid, None)
            .await?
            .is_empty()
    );
    assert!(
        ctx.turn_events(&c_hist, &legacy_tid, Some(cutoff_hist))
            .await?
            .is_empty()
    );

    // 2. 同一子会话后续发起真实派工（含 start_seq）：正常轮次不受影响，缺起点的轮次仍不可读。
    let t_real = ctx.dispatch(&c_hist, "REAL_DISPATCH_BODY", Done).await?;
    let latest_read = ctx.read_turn(&c_hist, None).await?;
    assert_eq!(
        (latest_read.turn.turn_id.as_str(), latest_read.text.as_str()),
        (t_real.as_str(), "out:REAL_DISPATCH_BODY")
    );
    ctx.assert_read_invalid(&c_hist, Some(&legacy_tid)).await;
    assert!(
        ctx.turn_events(&c_hist, &legacy_tid, None)
            .await?
            .is_empty()
    );
    ctx.assert_replay(
        &c_hist,
        &t_real,
        ctx.seq().await?,
        "REAL_DISPATCH_BODY",
        "LEGACY_DIRECT_SECRET",
    )
    .await?;

    // 3. 仅直聊过的子会话脱离时不生成协作轮次，直聊仍归该会话。
    let c_det = ctx.add_child("仅直聊子").await?;
    ctx.send_direct(&c_det, "BEFORE_DETACH").await?;
    ctx.h.manager.detach_session(&c_det).await?;
    ctx.send_direct(&c_det, "AFTER_DETACH").await?;
    assert!(matches!(
        ctx.read_turn(&c_det, None).await,
        Err(SessionError::NotFound(_))
    ));
    assert!(
        ctx.children()
            .await?
            .iter()
            .all(|child| child.child_id != c_det)
    );
    let own = ctx
        .h
        .manager
        .get_session_detail(&c_det, None, Some(100))
        .await?;
    let transcript = render_full_transcript(&own.events);
    assert!(transcript.contains("BEFORE_DETACH") && transcript.contains("AFTER_DETACH"));

    // 4. 空起点空终点与 0 截止轮次：Agent 拒读，真人回看为空，绝不泄漏后来追加内容。
    let c_empty = ctx.add_child("空轮次子").await?;
    for (tid, round, end) in [
        ("legacy-empty-none", 1, None),
        ("legacy-empty-zero", 2, Some(0)),
    ] {
        ctx.seed_startless(&c_empty, tid, round, Done, end, None)
            .await?;
    }
    ctx.send_direct(&c_empty, "LATER_AFTER_EMPTY_SECRET")
        .await?;
    for tid in ["legacy-empty-none", "legacy-empty-zero"] {
        ctx.assert_read_invalid(&c_empty, Some(tid)).await;
        assert!(ctx.turn_events(&c_empty, tid, None).await?.is_empty());
    }

    // 5. 未启动的真实派工状态（Running + start_seq=None + end_seq=None）：保留状态且不泄漏先前直聊。
    let c_wait = ctx.add_child("未启动子").await?;
    ctx.send_direct(&c_wait, "PRE_DISPATCH_DIRECT").await?;
    ctx.seed_startless(&c_wait, "unstarted-real-turn", 1, Running, None, None)
        .await?;
    let waiting = ctx.read_turn(&c_wait, Some("unstarted-real-turn")).await?;
    assert_eq!(waiting.turn.status, Running);
    assert!(waiting.text.is_empty() && !waiting.truncated && waiting.error.is_none());
    assert!(!waiting.detached);
    assert!(
        ctx.turn_events(&c_wait, "unstarted-real-turn", None)
            .await?
            .is_empty()
    );
    Ok(())
}
