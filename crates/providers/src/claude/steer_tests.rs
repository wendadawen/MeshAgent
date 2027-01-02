//! 轮内插话：用内存双工对端按 CLI 实测的回执顺序回放。

use std::sync::Arc;

use mesh_protocol::PermissionMode;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::claude::conn::ClaudeState;
use crate::claude::conn::tests::spawn_activated_pump;
use crate::claude::session::ClaudeSession;
use crate::stdio::ndjson::NdjsonChannel;
use crate::test_support::{TestPeer, duplex_ndjson, recv_event};
use crate::traits::{DriverEvent, DriverSession, ProviderError, TurnInput};

struct Rig {
    state: Arc<ClaudeState>,
    channel: Arc<NdjsonChannel>,
    session: ClaudeSession,
    peer: TestPeer,
    events: UnboundedReceiver<DriverEvent>,
}

fn lifecycle(uuid: &str, state: &str) -> Value {
    json!({ "type": "command_lifecycle", "command_uuid": uuid, "state": state })
}

fn uuid_of(frame: &Value) -> String {
    assert_eq!(frame["type"], "user");
    frame["uuid"].as_str().expect("用户帧带 uuid").to_owned()
}

fn result(id: &str, input: u64, output: u64) -> Value {
    json!({ "type": "result", "subtype": "success", "uuid": id,
        "usage": { "input_tokens": input, "output_tokens": output } })
}

impl Rig {
    /// 开一轮；`receipts` 为假模拟没有 `command_lifecycle` 的旧版 CLI。
    async fn start(receipts: bool) -> Self {
        let (state, events) = ClaudeState::for_test(PermissionMode::Auto, None);
        let (channel, inbound, mut peer) = duplex_ndjson(16 * 1024);
        spawn_activated_pump(&state, &channel, inbound);
        state.channel.set(Arc::clone(&channel)).await;
        let session = ClaudeSession::from_state(Arc::clone(&state));
        session
            .send_turn(TurnInput::text("开始"))
            .await
            .expect("开轮");
        let opening = uuid_of(&peer.recv().await);
        if receipts {
            peer.send(&lifecycle(&opening, "started")).await;
        }
        let mut rig = Self {
            state,
            channel,
            session,
            peer,
            events,
        };
        rig.say("m1", "第一段").await;
        rig
    }

    /// 发一段正文并等它到达，同时保证此前的帧都已处理。
    async fn say(&mut self, id: &str, text: &str) {
        for event in [
            json!({ "type": "message_start", "message": { "id": id, "usage": { "input_tokens": 10 } } }),
            json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": text } }),
            json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" }, "usage": { "output_tokens": 5 } }),
            json!({ "type": "message_stop" }),
        ] {
            self.peer
                .send(&json!({ "type": "stream_event", "event": event }))
                .await;
        }
        while !matches!(recv_event(&mut self.events).await, DriverEvent::TextDelta { text: t } if t == text)
        {
        }
    }

    /// 发起插话并回 `queued`，返回它的 uuid。
    async fn steer(&mut self, text: &str) -> String {
        let input = TurnInput {
            delivery_id: Some(text.to_owned()),
            ..TurnInput::text(text)
        };
        let (sent, uuid) = tokio::join!(self.session.steer(&input), async {
            let uuid = uuid_of(&self.peer.recv().await);
            self.peer.send(&lifecycle(&uuid, "queued")).await;
            uuid
        });
        sent.expect("插话应成功");
        uuid
    }

    async fn finished(&mut self) -> (String, DriverEvent) {
        let mut text = String::new();
        loop {
            match recv_event(&mut self.events).await {
                DriverEvent::TextDelta { text: t } => text.push_str(&t),
                done @ DriverEvent::TurnFinished { .. } => return (text, done),
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn steer_seen_during_tool_keeps_single_result() {
    let mut rig = Rig::start(true).await;
    let uuid = rig.steer("补充").await;
    rig.peer.send(&lifecycle(&uuid, "started")).await;
    rig.peer.send(&result("r1", 10, 5)).await;
    let (_, done) = rig.finished().await;
    assert!(matches!(done, DriverEvent::TurnFinished { ok: true, .. }));
    assert!(matches!(
        rig.session.steer(&TurnInput::text("晚了")).await,
        Err(ProviderError::Unsupported(_))
    ));
}

#[tokio::test]
async fn steer_during_final_text_joins_both_segments() {
    let mut rig = Rig::start(true).await;
    let uuid = rig.steer("补充").await;
    rig.peer.send(&result("r1", 10, 5)).await;
    rig.peer.send(&lifecycle(&uuid, "started")).await;
    rig.say("m2", "第二段").await;
    assert!(rig.state.flags.is_active(), "续段做完前这一轮不结束");
    rig.peer.send(&result("r2", 20, 7)).await;
    rig.peer.send(&lifecycle(&uuid, "completed")).await;
    let (rest, done) = rig.finished().await;
    assert_eq!(rest, "", "正文不重复");
    let DriverEvent::TurnFinished {
        ok: true,
        usage: Some(usage),
        ..
    } = done
    else {
        panic!("应成功收尾: {done:?}");
    };
    assert_eq!((usage.input_tokens, usage.output_tokens), (30, 12));
    assert_eq!(usage.inferences.map(|list| list.len()), Some(2));
}

#[tokio::test]
async fn followup_text_starts_a_new_paragraph() {
    let mut rig = Rig::start(true).await;
    let uuid = rig.steer("补充").await;
    rig.peer.send(&result("r1", 10, 5)).await;
    rig.peer.send(&lifecycle(&uuid, "started")).await;
    rig.peer
        .send(&json!({ "type": "result", "subtype": "success", "uuid": "r2", "result": "第二段" }))
        .await;
    let (text, _) = rig.finished().await;
    assert_eq!(text, "\n\n第二段");
}

#[tokio::test]
async fn another_followup_segment_disarms_the_steer_timeout() {
    let mut rig = Rig::start(true).await;
    rig.steer("补充").await;
    rig.peer.send(&result("r1", 10, 5)).await;
    // 插话还在排队，CLI 先跑了别的续段。
    rig.peer
        .send(&json!({ "type": "system", "subtype": "init" }))
        .await;
    rig.say("m2", "别的续段").await;
    assert!(rig.state.steer_ledger().expire(1).is_none());
    assert!(rig.state.flags.is_active());
}

#[tokio::test]
async fn stop_cancels_queued_steer() {
    // 轮中停止与两段之间停止。
    for between_segments in [false, true] {
        let mut rig = Rig::start(true).await;
        let uuid = rig.steer("补充").await;
        if between_segments {
            let mut first = result("r1", 10, 5);
            first["modelUsage"] = json!({ "claude-sonnet": { "contextWindow": 200_000 } });
            rig.peer.send(&first).await;
            while !matches!(
                recv_event(&mut rig.events).await,
                DriverEvent::ContextUpdated { limit: Some(_), .. }
            ) {}
        }
        rig.session.interrupt().await.expect("停止");
        let frame = rig.peer.recv().await;
        assert_eq!(frame["request"]["subtype"], "interrupt");
        assert_eq!(frame["request"]["cancel_queued"], true);
        rig.peer.send(&lifecycle(&uuid, "cancelled")).await;
        if !between_segments {
            rig.peer
                .send(
                    &json!({ "type": "result", "uuid": "r1", "terminal_reason": "aborted_tools" }),
                )
                .await;
        }
        let (_, done) = rig.finished().await;
        assert!(matches!(
            done,
            DriverEvent::TurnFinished {
                interrupted: true,
                ..
            }
        ));
        assert!(!rig.channel.is_closed(), "撤掉后常驻进程保留");
    }
}

#[tokio::test]
async fn stop_leaves_only_the_unseen_steer_waiting() {
    let mut rig = Rig::start(true).await;
    let seen = rig.steer("甲").await;
    rig.peer.send(&lifecycle(&seen, "started")).await;
    let dropped = rig.steer("乙").await;
    rig.session.interrupt().await.expect("停止");
    rig.peer.send(&lifecycle(&dropped, "cancelled")).await;
    rig.peer
        .send(&json!({ "type": "result", "uuid": "r1", "terminal_reason": "aborted_tools" }))
        .await;
    let mut reports = Vec::new();
    loop {
        match recv_event(&mut rig.events).await {
            DriverEvent::SteerWaiting { id, waiting } => reports.push((id, waiting)),
            DriverEvent::TurnFinished { .. } => break,
            _ => {}
        }
    }
    let reports: Vec<_> = reports.iter().map(|(id, w)| (id.as_str(), *w)).collect();
    assert_eq!(reports, [("甲", true), ("甲", false), ("乙", true)]);
}

#[tokio::test]
async fn stop_closes_process_when_cli_keeps_the_steer() {
    let mut rig = Rig::start(true).await;
    rig.steer("补充").await;
    rig.session.interrupt().await.expect("停止");
    rig.peer
        .send(&json!({ "type": "result", "uuid": "r1", "terminal_reason": "aborted_tools" }))
        .await;
    rig.finished().await;
    assert!(rig.channel.is_closed());
}

#[tokio::test]
async fn cli_without_receipts_rejects_steer_without_writing() {
    let mut rig = Rig::start(false).await;
    assert!(matches!(
        rig.session.steer(&TurnInput::text("补充")).await,
        Err(ProviderError::Unsupported(_))
    ));
    rig.peer.send(&result("r1", 10, 5)).await;
    let (_, done) = rig.finished().await;
    assert!(matches!(done, DriverEvent::TurnFinished { ok: true, .. }));
    rig.channel.shutdown().await;
    assert_eq!(rig.peer.recv_line().await, None, "插话帧不得写出");
}

#[tokio::test]
async fn missing_receipt_is_reported_as_unknown() {
    let rig = Rig::start(true).await;
    assert!(matches!(
        rig.session.steer(&TurnInput::text("补充")).await,
        Err(ProviderError::Process(_))
    ));
}

#[tokio::test]
async fn concurrent_steers_are_both_awaited() {
    let mut rig = Rig::start(true).await;
    let (a, b) = (TurnInput::text("甲"), TurnInput::text("乙"));
    let (first, second, uuids) =
        tokio::join!(rig.session.steer(&a), rig.session.steer(&b), async {
            let uuids = [
                uuid_of(&rig.peer.recv().await),
                uuid_of(&rig.peer.recv().await),
            ];
            for uuid in &uuids {
                rig.peer.send(&lifecycle(uuid, "queued")).await;
            }
            uuids
        });
    first.expect("甲");
    second.expect("乙");
    rig.peer.send(&result("r1", 10, 5)).await;
    rig.peer.send(&lifecycle(&uuids[0], "started")).await;
    rig.peer.send(&result("r2", 10, 5)).await;
    rig.say("m3", "还没完").await;
    assert!(rig.state.flags.is_active(), "第二条还没看到");
    rig.peer.send(&lifecycle(&uuids[1], "started")).await;
    rig.peer.send(&result("r3", 10, 5)).await;
    let (_, done) = rig.finished().await;
    assert!(
        matches!(done, DriverEvent::TurnFinished { usage: Some(u), .. } if u.output_tokens == 15)
    );
}

#[tokio::test]
async fn process_exit_releases_waiting_steer() {
    let mut rig = Rig::start(true).await;
    let input = TurnInput::text("补充");
    let (sent, ()) = tokio::join!(rig.session.steer(&input), async {
        rig.peer.recv().await;
        rig.peer.shutdown_write().await;
    });
    assert!(matches!(sent, Err(ProviderError::Unsupported(_))));
    let (_, done) = rig.finished().await;
    assert!(matches!(done, DriverEvent::TurnFinished { ok: false, .. }));
}

#[tokio::test]
async fn unstarted_followup_does_not_hang_the_turn() {
    let mut rig = Rig::start(true).await;
    rig.steer("补充").await;
    rig.peer.send(&result("r1", 10, 5)).await;
    let (_, done) = rig.finished().await;
    assert!(matches!(
        done,
        DriverEvent::TurnFinished {
            ok: false,
            error: Some(_),
            usage: Some(_),
            ..
        }
    ));
    assert!(rig.channel.is_closed());
}

fn requesting() -> Value {
    json!({ "type": "system", "subtype": "status", "status": "requesting" })
}

fn tool_request(id: &str) -> Value {
    json!({ "type": "control_request", "request_id": id, "request": {
        "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "ls" } } })
}

/// 后台任务完成后 CLI 自己开跑一段，它的 `result` 带来源。
fn self_result(id: &str) -> Value {
    let mut msg = result(id, 10, 5);
    msg["origin"] = json!({ "kind": "task-notification" });
    msg
}

#[tokio::test]
async fn self_started_segment_runs_as_its_own_turn() {
    let mut rig = Rig::start(true).await;
    rig.peer.send(&result("r1", 10, 5)).await;
    rig.finished().await;
    rig.peer.send(&requesting()).await;
    rig.peer.send(&tool_request("woke")).await;
    let reply = rig.peer.recv().await;
    assert_eq!(
        reply["response"]["response"]["behavior"], "allow",
        "{reply}"
    );
    rig.say("m2", "已收尾").await;
    rig.peer.send(&self_result("r2")).await;
    let (_, done) = rig.finished().await;
    assert!(matches!(done, DriverEvent::TurnFinished { ok: true, .. }));
}

#[tokio::test]
async fn stopped_session_does_not_restart_by_itself() {
    let mut rig = Rig::start(true).await;
    rig.session.interrupt().await.expect("停止");
    rig.peer.recv().await;
    rig.peer
        .send(&json!({ "type": "result", "uuid": "r1", "terminal_reason": "aborted_tools" }))
        .await;
    rig.finished().await;
    rig.peer.send(&requesting()).await;
    let frame = rig.peer.recv().await;
    assert_eq!(frame["request"]["subtype"], "interrupt", "{frame}");
    assert!(!rig.state.flags.is_active());
}

/// 开轮消息撞上正在跑的自启段：CLI 可能并进同一段，也可能先结束那一段再处理，都只收尾一次。
#[tokio::test]
async fn message_joins_running_self_started_segment() {
    for merged in [true, false] {
        let mut rig = Rig::start(true).await;
        rig.peer.send(&result("r1", 10, 5)).await;
        rig.finished().await;
        rig.peer.send(&requesting()).await;
        rig.say("m2", "自己在跑").await;
        rig.session
            .send_turn(TurnInput::text("你好"))
            .await
            .expect("并入");
        let opening = uuid_of(&rig.peer.recv().await);
        rig.peer.send(&lifecycle(&opening, "queued")).await;
        if !merged {
            rig.peer.send(&self_result("r2")).await;
        }
        rig.peer.send(&lifecycle(&opening, "started")).await;
        rig.say("m3", "你好呀").await;
        assert!(rig.state.flags.is_active(), "消息没处理完不收尾");
        let last = if merged {
            self_result("r3")
        } else {
            result("r3", 10, 5)
        };
        rig.peer.send(&last).await;
        let (_, done) = rig.finished().await;
        assert!(matches!(done, DriverEvent::TurnFinished { ok: true, .. }));
    }
}

#[tokio::test]
async fn requests_between_turns_allow_only_background_agents() {
    let mut rig = Rig::start(true).await;
    rig.peer.send(&result("r1", 10, 5)).await;
    rig.finished().await;
    let mut agent = tool_request("agent");
    agent["request"]["agent_id"] = "a1".into();
    rig.peer.send(&agent).await;
    let reply = rig.peer.recv().await;
    assert_eq!(reply["response"]["response"]["behavior"], "allow");
    rig.peer.send(&tool_request("orphan")).await;
    let reply = rig.peer.recv().await;
    let body = &reply["response"]["response"];
    assert_eq!(body["behavior"], "deny");
    let message = body["message"].as_str().expect("原因");
    assert!(message.contains("不是用户拒绝的"), "{message}");
}
