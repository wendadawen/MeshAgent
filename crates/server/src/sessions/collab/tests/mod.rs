//! 协作会话层测试夹具与授权/派工生命周期回归。

mod continue_and_read;
mod deferred_question;
mod live;
mod settle;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{
    ApprovalDecision, CollabTurnStatus, Event, EventEnvelope, ModelInfo, PermissionMode,
    ProviderInfo, ProviderKind,
};
use mesh_providers::{
    DriverEvent, DriverSession, ProviderError, ProviderRegistry, SessionDriver, SessionLaunchSpec,
    TurnInput,
};
use tokio::sync::{Mutex, broadcast, mpsc};
use uuid::Uuid;

use crate::sessions::orchestration::CreateChildParams;
use crate::sessions::{CreateSessionParams, SessionManager};
use crate::storage::{SqliteStore, Store};

pub(super) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct ScriptDriver {
    kind: ProviderKind,
    available: bool,
    models: Vec<String>,
    fail_open: Arc<AtomicBool>,
    fail_send: Arc<AtomicBool>,
    sent: Arc<Mutex<Vec<String>>>,
}

struct ScriptSession {
    tx: mpsc::UnboundedSender<DriverEvent>,
    fail_send: Arc<AtomicBool>,
    sent: Arc<Mutex<Vec<String>>>,
    closed_tx: Mutex<Option<mpsc::UnboundedSender<DriverEvent>>>,
}

#[async_trait]
impl DriverSession for ScriptSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        self.sent.lock().await.push(input.text.clone());
        if self.fail_send.load(Ordering::SeqCst) || input.text.contains("[LAUNCH_ERR]") {
            return Err(ProviderError::Process("模拟启动失败".into()));
        }
        if input.text == "[BLOCK]" {
            let _ = self.tx.send(DriverEvent::ApprovalRequested {
                approval_id: "ap-1".into(),
                tool_name: "shell".into(),
                summary: "等待审批".into(),
                detail: None,
            });
            return Ok(());
        }
        if input.text == "[DEFERRED_Q]" {
            let _ = self.tx.send(DriverEvent::QuestionRequested {
                question_id: "q-def".into(),
                items: vec![mesh_protocol::QuestionItem {
                    id: "q1".into(),
                    prompt: "请确认".into(),
                    options: Vec::new(),
                    multi_select: false,
                }],
                deferred: true,
            });
            let _ = self.tx.send(DriverEvent::TurnFinished {
                ok: true,
                interrupted: false,
                error: None,
                usage: None,
            });
            return Ok(());
        }
        if input.text == "[CRASH]" {
            let _ = self.tx.send(DriverEvent::TextDelta {
                text: "partial-before-crash".into(),
            });
            let _ = self.closed_tx.lock().await.take();
            return Ok(());
        }
        if input.text == "[HOLD]" {
            let _ = self.tx.send(DriverEvent::TextDelta {
                text: "before-detach-output".into(),
            });
            return Ok(());
        }
        if let Some(rest) = input.text.strip_prefix("[LONG:") {
            let chunk = rest.trim_end_matches(']');
            for i in 0..10 {
                let _ = self.tx.send(DriverEvent::TextDelta {
                    text: format!("{chunk}-{i:02}|"),
                });
            }
            let _ = self.tx.send(DriverEvent::TurnFinished {
                ok: true,
                interrupted: false,
                error: None,
                usage: None,
            });
            return Ok(());
        }
        if input.text.contains("[FAIL]") {
            let _ = self.tx.send(DriverEvent::TurnFinished {
                ok: false,
                interrupted: false,
                error: Some(mesh_protocol::ErrorPayload::new(
                    mesh_protocol::ErrorCode::TurnFailed,
                    "子任务执行失败",
                )),
                usage: None,
            });
            return Ok(());
        }
        let _ = self.tx.send(DriverEvent::TextDelta {
            text: format!("out:{}", input.text),
        });
        let _ = self.tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        });
        Ok(())
    }

    async fn respond_approval(&self, _: &str, _: ApprovalDecision) -> Result<(), ProviderError> {
        let _ = self.tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        });
        Ok(())
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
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
impl SessionDriver for ScriptDriver {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn probe(&self) -> ProviderInfo {
        ProviderInfo {
            kind: self.kind,
            label: "Script".into(),
            protocol: "Mock".into(),
            available: self.available,
            version: Some("1".into()),
            models: self
                .models
                .iter()
                .map(|id| ModelInfo {
                    id: id.clone(),
                    label: id.clone(),
                    efforts: Vec::new(),
                    default_effort: None,
                    supports_fast: false,
                    supports_thinking: false,
                    default_thinking: false,
                    supports_image: false,
                    context_tiers: Vec::new(),
                    default_context_tier: None,
                })
                .collect(),
            default_model: self.models.first().cloned(),
            native_steer: false,
            native_compact: false,
            auto_compact: mesh_providers::auto_compact::auto_compact_spec(self.kind),
            stale: None,
            checked_at: None,
        }
    }

    async fn open(
        &self,
        _spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        if self.fail_open.load(Ordering::SeqCst) {
            return Err(ProviderError::Process("模拟拉起驱动失败".into()));
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let (drop_tx, mut drop_rx) = mpsc::unbounded_channel::<DriverEvent>();
        let fwd_tx = tx.clone();
        let (real_tx, real_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut rx = rx;
            loop {
                tokio::select! {
                    ev = rx.recv() => {
                        let Some(ev) = ev else { break; };
                        if real_tx.send(ev).is_err() { break; }
                    }
                    d = drop_rx.recv() => {
                        if d.is_none() { break; }
                    }
                }
            }
        });
        Ok((
            Box::new(ScriptSession {
                tx: fwd_tx,
                fail_send: Arc::clone(&self.fail_send),
                sent: Arc::clone(&self.sent),
                closed_tx: Mutex::new(Some(drop_tx)),
            }),
            real_rx,
        ))
    }
}

pub(super) struct CollabHarness {
    pub(super) manager: SessionManager,
    pub(super) store: Arc<SqliteStore>,
    pub(super) dir: PathBuf,
    pub(super) work_dir: PathBuf,
    pub(super) fail_open: Arc<AtomicBool>,
    pub(super) fail_send: Arc<AtomicBool>,
    pub(super) sent: Arc<Mutex<Vec<String>>>,
}

impl Drop for CollabHarness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(super) async fn setup() -> TestResult<CollabHarness> {
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let fail_open = Arc::new(AtomicBool::new(false));
    let fail_send = Arc::new(AtomicBool::new(false));
    let sent = Arc::new(Mutex::new(Vec::new()));
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(ScriptDriver {
        kind: ProviderKind::Mock,
        available: true,
        models: vec!["mock-a".into(), "mock-b".into()],
        fail_open: Arc::clone(&fail_open),
        fail_send: Arc::clone(&fail_send),
        sent: Arc::clone(&sent),
    }));
    providers.register(Arc::new(ScriptDriver {
        kind: ProviderKind::Codex,
        available: false,
        models: vec!["gpt-5".into()],
        fail_open: Arc::new(AtomicBool::new(false)),
        fail_send: Arc::new(AtomicBool::new(false)),
        sent: Arc::new(Mutex::new(Vec::new())),
    }));
    let dir = std::env::temp_dir().join(format!("mesh-collab-test-{}", Uuid::new_v4()));
    let data_dir = dir.join("data");
    let work_dir = dir.join("work");
    tokio::fs::create_dir_all(&data_dir).await?;
    tokio::fs::create_dir_all(&work_dir).await?;
    let manager = SessionManager::new(store.clone(), Arc::new(providers), data_dir);
    Ok(CollabHarness {
        manager,
        store,
        dir,
        work_dir,
        fail_open,
        fail_send,
        sent,
    })
}

pub(super) async fn set_delegated(
    store: &SqliteStore,
    map: BTreeMap<ProviderKind, Vec<String>>,
) -> TestResult {
    store
        .set_meta("delegated_models", &serde_json::to_string(&map)?)
        .await?;
    Ok(())
}

pub(super) async fn create_parent_and_child(
    h: &CollabHarness,
    title: &str,
) -> TestResult<(String, String)> {
    let parent = h
        .manager
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: Some("mock-a".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some(h.work_dir.to_string_lossy().into_owned()),
            title: Some("主会话".into()),
            permission: Some(PermissionMode::Auto),
        })
        .await?;
    let child = create_child(h, &parent.id, title, "mock-a", PermissionMode::Auto).await?;
    Ok((parent.id, child))
}

pub(super) async fn create_child(
    h: &CollabHarness,
    parent_id: &str,
    title: &str,
    model: &str,
    permission: PermissionMode,
) -> TestResult<String> {
    let child = h
        .manager
        .create_child_session(CreateChildParams {
            id: Uuid::new_v4().to_string(),
            parent_id: parent_id.to_owned(),
            title: title.to_owned(),
            provider: ProviderKind::Mock,
            model: model.to_owned(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some(h.work_dir.to_string_lossy().into_owned()),
            permission,
        })
        .await?;
    Ok(child.id)
}

pub(super) async fn wait_event(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    mut pred: impl FnMut(&EventEnvelope) -> bool,
) -> TestResult<EventEnvelope> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let env = rx.recv().await?;
            if pred(&env) {
                return Ok::<_, Box<dyn std::error::Error>>(env);
            }
        }
    })
    .await?
}

pub(super) async fn wait_turn_finished(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    session_id: &str,
    turn_id: Option<&str>,
) -> TestResult<EventEnvelope> {
    wait_event(rx, |env| {
        env.session_id.as_deref() == Some(session_id)
            && matches!(&env.event, Event::TurnFinished { turn_id: tid, .. } if turn_id.is_none_or(|want| tid == want))
    })
    .await
}

#[tokio::test]
async fn dispatch_records_exact_turns_excludes_direct_chat_and_cleans_launch_failures() -> TestResult
{
    let h = setup().await?;
    set_delegated(
        &h.store,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-a".into()])]),
    )
    .await?;
    let (parent_id, child_id) = create_parent_and_child(&h, "研发子").await?;
    let mut rx = h.manager.subscribe();

    // 1. 第 1 轮派工：按准确 turn_id 落盘启动与终态，附着子会话不置 unread。
    let t1 = Uuid::new_v4();
    let started1 = h
        .manager
        .dispatch_collab_turn(&parent_id, &child_id, t1, "task-one")
        .await?;
    assert_eq!(
        (started1.turn_id.as_str(), started1.round),
        (t1.to_string().as_str(), 1)
    );
    assert_eq!(started1.status, CollabTurnStatus::Running);
    assert!(started1.start_seq.is_some());
    let fin1 = wait_turn_finished(&mut rx, &child_id, Some(&t1.to_string())).await?;
    let turns = h
        .manager
        .list_collab_turns(&parent_id, Some(&child_id), false)
        .await?;
    assert_eq!(turns.len(), 1);
    assert_eq!(
        (turns[0].status, turns[0].end_seq, turns[0].handled_at),
        (CollabTurnStatus::Done, Some(fin1.seq), None)
    );
    assert!(!h.manager.get_session(&child_id).await?.unread);

    // 2. 人工直聊子会话：绝不写入 collab_turns，也不污染父读取。
    h.manager
        .send_message(&child_id, "human-private-msg", Vec::new(), false)
        .await?;
    wait_turn_finished(&mut rx, &child_id, None).await?;
    assert_eq!(
        h.manager
            .list_collab_turns(&parent_id, Some(&child_id), false)
            .await?
            .len(),
        1
    );
    let r1 = h
        .manager
        .read_collab_turn(&parent_id, &child_id, None, None)
        .await?;
    assert_eq!(
        (r1.turn.turn_id.as_str(), r1.text.as_str()),
        (t1.to_string().as_str(), "out:task-one")
    );

    // 3. send_turn 启动失败与 open 失败：绝不遗留 Running，同步失败也不触发自动续跑。
    let t_launch = Uuid::new_v4();
    assert!(
        h.manager
            .dispatch_collab_turn(&parent_id, &child_id, t_launch, "[LAUNCH_ERR]")
            .await
            .is_err()
    );
    let rows = h
        .manager
        .list_collab_turns(&parent_id, Some(&child_id), false)
        .await?;
    let failed_row = rows
        .iter()
        .find(|t| t.turn_id == t_launch.to_string())
        .ok_or("缺少失败轮记录")?;
    assert_eq!(failed_row.status, CollabTurnStatus::Error);
    assert!(failed_row.handled_at.is_some());
    assert!(rows.iter().all(|t| t.status != CollabTurnStatus::Running));

    let child2 = create_child(&h, &parent_id, "拉起失败子", "mock-a", PermissionMode::Auto).await?;
    h.fail_open.store(true, Ordering::SeqCst);
    assert!(
        h.manager
            .dispatch_collab_turn(&parent_id, &child2, Uuid::new_v4(), "never-start")
            .await
            .is_err()
    );
    h.fail_open.store(false, Ordering::SeqCst);
    assert!(
        h.manager
            .list_collab_turns(&parent_id, Some(&child2), false)
            .await?
            .is_empty()
    );

    // 4. 运行中打断：记为 Interrupted 且同步置 handled_at；驱动异常退出：闭合为 Error 待父处理。
    let t_int = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &child_id, t_int, "[BLOCK]")
        .await?;
    wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(child_id.as_str())
            && matches!(e.event, Event::ApprovalRequested { .. })
    })
    .await?;
    h.manager.interrupt_session(&child_id).await?;
    wait_turn_finished(&mut rx, &child_id, Some(&t_int.to_string())).await?;
    let t_crash = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &child_id, t_crash, "[CRASH]")
        .await?;
    wait_turn_finished(&mut rx, &child_id, Some(&t_crash.to_string())).await?;
    let all = h
        .manager
        .list_collab_turns(&parent_id, Some(&child_id), false)
        .await?;
    let int_row = all
        .iter()
        .find(|t| t.turn_id == t_int.to_string())
        .ok_or("缺少打断轮")?;
    let crash_row = all
        .iter()
        .find(|t| t.turn_id == t_crash.to_string())
        .ok_or("缺少崩溃轮")?;
    assert_eq!(int_row.status, CollabTurnStatus::Interrupted);
    assert!(int_row.handled_at.is_some());
    assert_eq!(crash_row.status, CollabTurnStatus::Error);
    assert!(crash_row.handled_at.is_none());
    assert!(all.iter().all(|t| t.status != CollabTurnStatus::Running));
    Ok(())
}

#[test]
fn clean_model_ids_trims_drops_empty_and_dedups_in_order() {
    let cleaned = super::clean_model_ids(vec![
        " b ".into(),
        "".into(),
        "a".into(),
        "b".into(),
        "   ".into(),
        "a ".into(),
    ]);
    assert_eq!(cleaned, ["b", "a"]);
}
