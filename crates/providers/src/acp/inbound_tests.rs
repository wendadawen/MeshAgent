//! ACP 入站关闭隔离与探测代号防回写单元测试。

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use mesh_protocol::{PermissionMode, ProviderInfo, ProviderKind};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};

use super::{AcpAdapter, AcpDriver, AcpModel};
use crate::acp::conn::{AcpState, LiveConn, PendingApproval, SteerHandle, StubAdapter};
use crate::acp::elicitation::{ElicitationEnvelope, parse_elicitation_request};
use crate::acp::inbound::{handle_permission, pump_inbound};
use crate::acp::question_flow::{PendingQuestion, handle_elicitation, handle_interaction_question};
use crate::acp::session::AcpSession;
use crate::test_support::{assert_drained_count, duplex_rpc};
use crate::traits::{DriverSession, ProviderError, SessionDriver, TurnInput};

struct DummyAdapter {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl AcpAdapter for DummyAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Agy
    }

    async fn probe(&self) -> (ProviderInfo, Vec<AcpModel>) {
        self.started.notify_one();
        self.release.notified().await;
        (
            crate::session_kit::unavailable_provider_info(ProviderKind::Agy, "Agy", "ACP"),
            vec![AcpModel {
                id: "stale-model".into(),
                name: "Stale".into(),
            }],
        )
    }

    fn launch_command(&self) -> Result<(PathBuf, Vec<String>), ProviderError> {
        Ok((PathBuf::from("agy"), vec![]))
    }
}

#[tokio::test]
async fn pump_closed_cancels_only_closing_conn_pending_approvals_and_questions() {
    let (state, _rx) = AcpState::for_test(Arc::new(StubAdapter), PermissionMode::Ask, None);

    let (old_rpc, old_inbound, _p1) = duplex_rpc(2048);
    let (new_rpc, _new_inbound, _p2) = duplex_rpc(2048);
    state
        .conn
        .set(Arc::new(LiveConn::for_test(
            Arc::clone(&old_rpc),
            "s-old".into(),
        )))
        .await;

    let approval = |rpc: &Arc<crate::stdio::jsonrpc::JsonRpcClient>, id: u64| PendingApproval {
        preview: None,
        rpc: Arc::clone(rpc),
        rpc_id: json!(id),
        allow_option_id: None,
        allow_is_always: false,
        deny_option_id: None,
        turn_gen: None,
    };
    let _ = state
        .approvals
        .insert_if(|| true, approval(&old_rpc, 1))
        .await;
    let _ = state
        .approvals
        .insert_if(|| true, approval(&new_rpc, 2))
        .await;
    let _ = state
        .questions
        .insert_if(
            || true,
            PendingQuestion::Interaction {
                rpc: Arc::clone(&new_rpc),
                rpc_id: json!(3),
                item: crate::acp::elicitation::parse_interaction_question(&serde_json::json!({"toolCall":{"toolCallId":"interaction_a"},"options":[{"optionId":"a","name":"A"}]})).expect("item"),
                turn_gen: None,
            },
        )
        .await;
    let parsed = parse_elicitation_request(
        &json!({
            "message": "请选择",
            "requestedSchema": {
                "type": "object",
                "properties": { "choice": { "type": "string", "title": "选项" } }
            }
        }),
        ElicitationEnvelope::Flat,
    )
    .expect("合法 elicitation 请求");
    let _ = state
        .questions
        .insert_if(
            || true,
            PendingQuestion::Elicitation {
                rpc: Arc::clone(&old_rpc),
                rpc_id: json!(4),
                parsed,
                turn_gen: None,
            },
        )
        .await;

    let pump = tokio::spawn(pump_inbound(
        Arc::clone(&state),
        Arc::clone(&old_rpc),
        old_inbound,
    ));
    old_rpc.shutdown().await;
    tokio::time::timeout(std::time::Duration::from_secs(2), pump)
        .await
        .expect("pump 退出")
        .expect("无 panic");

    assert_drained_count(
        &state.approvals,
        1,
        |a| Arc::ptr_eq(&a.rpc, &new_rpc),
        "新连接审批不得被旧连接关闭误撤",
    )
    .await;
    assert!(state.approvals.is_empty().await);
    assert_drained_count(
        &state.questions,
        1,
        |q| match q {
            PendingQuestion::Elicitation { rpc, .. } | PendingQuestion::Interaction { rpc, .. } => {
                Arc::ptr_eq(rpc, &new_rpc)
            }
        },
        "新连接提问不得被旧连接关闭误撤",
    )
    .await;
    assert!(state.questions.is_empty().await);
}

#[tokio::test]
async fn invalidate_probe_caches_drops_stale_raw_models_writeback() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let adapter = DummyAdapter {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    };
    let driver = Arc::new(AcpDriver::from_adapter(adapter));
    let raw_ref = Arc::clone(&driver.raw_models);
    *raw_ref.lock().await = vec![AcpModel {
        id: "fresh-model".into(),
        name: "Fresh".into(),
    }];

    let probe_task = tokio::spawn({
        let driver = Arc::clone(&driver);
        async move { driver.probe().await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
        .await
        .expect("probe 已进入");
    // 探测尚未完成前失效缓存，放行旧结果回来后绝不能覆盖 fresh-model。
    driver.invalidate_probe_caches().await;
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), probe_task)
        .await
        .expect("probe 结束")
        .expect("无 panic");
    assert_eq!(raw_ref.lock().await[0].id, "fresh-model");
}

#[tokio::test]
async fn steer_blocked_write_does_not_stall_interrupt_or_stop() {
    // 场景 1：steer 写帧阻塞在极小管道时，active_steer 锁已释放，interrupt 立刻完成且写完后补发 session/cancel。
    let (state, _rx) = AcpState::for_test(Arc::new(StubAdapter), PermissionMode::Ask, None);
    let (rpc, _inbound, mut peer) = duplex_rpc(16);
    let mut live = LiveConn::for_test(Arc::clone(&rpc), "s-int".into());
    live.native_steer = true;
    let live = Arc::new(live);
    state.conn.set(Arc::clone(&live)).await;
    let turn_gen = state.flags.try_begin_turn().expect("begin");
    assert!(
        state
            .conn
            .bind_turn(&live, &state.flags, turn_gen)
            .await
            .is_some()
    );
    let (steer_tx, mut steer_rx) = mpsc::unbounded_channel();
    *state.active_steer.lock().await = Some(SteerHandle {
        following: None,
        turn_gen,
        rpc: Arc::clone(&rpc),
        session_id: "s-int".into(),
        tx: steer_tx,
    });
    let session = Arc::new(AcpSession::from_state_for_test(Arc::clone(&state)));
    let steer_task = tokio::spawn({
        let s = Arc::clone(&session);
        async move {
            s.steer(&TurnInput::text("超过十六字节缓冲的插话内容"))
                .await
        }
    });
    let done_rx = tokio::time::timeout(std::time::Duration::from_secs(2), steer_rx.recv())
        .await
        .expect("等待入队")
        .expect("done_rx");
    // active_steer 锁必须已释放，interrupt 不得被阻塞。
    assert!(state.active_steer.try_lock().is_ok());
    // 先启动后台读端排空管道，随后并发打断，验证无论先后顺序最终必有落于 prompt 之后的 session/cancel。
    let reader_task = tokio::spawn(async move {
        let mut methods = Vec::new();
        while let Some(line) = peer.recv_line().await {
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && let Some(m) = v.get("method").and_then(Value::as_str)
            {
                methods.push(m.to_string());
            }
        }
        methods
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), session.interrupt())
        .await
        .expect("interrupt 不得卡在阻塞写")
        .expect("interrupt ok");
    tokio::time::timeout(std::time::Duration::from_secs(2), steer_task)
        .await
        .expect("steer 完成后返回")
        .expect("join")
        .expect("steer ok");
    let _ = done_rx.await;
    rpc.shutdown().await;
    let seen_methods = tokio::time::timeout(std::time::Duration::from_secs(2), reader_task)
        .await
        .expect("读端结束")
        .expect("join");
    let prompt_idx = seen_methods
        .iter()
        .position(|m| m == "session/prompt")
        .expect("应已发出 session/prompt");
    assert!(
        seen_methods[prompt_idx + 1..]
            .iter()
            .any(|m| m == "session/cancel"),
        "session/prompt 之后必须有补发或落地的 session/cancel: {seen_methods:?}"
    );

    // 场景 2：steer 写帧永久阻塞（服务端完全不读管道）时，stop() 必须立刻唤醒 shutdown_tx 退出且不卡死。
    let (state2, _rx2) = AcpState::for_test(Arc::new(StubAdapter), PermissionMode::Ask, None);
    let (rpc2, _inbound2, _peer2) = duplex_rpc(16);
    let mut live2 = LiveConn::for_test(Arc::clone(&rpc2), "s-stop".into());
    live2.native_steer = true;
    state2.conn.set(Arc::new(live2)).await;
    let turn_gen2 = state2.flags.try_begin_turn().expect("begin2");
    let (steer_tx2, mut steer_rx2) = mpsc::unbounded_channel();
    *state2.active_steer.lock().await = Some(SteerHandle {
        following: None,
        turn_gen: turn_gen2,
        rpc: Arc::clone(&rpc2),
        session_id: "s-stop".into(),
        tx: steer_tx2,
    });
    let session2 = Arc::new(AcpSession::from_state_for_test(Arc::clone(&state2)));
    let steer_task2 = tokio::spawn({
        let s = Arc::clone(&session2);
        async move {
            s.steer(&TurnInput::text("完全阻塞无人读取的插话内容"))
                .await
        }
    });
    let _done_rx2 = tokio::time::timeout(std::time::Duration::from_secs(2), steer_rx2.recv())
        .await
        .expect("等待入队")
        .expect("done_rx2");
    tokio::time::timeout(std::time::Duration::from_secs(1), session2.stop())
        .await
        .expect("stop 不得卡在阻塞写")
        .expect("stop ok");
    assert!(rpc2.is_closed());
    let steer_res = tokio::time::timeout(std::time::Duration::from_secs(1), steer_task2)
        .await
        .expect("阻塞 steer 必须随 stop 立即返回")
        .expect("join");
    assert!(steer_res.is_err());
}

#[tokio::test]
async fn inbound_requests_reject_orphan_insert_after_non_cancelled_turn_finish() {
    let (state, mut events) = AcpState::for_test(Arc::new(StubAdapter), PermissionMode::Ask, None);
    let (rpc, _inbound, _peer) = duplex_rpc(2048);
    // 模拟轮次非取消报错收尾：`active = false, cancelled = false`。
    let turn_gen = state.flags.try_begin_turn().expect("begin");
    assert_eq!(state.flags.finish_turn(turn_gen), Some(false));
    assert!(!state.flags.is_cancelled());
    assert!(!state.flags.is_active_uncancelled());

    handle_permission(
        &state,
        &rpc,
        json!(1),
        &json!({ "toolCall": { "toolCallId": "tc-1", "title": "bash" }, "options": [] }),
    )
    .await;
    handle_elicitation(
        &state,
        &rpc,
        json!(2),
        &json!({
            "message": "请选择",
            "requestedSchema": {
                "type": "object",
                "properties": { "choice": { "type": "string", "title": "选项" } }
            }
        }),
        ElicitationEnvelope::Flat,
    )
    .await;
    handle_interaction_question(
        &state,
        &rpc,
        json!(3),
        &json!({
            "toolCall": { "toolCallId": "interaction_1", "title": "选择" },
            "options": [{ "optionId": "a", "name": "选项 A" }]
        }),
    )
    .await;

    assert!(state.approvals.is_empty().await);
    assert!(state.questions.is_empty().await);
    assert!(events.try_recv().is_err(), "已收尾轮次绝不能发出孤儿事件");
}

struct ProbingLegacyAdapter {
    calls: std::sync::atomic::AtomicUsize,
    models: Vec<crate::acp::models::AcpModel>,
}

#[async_trait::async_trait]
impl crate::acp::AcpAdapter for ProbingLegacyAdapter {
    fn kind(&self) -> mesh_protocol::ProviderKind {
        mesh_protocol::ProviderKind::Agy
    }

    async fn probe(
        &self,
    ) -> (
        mesh_protocol::ProviderInfo,
        Vec<crate::acp::models::AcpModel>,
    ) {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        (
            crate::session_kit::unavailable_provider_info(
                mesh_protocol::ProviderKind::Agy,
                "Agy",
                "ACP",
            ),
            self.models.clone(),
        )
    }

    fn launch_command(
        &self,
    ) -> Result<(std::path::PathBuf, Vec<String>), crate::traits::ProviderError> {
        Err(crate::traits::ProviderError::Unavailable(
            "missing agy cli".into(),
        ))
    }
}

#[tokio::test]
async fn legacy_cold_resume_probes_catalog_and_parameterized_clear_effort_resets_default() {
    use crate::acp::conn::{DesiredModel, LiveConn};
    use crate::acp::models::AcpModel;
    use crate::acp::session::AcpSession;
    use crate::test_support::recv_event;
    use crate::traits::{DriverEvent, DriverSession, TurnInput};
    use mesh_protocol::ErrorCode;

    // 1) 传统模式 available_models 为空时先同步探一次 adapter.probe()，命中目录后拼接对应 -effort。
    let adapter = Arc::new(ProbingLegacyAdapter {
        calls: std::sync::atomic::AtomicUsize::new(0),
        models: vec![
            AcpModel {
                id: "claude-sonnet-4-5-high".into(),
                name: "Sonnet High".into(),
            },
            AcpModel {
                id: "gemini-2.5-flash".into(),
                name: "Flash Single".into(),
            },
        ],
    });
    let (state, _rx) = AcpState::for_test(
        Arc::clone(&adapter) as Arc<dyn crate::acp::AcpAdapter>,
        PermissionMode::Auto,
        Some("sid-legacy"),
    );
    let (rpc, _in, mut peer) = duplex_rpc(4096);
    let live = Arc::new(LiveConn::for_test(Arc::clone(&rpc), "sid-legacy".into()));
    let d1 = DesiredModel {
        model: "claude-sonnet-4-5".into(),
        effort: Some("high".into()),
    };
    let sync1 = state.sync_model_to(&live, &d1);
    let srv1 = async {
        let req = peer.recv().await;
        assert_eq!(req["method"], "session/set_model");
        assert_eq!(req["params"]["modelId"], "claude-sonnet-4-5-high");
        peer.send(&json!({ "id": req["id"], "result": {} })).await;
    };
    let (r1, ()) = tokio::join!(sync1, srv1);
    r1.expect("sync sonnet-high");
    assert_eq!(adapter.calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    // 单档模型从探测目录确认无 -effort 变体时保持原 ID，不误拼 -high。
    let d2 = DesiredModel {
        model: "gemini-2.5-flash".into(),
        effort: Some("high".into()),
    };
    assert!(matches!(
        state.sync_model_to(&live, &d2).await,
        Err(ProviderError::InvalidInput(_))
    ));
    let d2 = DesiredModel { effort: None, ..d2 };
    let sync2 = state.sync_model_to(&live, &d2);
    let srv2 = async {
        let req = peer.recv().await;
        assert_eq!(req["params"]["modelId"], "gemini-2.5-flash");
        peer.send(&json!({ "id": req["id"], "result": {} })).await;
    };
    let (r2, ()) = tokio::join!(sync2, srv2);
    r2.expect("sync single-tier flash");
    assert_eq!(adapter.calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    // 2) 参数化模式清空 effort (None) 时回退重置为 live.default_model.effort。
    let (rpc_p, _in_p, mut peer_p) = duplex_rpc(4096);
    let live_p = Arc::new(
        LiveConn::for_test(Arc::clone(&rpc_p), "sid-param".into()).with_parameterized_default(
            "model",
            "gemini-pro",
            Some("medium"),
        ),
    );
    let d_clear = DesiredModel {
        model: "gemini-pro".into(),
        effort: None,
    };
    let clear_eff = state.sync_model_to(&live_p, &d_clear);
    let srv_p = async {
        let req_m = peer_p.recv().await;
        assert_eq!(req_m["method"], "session/set_config_option");
        assert_eq!(req_m["params"]["configId"], "model");
        // 模拟服务端当前 thought_level 仍停留在上一次的 high。
        peer_p
            .send(&json!({
                "id": req_m["id"],
                "result": {
                    "configOptions": [
                        { "id": "model", "currentValue": "gemini-pro", "options": [{ "value": "gemini-pro" }] },
                        { "id": "thought_level", "category": "thought_level", "currentValue": "high", "options": [{ "value": "low" }, { "value": "medium" }, { "value": "high" }] }
                    ]
                }
            }))
            .await;
        let req_eff = peer_p.recv().await;
        assert_eq!(req_eff["method"], "session/set_config_option");
        assert_eq!(req_eff["params"]["configId"], "thought_level");
        assert_eq!(req_eff["params"]["value"], "medium");
        peer_p
            .send(&json!({
                "id": req_eff["id"],
                "result": {
                    "configOptions": [
                        { "id": "model", "currentValue": "gemini-pro", "options": [{ "value": "gemini-pro" }] },
                        { "id": "thought_level", "category": "thought_level", "currentValue": "medium", "options": [{ "value": "low" }, { "value": "medium" }, { "value": "high" }] }
                    ]
                }
            }))
            .await;
    };
    let (rp, ()) = tokio::join!(clear_eff, srv_p);
    rp.expect("清空 effort 必须回退重置 thought_level");

    // 3) 缺失 CLI 二进制返回 ProviderUnavailable；握手期点击停止立即收尾。
    let (unavail_state, mut unavail_rx) =
        AcpState::for_test(Arc::new(StubAdapter), PermissionMode::Auto, None);
    let mut unavail_session = AcpSession::from_state_for_test(Arc::clone(&unavail_state));
    unavail_session.set_cancel_grace_for_test(std::time::Duration::from_millis(20));
    unavail_session
        .send_turn(TurnInput::text("hi"))
        .await
        .expect("send");
    assert!(matches!(
        recv_event(&mut unavail_rx).await,
        DriverEvent::TurnFinished { ok: false, error: Some(err), .. }
            if err.code == ErrorCode::ProviderUnavailable
    ));
    let hold = unavail_state.ready_gate.lock().await;
    unavail_session
        .send_turn(TurnInput::text("cancel-in-handshake"))
        .await
        .expect("send");
    tokio::task::yield_now().await;
    unavail_session.interrupt().await.expect("interrupt");
    assert!(matches!(
        recv_event(&mut unavail_rx).await,
        DriverEvent::TurnFinished {
            ok: false,
            interrupted: true,
            error: None,
            ..
        }
    ));
    drop(hold);
}

#[tokio::test]
async fn default_reset_failure_keeps_applied_for_retry() {
    use crate::acp::conn::{DesiredModel, SyncOutcome};
    let mk = |m: &str, eff: Option<&str>| DesiredModel {
        model: m.into(),
        effort: eff.map(str::to_owned),
    };
    let (state, _events) = AcpState::for_test(Arc::new(StubAdapter), PermissionMode::Auto, None);

    // 路径 A：显式切换失败落入 Unknown 后，无 default_model 时切回 default 必须要求重连。
    let (rpc_a, _in_a, mut peer_a) = duplex_rpc(8192);
    let live_a = Arc::new(LiveConn::for_test(rpc_a, "s-a".into()));
    let err_body = json!({"error": {"code": -32000, "message": "busy"}});
    let want_m1 = mk("m1", None);
    let (res_fail, ()) = tokio::join!(state.sync_model_to(&live_a, &want_m1), async {
        let mut frame = err_body.clone();
        frame["id"] = peer_a.recv().await["id"].clone();
        peer_a.send(&frame).await;
    });
    assert!(res_fail.is_err());
    let reset = state.sync_model_to(&live_a, &mk("default", None)).await;
    assert!(matches!(reset, Ok(SyncOutcome::NeedsReconnect)));

    // 路径 B：参数化切回 default 半失败落入 Unknown 后，再切回 M1 必须重新同步而非误短路。
    let (rpc_b, _in_b, mut peer_b) = duplex_rpc(8192);
    let live_b = Arc::new(
        LiveConn::for_test(rpc_b, "s-b".into()).with_parameterized_default(
            "llm_model",
            "base",
            Some("high"),
        ),
    );
    let ok = |m: &str, lvl: &str| {
        json!({"result": {"configOptions": [
            {"id": "llm_model", "category": "model", "currentValue": m, "options": [{"value": "base"}, {"value": "m1"}]},
            {"id": "thought_level", "category": "thought_level", "currentValue": lvl, "options": [{"value": "high"}, {"value": "xhigh"}]}
        ]}})
    };
    let steps = [
        ("llm_model", "m1", ok("m1", "high")),
        ("thought_level", "xhigh", ok("m1", "xhigh")),
        ("llm_model", "base", ok("base", "xhigh")),
        ("thought_level", "high", err_body),
        ("llm_model", "m1", ok("m1", "high")),
        ("thought_level", "xhigh", ok("m1", "xhigh")),
    ];
    let ((r1, r_half, r_back), ()) = tokio::join!(
        async {
            (
                state.sync_model_to(&live_b, &mk("m1", Some("xhigh"))).await,
                state.sync_model_to(&live_b, &mk("default", None)).await,
                state.sync_model_to(&live_b, &mk("m1", Some("xhigh"))).await,
            )
        },
        async {
            for (cid, val, mut frame) in steps {
                let req = peer_b.recv().await;
                assert_eq!(req["params"]["configId"], cid);
                assert_eq!(req["params"]["value"], val);
                frame["id"] = req["id"].clone();
                peer_b.send(&frame).await;
            }
        },
    );
    assert!(r1.is_ok() && r_half.is_err() && r_back.is_ok());
}
