//! Codex 连接层单元测试。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use mesh_protocol::PermissionMode;
use serde_json::json;
use tokio::sync::{Mutex, mpsc};

use super::CodexState;
use crate::codex::quota::CodexQuotaCache;
use crate::codex::stream::CodexTurnStream;
use crate::codex::usage::CodexUsageTracker;
use crate::session_kit::{ConnSlot, PendingMap, TurnFlags};
use crate::traits::DriverEvent;

impl CodexState {
    pub(in crate::codex) fn for_test() -> (Self, mpsc::UnboundedReceiver<DriverEvent>) {
        let (events, rx) = mpsc::unbounded_channel();
        let state = Self {
            bin: PathBuf::from("codex"),
            cwd: std::env::temp_dir(),
            mcp_servers: Vec::new(),
            auto_compact_tokens: None,
            system_prompt: None,
            events,
            external_id: Mutex::new(None),
            model: Mutex::new("default".into()),
            effort: Mutex::new(None),
            fast: Mutex::new(false),
            permission: Mutex::new(PermissionMode::Auto),
            conn: ConnSlot::default(),
            ready_gate: Mutex::new(()),
            approvals: PendingMap::default(),
            questions: PendingMap::default(),
            active_turn_id: Mutex::new(None),
            start_gate: Mutex::new(None),
            usage_tracker: Mutex::new(CodexUsageTracker::default()),
            turn_stream: Mutex::new(CodexTurnStream::default()),
            quota_cache: Arc::new(CodexQuotaCache::default()),
            flags: TurnFlags::default(),
            compacting: AtomicBool::new(false),
        };
        (state, rx)
    }
}

#[tokio::test]
async fn finish_turn_resets_turn_stream_dedup_state() {
    let (state, _rx) = CodexState::for_test();
    *state.active_turn_id.lock().await = Some("t1".into());
    state.flags.set_active_for_test(true);
    let _ = state.turn_stream.lock().await.on_delta(
        mesh_protocol::StreamChannel::Text,
        &json!({ "itemId": "m1" }),
        "hi".into(),
    );
    // 模拟 interrupt 直接调 finish_turn（未收到 turn/completed）。
    state.finish_turn(0, false, true, None).await;
    // 下一轮非流式 item/completed 不得被上一轮残留状态误判为已流式输出。
    let completion = state
        .turn_stream
        .lock()
        .await
        .on_item_completed(&json!({ "item": { "type": "agentMessage", "id": "m1" } }));
    assert_eq!(completion, crate::codex::map::TextCompletion::Fresh);
}
