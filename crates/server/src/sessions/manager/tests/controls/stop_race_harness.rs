//! `stop_race` 专用确定性门控测试底座（`GateStore` + `RaceDriver`），避免 `sleep` 同步。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{
    ApprovalDecision, CollabTurn, CollabTurnStatus, Event, EventEnvelope, ExternalMcpServer,
    LinkInfo, LinkLevel, PermissionMode, ProviderInfo, ProviderKind, Session, TurnUsage,
};
use mesh_providers::{
    DriverEvent, DriverSession, ProviderError, ProviderRegistry, SessionDriver, SessionLaunchSpec,
    TurnInput,
};
use tokio::sync::{Mutex, Notify, mpsc};
use uuid::Uuid;

use super::super::FakeDriver;
use super::TestResult;
use crate::sessions::SessionManager;
use crate::storage::{SqliteStore, Store, StoreError, StoredLink};

pub(super) type GateSlot = Arc<Mutex<Option<(String, Arc<Notify>, Arc<Notify>)>>>;

/// 包装 `SqliteStore`：在子项收尾 `last_cost_counter`（仍持子锁且状态为 `Running`）与
/// `upsert_collab_turn(Done)` 落盘后提供一次性同步门控，无 `sleep` 确定性复现交错时序。
pub(super) struct GateStore {
    inner: Arc<SqliteStore>,
    pub(super) cost_gate: GateSlot,
    pub(super) done_gate: GateSlot,
    pub(super) paused_notify: Arc<Notify>,
}

impl GateStore {
    pub(super) fn new(inner: Arc<SqliteStore>) -> Self {
        Self {
            inner,
            cost_gate: Arc::new(Mutex::new(None)),
            done_gate: Arc::new(Mutex::new(None)),
            paused_notify: Arc::new(Notify::new()),
        }
    }

    pub(super) async fn arm(slot: &GateSlot, session_id: &str) -> (Arc<Notify>, Arc<Notify>) {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        *slot.lock().await = Some((
            session_id.to_owned(),
            Arc::clone(&entered),
            Arc::clone(&release),
        ));
        (entered, release)
    }

    async fn hit(slot: &GateSlot, session_id: &str) {
        let matched = {
            let mut guard = slot.lock().await;
            if guard.as_ref().is_some_and(|(sid, _, _)| sid == session_id) {
                guard.take().map(|(_, entered, release)| (entered, release))
            } else {
                None
            }
        };
        if let Some((entered, release)) = matched {
            entered.notify_one();
            release.notified().await;
        }
    }
}

#[async_trait]
impl Store for GateStore {
    async fn get_meta(&self, key: &str) -> Result<Option<String>, StoreError> {
        self.inner.get_meta(key).await
    }
    async fn set_meta(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.inner.set_meta(key, value).await
    }
    async fn save_session(&self, session: &Session) -> Result<(), StoreError> {
        self.inner.save_session(session).await
    }
    async fn save_session_events(
        &self,
        session: &Session,
        events: Vec<Event>,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        self.inner.save_session_events(session, events).await
    }
    async fn get_session(&self, session_id: &str) -> Result<Option<Session>, StoreError> {
        self.inner.get_session(session_id).await
    }
    async fn list_sessions(
        &self,
        include_archived: bool,
        query: Option<&str>,
    ) -> Result<Vec<Session>, StoreError> {
        self.inner.list_sessions(include_archived, query).await
    }
    async fn reset_busy_sessions(&self, now: i64) -> Result<Vec<String>, StoreError> {
        self.inner.reset_busy_sessions(now).await
    }
    async fn list_child_sessions(
        &self,
        parent_id: &str,
        include_archived: bool,
    ) -> Result<Vec<Session>, StoreError> {
        self.inner
            .list_child_sessions(parent_id, include_archived)
            .await
    }
    async fn is_auto_continue_paused(&self, session_id: &str) -> Result<bool, StoreError> {
        self.inner.is_auto_continue_paused(session_id).await
    }
    async fn set_auto_continue_paused(
        &self,
        session_id: &str,
        paused: bool,
    ) -> Result<bool, StoreError> {
        let res = self
            .inner
            .set_auto_continue_paused(session_id, paused)
            .await;
        if paused && res.is_ok() {
            self.paused_notify.notify_waiters();
        }
        res
    }
    async fn upsert_collab_turn(&self, turn: &CollabTurn) -> Result<CollabTurn, StoreError> {
        let saved = self.inner.upsert_collab_turn(turn).await?;
        if saved.status == CollabTurnStatus::Done {
            Self::hit(&self.done_gate, &saved.child_id).await;
        }
        Ok(saved)
    }
    async fn list_collab_turns(
        &self,
        parent_id: &str,
        child_id: Option<&str>,
        unhandled_only: bool,
    ) -> Result<Vec<CollabTurn>, StoreError> {
        self.inner
            .list_collab_turns(parent_id, child_id, unhandled_only)
            .await
    }
    async fn mark_collab_turns_handled(
        &self,
        parent_id: &str,
        turn_ids: &[String],
        now: i64,
    ) -> Result<u64, StoreError> {
        self.inner
            .mark_collab_turns_handled(parent_id, turn_ids, now)
            .await
    }
    async fn detach_collab_child(
        &self,
        parent_id: &str,
        child_id: &str,
        cutoff_seq: u64,
        now: i64,
    ) -> Result<Session, StoreError> {
        self.inner
            .detach_collab_child(parent_id, child_id, cutoff_seq, now)
            .await
    }
    async fn is_workspace_file_shared(
        &self,
        session_id: &str,
        path: &str,
    ) -> Result<bool, StoreError> {
        self.inner.is_workspace_file_shared(session_id, path).await
    }
    async fn set_workspace_file_shared(
        &self,
        session_id: &str,
        path: &str,
        shared: bool,
    ) -> Result<(), StoreError> {
        self.inner
            .set_workspace_file_shared(session_id, path, shared)
            .await
    }
    async fn append_event(
        &self,
        session_id: Option<&str>,
        event: Event,
    ) -> Result<EventEnvelope, StoreError> {
        self.inner.append_event(session_id, event).await
    }
    async fn list_events_since(
        &self,
        since_seq: u64,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        self.inner.list_events_since(since_seq, limit).await
    }
    async fn list_session_events_before(
        &self,
        session_id: &str,
        before_seq: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        self.inner
            .list_session_events_before(session_id, before_seq, limit)
            .await
    }
    async fn list_session_events_range(
        &self,
        session_id: &str,
        start_seq: Option<u64>,
        end_seq: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        self.inner
            .list_session_events_range(session_id, start_seq, end_seq, limit)
            .await
    }
    async fn history_receipt(
        &self,
        recipient: &str,
        seq: u64,
    ) -> Result<Option<EventEnvelope>, StoreError> {
        self.inner.history_receipt(recipient, seq).await
    }
    async fn snapshot_dialogue(
        &self,
        session_id: &str,
        cutoff: u64,
        before: u64,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        self.inner
            .snapshot_dialogue(session_id, cutoff, before, limit)
            .await
    }
    async fn latest_seq(&self) -> Result<u64, StoreError> {
        self.inner.latest_seq().await
    }
    async fn list_session_telemetry_events(
        &self,
        session_id: &str,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        self.inner.list_session_telemetry_events(session_id).await
    }
    async fn last_cost_counter(
        &self,
        session_id: &str,
        external_id: &str,
    ) -> Result<Option<u64>, StoreError> {
        Self::hit(&self.cost_gate, session_id).await;
        self.inner.last_cost_counter(session_id, external_id).await
    }
    async fn save_link(&self, link: &StoredLink) -> Result<(), StoreError> {
        self.inner.save_link(link).await
    }
    async fn get_link(&self, link_id: &str) -> Result<Option<LinkInfo>, StoreError> {
        self.inner.get_link(link_id).await
    }
    async fn find_link_by_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<StoredLink>, StoreError> {
        self.inner.find_link_by_token_hash(token_hash).await
    }
    async fn list_links(&self) -> Result<Vec<LinkInfo>, StoreError> {
        self.inner.list_links().await
    }
    async fn touch_link(&self, link_id: &str, seen_at: i64) -> Result<(), StoreError> {
        self.inner.touch_link(link_id, seen_at).await
    }
    async fn rename_link(&self, link_id: &str, name: &str) -> Result<bool, StoreError> {
        self.inner.rename_link(link_id, name).await
    }
    async fn update_link_level(&self, link_id: &str, level: LinkLevel) -> Result<bool, StoreError> {
        self.inner.update_link_level(link_id, level).await
    }
    async fn delete_link(&self, link_id: &str) -> Result<bool, StoreError> {
        self.inner.delete_link(link_id).await
    }
    async fn list_external_mcps(&self) -> Result<Vec<ExternalMcpServer>, StoreError> {
        self.inner.list_external_mcps().await
    }
    async fn save_external_mcp(&self, mcp: &ExternalMcpServer) -> Result<(), StoreError> {
        self.inner.save_external_mcp(mcp).await
    }
    async fn delete_external_mcp(&self, name: &str) -> Result<bool, StoreError> {
        self.inner.delete_external_mcp(name).await
    }
}

/// 最小竞态驱动：`"race-child"` 携带费用计数完成（经 `last_cost_counter` 门控）；`"block"` 悬停提问；
/// 可选 `fail_interrupt` 开关模拟父驱动打断失败。
struct RaceDriver {
    fail_interrupt: Arc<AtomicBool>,
}

struct RaceSession {
    tx: mpsc::UnboundedSender<DriverEvent>,
    fail_interrupt: Arc<AtomicBool>,
}

#[async_trait]
impl DriverSession for RaceSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        let _ = self.tx.send(DriverEvent::ExternalId {
            external_id: "ext-race".into(),
        });
        if input.text == "block" {
            let _ = self.tx.send(DriverEvent::QuestionRequested {
                question_id: "q-block".into(),
                prompt: "等待处理".into(),
                options: vec![],
                items: vec![],
                deferred: false,
            });
            return Ok(());
        }
        let (reply, usage) = if input.text == "race-child" {
            (
                "子项已完成结果".to_owned(),
                Some(TurnUsage {
                    cost_counter_usd_micros: Some(100),
                    ..Default::default()
                }),
            )
        } else {
            (format!("echo:{}", input.text), None)
        };
        let _ = self.tx.send(DriverEvent::TextDelta { text: reply });
        let _ = self.tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage,
        });
        Ok(())
    }

    async fn respond_approval(&self, _: &str, _: ApprovalDecision) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn respond_question(&self, _: &str, _: &str) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn interrupt(&self) -> Result<(), ProviderError> {
        if self.fail_interrupt.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("模拟驱动打断失败".into()));
        }
        let _ = self.tx.send(DriverEvent::TurnFinished {
            ok: false,
            interrupted: true,
            error: None,
            usage: None,
        });
        Ok(())
    }
    async fn set_model(
        &self,
        _: &str,
        _: Option<&str>,
        _: bool,
        _: bool,
        _: Option<&str>,
    ) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn set_permission(&self, _: PermissionMode) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn compact(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn stop(&self) -> Result<(), ProviderError> {
        Ok(())
    }
}

#[async_trait]
impl SessionDriver for RaceDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
    async fn probe(&self) -> ProviderInfo {
        FakeDriver {
            kind: ProviderKind::Mock,
            opens: Arc::default(),
            log: Arc::default(),
            interrupts: Arc::default(),
            approvals: Arc::default(),
        }
        .probe()
        .await
    }
    async fn open(
        &self,
        _: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let (tx, rx) = mpsc::unbounded_channel();
        Ok((
            Box::new(RaceSession {
                tx,
                fail_interrupt: Arc::clone(&self.fail_interrupt),
            }),
            rx,
        ))
    }
}

pub(super) struct RaceHarness {
    pub(super) manager: Arc<SessionManager>,
    pub(super) store: Arc<GateStore>,
    pub(super) fail_interrupt: Arc<AtomicBool>,
    pub(super) root: PathBuf,
    pub(super) work_dir: PathBuf,
}

pub(super) async fn race_harness() -> TestResult<RaceHarness> {
    let root = std::env::temp_dir().join(format!("mesh-stop-race-{}", Uuid::new_v4()));
    let (data_dir, work_dir) = (root.join("data"), root.join("work"));
    tokio::fs::create_dir_all(&data_dir).await?;
    tokio::fs::create_dir_all(&work_dir).await?;
    let sqlite = Arc::new(SqliteStore::open_in_memory().await?);
    let store = Arc::new(GateStore::new(sqlite));
    let fail_interrupt = Arc::new(AtomicBool::new(false));
    let mut reg = ProviderRegistry::new();
    reg.register(Arc::new(RaceDriver {
        fail_interrupt: Arc::clone(&fail_interrupt),
    }));
    let manager = Arc::new(SessionManager::new(store.clone(), Arc::new(reg), data_dir));
    manager
        .set_extra_mcp_provider(Arc::new(|_| Vec::new()))
        .await;
    Ok(RaceHarness {
        manager,
        store,
        fail_interrupt,
        root,
        work_dir,
    })
}

pub(super) async fn wait_notify(notify: &Notify, label: &str) -> TestResult {
    tokio::time::timeout(Duration::from_secs(3), notify.notified())
        .await
        .map_err(|_| format!("等待 {label} 超时"))?;
    Ok(())
}

/// 等待 `interrupt_session_all` 在父锁内写完暂停并释放父 `action` 锁。
pub(super) async fn wait_parent_paused_and_unlocked(
    h: &RaceHarness,
    parent_id: &str,
) -> TestResult {
    let paused_fut = h.store.paused_notify.notified();
    tokio::pin!(paused_fut);
    paused_fut.as_mut().enable();
    if !h.store.is_auto_continue_paused(parent_id).await? {
        tokio::time::timeout(Duration::from_secs(3), paused_fut)
            .await
            .map_err(|_| "等待父会话置暂停超时")?;
    }
    let parent_live = h
        .manager
        .lives
        .lock()
        .await
        .get(parent_id)
        .cloned()
        .ok_or("缺少父会话 live")?;
    // 拿到父 action 锁即证明停止全部已完成父锁阶段并进入子项阶段。
    let _guard = tokio::time::timeout(Duration::from_secs(3), parent_live.action.lock())
        .await
        .map_err(|_| "等待父 action 锁释放超时")?;
    Ok(())
}
