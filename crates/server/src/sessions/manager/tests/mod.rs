//! 会话管理器单元测试：夹具、基础对话轮次、自动取标题与排队插话。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{
    ApprovalDecision, Event, EventEnvelope, PermissionMode, ProviderKind, SessionStatus,
};
use mesh_protocol::{ModelInfo, ProviderInfo};
use mesh_providers::{
    DriverEvent, DriverSession, ProviderError, ProviderRegistry, SessionDriver, SessionLaunchSpec,
    TurnInput,
};
use tokio::sync::{Mutex, mpsc};

use crate::sessions::SessionManager;
use crate::sessions::records::CreateParams;
use crate::storage::SqliteStore;

type LaunchLog = Arc<Mutex<Vec<(ProviderKind, Option<String>)>>>;

struct FakeDriver {
    kind: ProviderKind,
    opens: LaunchLog,
    log: Arc<Mutex<Vec<String>>>,
    interrupts: Arc<AtomicUsize>,
    approvals: Arc<Mutex<Vec<(String, ApprovalDecision)>>>,
}

struct FakeSession {
    external_id: String,
    missing_resume: bool,
    tx: mpsc::UnboundedSender<DriverEvent>,
    log: Arc<Mutex<Vec<String>>>,
    interrupts: Arc<AtomicUsize>,
    approvals: Arc<Mutex<Vec<(String, ApprovalDecision)>>>,
}

#[async_trait]
impl DriverSession for FakeSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        let text = input.text;
        self.log.lock().await.push(text.clone());
        let latest = text
            .rsplit_once("\n[用户最新消息]\n")
            .map_or(text.as_str(), |(_, latest)| latest);
        let _ = self.tx.send(DriverEvent::ExternalId {
            external_id: self.external_id.clone(),
        });
        if latest == "block" {
            let _ = self.tx.send(DriverEvent::ApprovalRequested {
                approval_id: "ap-1".into(),
                tool_name: "shell".into(),
                summary: "执行命令".into(),
                detail: None,
            });
            return Ok(());
        }
        if latest.contains("[FAIL]") {
            let _ = self.tx.send(DriverEvent::TurnFinished {
                ok: false,
                interrupted: false,
                error: Some(mesh_protocol::ErrorCode::TurnFailed.into()),
                usage: None,
            });
            return Ok(());
        }
        let _ = self.tx.send(DriverEvent::TextDelta {
            text: format!("echo:{latest}"),
        });
        let _ = self.tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        });
        Ok(())
    }

    async fn respond_approval(
        &self,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), ProviderError> {
        self.approvals
            .lock()
            .await
            .push((approval_id.to_owned(), decision));
        let _ = self.tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        });
        Ok(())
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        self.interrupts.fetch_add(1, Ordering::SeqCst);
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
        _model: &str,
        _effort: Option<&str>,
        _fast: bool,
        _thinking: bool,
        _context_tier: Option<&str>,
    ) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn set_permission(&self, _permission: PermissionMode) -> Result<(), ProviderError> {
        Ok(())
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        let _ = self.tx.send(DriverEvent::ContextUpdated {
            used: 32,
            limit: None,
        });
        let _ = self.tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        });
        Ok(())
    }

    async fn warm_up(&self) -> Result<(), ProviderError> {
        if self.missing_resume {
            let _ = self.tx.send(DriverEvent::SessionReset {
                reason: "测试原生线程已失效".into(),
            });
        }
        Ok(())
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        Ok(())
    }
}

#[async_trait]
impl SessionDriver for FakeDriver {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn probe(&self) -> ProviderInfo {
        ProviderInfo {
            kind: self.kind,
            label: "Fake".into(),
            protocol: "Mock".into(),
            available: true,
            version: Some("0".into()),
            models: vec![ModelInfo {
                id: "fake-model".into(),
                label: "Fake".into(),
                efforts: vec!["medium".into()],
                default_effort: Some("medium".into()),
                supports_fast: false,
                supports_thinking: false,
                default_thinking: false,
                supports_image: true,
                context_tiers: Vec::new(),
                default_context_tier: None,
            }],
            default_model: Some("fake-model".into()),
            native_steer: false,
            native_compact: false,
            auto_compact: mesh_providers::auto_compact::auto_compact_spec(ProviderKind::Mock),
        }
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        self.opens
            .lock()
            .await
            .push((self.kind, spec.external_id.clone()));
        let missing_resume = spec.external_id.as_deref() == Some("missing-thread");
        let external_id = match spec.external_id {
            Some(id) if !missing_resume => id,
            _ if self.kind == ProviderKind::Mock => "ext-1".into(),
            _ => "ext-2".into(),
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let session = FakeSession {
            external_id,
            missing_resume,
            tx,
            log: Arc::clone(&self.log),
            interrupts: Arc::clone(&self.interrupts),
            approvals: Arc::clone(&self.approvals),
        };
        Ok((Box::new(session), rx))
    }
}

struct Harness {
    manager: SessionManager,
    store: Arc<SqliteStore>,
    providers: Arc<ProviderRegistry>,
    opens: LaunchLog,
    log: Arc<Mutex<Vec<String>>>,
    interrupts: Arc<AtomicUsize>,
    approvals: Arc<Mutex<Vec<(String, ApprovalDecision)>>>,
    data_dir: std::path::PathBuf,
    dir: std::path::PathBuf,
}

async fn harness() -> Result<Harness, String> {
    let root = std::env::temp_dir().join(format!("mesh-ses-{}", uuid::Uuid::new_v4()));
    let data_dir = root.join("data");
    let work_dir = root.join("work");
    tokio::fs::create_dir_all(&data_dir)
        .await
        .map_err(|err| err.to_string())?;
    tokio::fs::create_dir_all(&work_dir)
        .await
        .map_err(|err| err.to_string())?;
    let log = Arc::new(Mutex::new(Vec::new()));
    let interrupts = Arc::new(AtomicUsize::new(0));
    let approvals = Arc::new(Mutex::new(Vec::new()));
    let opens = Arc::new(Mutex::new(Vec::new()));
    let store = Arc::new(
        SqliteStore::open_in_memory()
            .await
            .map_err(|err| err.to_string())?,
    );
    let mut registry = ProviderRegistry::new();
    for kind in [ProviderKind::Mock, ProviderKind::Claude] {
        registry.register(Arc::new(FakeDriver {
            kind,
            opens: Arc::clone(&opens),
            log: Arc::clone(&log),
            interrupts: Arc::clone(&interrupts),
            approvals: Arc::clone(&approvals),
        }));
    }
    let providers = Arc::new(registry);
    Ok(Harness {
        manager: SessionManager::new(store.clone(), providers.clone(), data_dir.clone()),
        store,
        providers,
        opens,
        log,
        interrupts,
        approvals,
        data_dir,
        dir: work_dir,
    })
}

async fn wait_event(
    rx: &mut tokio::sync::broadcast::Receiver<EventEnvelope>,
    mut pred: impl FnMut(&Event) -> bool,
) -> Result<(), String> {
    let result = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match rx.recv().await {
                Ok(envelope) if pred(&envelope.event) => return Ok(()),
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(err) => return Err(err.to_string()),
            }
        }
    })
    .await;
    match result {
        Ok(inner) => inner,
        Err(_) => Err("等待事件超时".into()),
    }
}

#[tokio::test]
async fn creates_session_and_runs_turn() -> Result<(), String> {
    let Harness {
        manager,
        data_dir,
        dir,
        ..
    } = harness().await?;
    assert!(
        manager
            .create_session(CreateParams {
                provider: ProviderKind::Mock,
                model: None,
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                cwd: Some("/missing".into()),
                title: None,
                permission: None,
                roster: None,
            })
            .await
            .is_err()
    );
    assert!(
        manager
            .create_session(CreateParams {
                provider: ProviderKind::Codex,
                model: None,
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                cwd: Some(dir.to_string_lossy().into()),
                title: None,
                permission: None,
                roster: None,
            })
            .await
            .is_err()
    );
    let mut rx = manager.subscribe();
    // 不传 cwd 时属于无项目会话，后台自动分配沙箱目录。
    let no_proj = manager
        .create_session(CreateParams {
            provider: ProviderKind::Mock,
            model: None,
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            title: Some("无项目".into()),
            permission: None,
            roster: None,
        })
        .await
        .map_err(|err| err.to_string())?;
    assert!(no_proj.cwd.is_none());
    let (queued, queue_id) = manager
        .send_message(&no_proj.id, "hello", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    assert!(!queued);
    assert!(queue_id.is_none());
    wait_event(&mut rx, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert!(
        data_dir
            .join("sessions")
            .join(&no_proj.id)
            .join("workspace")
            .is_dir()
    );

    let detail = manager
        .get_session_detail(&no_proj.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(detail.session.status, SessionStatus::Idle);
    assert_eq!(detail.session.external_id.as_deref(), Some("ext-1"));
    assert_eq!(detail.session.effort.as_deref(), Some("medium"));
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn untitled_session_takes_first_message_as_title() -> Result<(), String> {
    let Harness { manager, dir, .. } = harness().await?;
    let cwd = Some(dir.to_string_lossy().into_owned());
    let mut rx = manager.subscribe();
    let untitled = manager
        .create_session(CreateParams {
            provider: ProviderKind::Mock,
            model: None,
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: cwd.clone(),
            title: None,
            permission: None,
            roster: None,
        })
        .await
        .map_err(|err| err.to_string())?;
    assert!(untitled.title.is_empty());
    manager
        .send_message(
            &untitled.id,
            "  帮我检查\n一下全量测试的失败用例并逐个修复  ",
            Vec::new(),
            false,
        )
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| matches!(event, Event::TurnFinished { .. })).await?;
    let renamed = manager
        .load_session(&untitled.id)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(renamed.title, "帮我检查 一下全量测试的失败用例并逐");

    let named = manager
        .create_session(CreateParams {
            provider: ProviderKind::Mock,
            model: None,
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd,
            title: Some("自定义".into()),
            permission: None,
            roster: None,
        })
        .await
        .map_err(|err| err.to_string())?;
    manager
        .send_message(&named.id, "hello", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| matches!(event, Event::TurnFinished { .. })).await?;
    let kept = manager
        .load_session(&named.id)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(kept.title, "自定义");
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn queues_steers_and_cancels() -> Result<(), String> {
    let Harness {
        manager,
        log,
        interrupts,
        dir,
        ..
    } = harness().await?;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(CreateParams {
            provider: ProviderKind::Mock,
            model: Some("fake-model".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some(dir.to_string_lossy().into_owned()),
            title: None,
            permission: Some(PermissionMode::Ask),
            roster: None,
        })
        .await
        .map_err(|err| err.to_string())?;
    manager
        .send_message(&session.id, "block", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::ApprovalRequested { .. })
    })
    .await?;
    let (queued, drop_id) = manager
        .send_message(&session.id, "drop", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    assert!(queued);
    let drop_id = drop_id.ok_or("缺少队列 ID")?;
    manager
        .cancel_queued_message(&session.id, &drop_id)
        .await
        .map_err(|err| err.to_string())?;
    let detail = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert!(detail.queue.is_empty());
    assert_eq!(detail.session.status, SessionStatus::WaitingApproval);
    let (queued, _) = manager
        .send_message(&session.id, "later", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    assert!(queued);
    let (queued, _) = manager
        .send_message(&session.id, "now", Vec::new(), true)
        .await
        .map_err(|err| err.to_string())?;
    assert!(queued);
    let queued = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?
        .queue;
    assert_eq!(
        queued.iter().map(|q| q.text.as_str()).collect::<Vec<_>>(),
        ["later", "now"]
    );
    assert!(
        manager
            .promote_queued_message(&session.id, &queued[1].id)
            .await
            .is_err()
    );
    assert_eq!(interrupts.load(Ordering::SeqCst), 0);
    manager
        .respond_approval(&session.id, "ap-1", ApprovalDecision::Allow)
        .await
        .map_err(|err| err.to_string())?;
    let mut finished = 0;
    wait_event(&mut rx, |event| {
        if matches!(event, Event::TurnFinished { ok: true, .. }) {
            finished += 1;
        }
        finished == 3
    })
    .await?;
    assert_eq!(interrupts.load(Ordering::SeqCst), 0);
    assert_eq!(
        log.lock().await.clone(),
        vec!["block".to_owned(), "later".to_owned(), "now".to_owned()]
    );
    let detail = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert!(detail.queue.is_empty());
    assert_eq!(detail.session.status, SessionStatus::Idle);
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

mod agent_switch;
mod controls;
mod extra;
mod history;
mod queue;
