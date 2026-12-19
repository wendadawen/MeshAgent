//! ACP 入站关闭隔离与探测代号防回写单元测试。

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use mesh_protocol::{ExternalMcpServer, PermissionMode, ProviderInfo, ProviderKind};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, mpsc};

use super::{AcpAdapter, AcpDriver, AcpModel};
use crate::acp::conn::{AcpState, DesiredModel, LiveConn, PendingApproval};
use crate::acp::elicitation::{ElicitationEnvelope, parse_elicitation_request};
use crate::acp::inbound::pump_inbound;
use crate::acp::question_flow::PendingQuestion;
use crate::session_kit::{ConnSlot, PendingMap, TurnFlags};
use crate::stdio::jsonrpc::{JsonRpcClient, RpcInbound};
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::ProviderError;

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

fn mock_rpc() -> (Arc<JsonRpcClient>, mpsc::Receiver<RpcInbound>) {
    let (io, _peer) = tokio::io::duplex(2048);
    let (r, w) = tokio::io::split(io);
    let (ch, rx) = NdjsonChannel::from_streams(w, r);
    let (rpc, inbound) = JsonRpcClient::new(ch, rx);
    (Arc::new(rpc), inbound)
}

#[tokio::test]
async fn pump_closed_cancels_only_closing_conn_pending_approvals_and_questions() {
    let adapter = Arc::new(DummyAdapter {
        started: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    });
    let (events, _rx) = mpsc::unbounded_channel();
    let state = Arc::new(AcpState {
        adapter,
        cached_models: Arc::new(Mutex::new(Vec::new())),
        cwd: std::env::temp_dir(),
        mcp_servers: Vec::<ExternalMcpServer>::new(),
        system_prompt: None,
        events,
        external_id: Mutex::new(None),
        desired_model: Mutex::new(DesiredModel {
            model: "default".into(),
            effort: None,
        }),
        known_models: Mutex::new(Vec::new()),
        permission: Mutex::new(PermissionMode::Ask),
        conn: ConnSlot::default(),
        ready_gate: Mutex::new(()),
        approvals: PendingMap::default(),
        questions: PendingMap::default(),
        flags: TurnFlags::default(),
        active_prompt: Mutex::new(None),
        active_steer: Mutex::new(None),
    });

    let (old_rpc, old_inbound) = mock_rpc();
    let (new_rpc, _new_inbound) = mock_rpc();
    state
        .conn
        .set(Arc::new(LiveConn::for_test(
            Arc::clone(&old_rpc),
            "s-old".into(),
        )))
        .await;

    let _ = state
        .approvals
        .insert_if(
            || true,
            PendingApproval {
                rpc: Arc::clone(&old_rpc),
                rpc_id: json!(1),
                allow_option_id: None,
                allow_is_always: false,
                deny_option_id: None,
            },
        )
        .await;
    let _ = state
        .approvals
        .insert_if(
            || true,
            PendingApproval {
                rpc: Arc::clone(&new_rpc),
                rpc_id: json!(2),
                allow_option_id: None,
                allow_is_always: false,
                deny_option_id: None,
            },
        )
        .await;
    let _ = state
        .questions
        .insert_if(
            || true,
            PendingQuestion::Interaction {
                rpc: Arc::clone(&new_rpc),
                rpc_id: json!(3),
                options: vec![("a".into(), "A".into())],
            },
        )
        .await;
    let parsed = parse_elicitation_request(
        &json!({
            "message": "请选择",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "choice": { "type": "string", "title": "选项" }
                }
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
            },
        )
        .await;
    let _: Value = json!({});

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

    assert_eq!(
        state
            .approvals
            .drain_if(|a| Arc::ptr_eq(&a.rpc, &new_rpc))
            .await
            .len(),
        1,
        "新连接审批不得被旧连接关闭误撤"
    );
    assert!(state.approvals.is_empty().await);
    assert_eq!(
        state
            .questions
            .drain_if(|q| match q {
                PendingQuestion::Elicitation { rpc, .. }
                | PendingQuestion::Interaction { rpc, .. } => Arc::ptr_eq(rpc, &new_rpc),
            })
            .await
            .len(),
        1,
        "新连接提问不得被旧连接关闭误撤"
    );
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
