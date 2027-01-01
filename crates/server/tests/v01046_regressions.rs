//! v0.10.46 专项集成回归：定时器不计入可中断后台任务、异步提问实时插话与摘要联动、Claude 缓存 TTL 与用户发消息排序。

use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use mesh_protocol::{
    ApprovalDecision, ClaudeCacheTtl, ClaudeCacheTtlConfig, Event, PermissionMode, ProviderInfo,
    ProviderKind, QuestionItem,
};
use mesh_providers::{
    DriverEvent, DriverProcessStatus, DriverSession, MockDriver, ProviderError, ProviderRegistry,
    SessionDriver, SessionLaunchSpec, TurnInput,
};
use mesh_server::sessions::{CreateChildParams, CreateSessionParams, SessionManager};
use mesh_server::storage::SqliteStore;
use mesh_server::workspace::BackgroundTaskManager;
use tokio::sync::{broadcast, mpsc};

type TestResult = Result<(), Box<dyn Error>>;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!("mesh-v46-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct DeferredTestSession {
    tx: mpsc::UnboundedSender<DriverEvent>,
    allow_steer: bool,
    steered: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl DriverSession for DeferredTestSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        if input.text == "ask-mid-turn" {
            let _ = self.tx.send(DriverEvent::QuestionRequested {
                question_id: "q-async-1".into(),
                items: vec![QuestionItem {
                    id: "i1".into(),
                    prompt: "确认旧进程怎么处理？".into(),
                    options: Vec::new(),
                    multi_select: false,
                    required: false,
                    allow_text: true,
                }],
                deferred: true,
            });
        }
        Ok(())
    }

    async fn steer(&self, input: &TurnInput) -> Result<(), ProviderError> {
        if !self.allow_steer {
            return Err(ProviderError::Unsupported("不支持插话".into()));
        }
        self.steered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(input.text.clone());
        Ok(())
    }

    async fn respond_approval(&self, _: &str, _: ApprovalDecision) -> Result<(), ProviderError> {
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

    async fn process_status(&self) -> DriverProcessStatus {
        DriverProcessStatus {
            alive: true,
            pid: None,
        }
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        Ok(())
    }
}

struct DeferredTestDriver {
    allow_steer: bool,
    steered: Arc<Mutex<Vec<String>>>,
    captured_specs: Arc<Mutex<Vec<SessionLaunchSpec>>>,
    kind: ProviderKind,
}

#[async_trait]
impl SessionDriver for DeferredTestDriver {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn probe(&self) -> ProviderInfo {
        let mut info = MockDriver::new().probe().await;
        info.kind = self.kind;
        info.native_steer = self.allow_steer;
        info
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        self.captured_specs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(spec);
        let (tx, rx) = mpsc::unbounded_channel();
        Ok((
            Box::new(DeferredTestSession {
                tx,
                allow_steer: self.allow_steer,
                steered: Arc::clone(&self.steered),
            }),
            rx,
        ))
    }
}

fn new_params(provider: ProviderKind, title: &str) -> CreateSessionParams {
    CreateSessionParams {
        provider,
        model: Some("mock-fast".into()),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        cwd: None,
        title: Some(title.into()),
        permission: Some(PermissionMode::Auto),
    }
}

#[tokio::test]
async fn timer_bg_task_does_not_count_as_interruptible_active_bg_task() -> TestResult {
    let dir = TempDir::new("timer-bg-count")?;
    let (tx, _rx) = broadcast::channel(16);
    let bg = BackgroundTaskManager::new(tx, dir.0.clone());
    // 持久化定时器可随 Hub 重启无缝恢复，绝不能虚增 active_task_count 误报阻塞更新。
    let timer = bg
        .schedule_timer("s1", None, 3600, "晚间巡检".to_string())
        .await?;
    assert_eq!(bg.active_task_count().await, 0);
    // 真正运行中的子进程后台命令必须计入活跃后台任务。
    let cmd = bg
        .spawn_command(
            "s1",
            dir.0.clone(),
            Some("sleep-cmd".to_string()),
            "sleep 10".to_string(),
            false,
        )
        .await?;
    assert_eq!(bg.active_task_count().await, 1);
    let _ = bg.stop("s1", &cmd.id).await;
    let _ = bg.stop("s1", &timer.id).await;
    assert_eq!(bg.active_task_count().await, 0);
    bg.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn deferred_question_steers_immediately_and_fallback_clears_and_restores_summary()
-> TestResult {
    // 1. 支持原生插话（如 Codex）：运行中回答异步提问直接走 steer，不落排队栏且立即闭合提问与清空首页摘要。
    let steered = Arc::new(Mutex::new(Vec::new()));
    let mut reg1 = ProviderRegistry::new();
    reg1.register(Arc::new(DeferredTestDriver {
        allow_steer: true,
        steered: Arc::clone(&steered),
        captured_specs: Arc::new(Mutex::new(Vec::new())),
        kind: ProviderKind::Codex,
    }));
    let dir1 = TempDir::new("deferred-steer")?;
    let store1 = Arc::new(SqliteStore::open_in_memory().await?);
    let m1 = SessionManager::new(store1, Arc::new(reg1), dir1.0.clone());
    let mut rx1 = m1.subscribe();
    let s1 = m1
        .create_session(new_params(ProviderKind::Codex, "Codex异步提问"))
        .await?;
    m1.send_message(&s1.id, "ask-mid-turn", Vec::new(), false)
        .await?;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Ok(env) = rx1.recv().await {
            if matches!(env.event, Event::QuestionRequested { .. }) {
                break;
            }
        }
    })
    .await?;
    // 回答文本即使以 '/' 开头也不应被斜杠命令拦截，必须直接实时插话并立即闭合提问。
    m1.respond_question(&s1.id, "q-async-1", "/tmp/clean-old-proc")
        .await?;
    let d1 = m1.get_session_detail(&s1.id, None).await?;
    assert!(
        d1.queue.is_empty(),
        "支持插话的驱动回答异步提问绝不能落入排队栏"
    );
    assert!(
        d1.pending_questions.is_empty(),
        "插话成功后异步提问必须立即闭合"
    );
    assert!(
        d1.session.pending_summary.is_none(),
        "首页待处理摘要必须立即清空"
    );
    assert_eq!(
        steered.lock().unwrap_or_else(|e| e.into_inner()).as_slice(),
        ["/tmp/clean-old-proc"]
    );
    m1.shutdown_all().await;

    // 2. 不支持插话的驱动：回答退回排队时同步清空首页 pending_summary 与 list_pending，取消排队后自动恢复。
    let mut reg2 = ProviderRegistry::new();
    reg2.register(Arc::new(DeferredTestDriver {
        allow_steer: false,
        steered: Arc::new(Mutex::new(Vec::new())),
        captured_specs: Arc::new(Mutex::new(Vec::new())),
        kind: ProviderKind::Claude,
    }));
    let dir2 = TempDir::new("deferred-fallback")?;
    let store2 = Arc::new(SqliteStore::open_in_memory().await?);
    let m2 = SessionManager::new(store2, Arc::new(reg2), dir2.0.clone());
    let mut rx2 = m2.subscribe();
    let s2 = m2
        .create_session(new_params(ProviderKind::Claude, "Claude异步提问"))
        .await?;
    m2.send_message(&s2.id, "ask-mid-turn", Vec::new(), false)
        .await?;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Ok(env) = rx2.recv().await {
            if matches!(env.event, Event::QuestionRequested { .. }) {
                break;
            }
        }
    })
    .await?;
    m2.respond_question(&s2.id, "q-async-1", "排队答案").await?;
    let d2 = m2.get_session_detail(&s2.id, None).await?;
    assert_eq!(d2.queue.len(), 1);
    assert!(
        d2.session.pending_summary.is_none(),
        "已回答入队后首页不得继续显示待处理"
    );
    assert!(m2.list_pending().await.1.is_empty());
    let qid = d2.queue[0].id.clone();
    let _ = m2.cancel_queued_message(&s2.id, &qid).await?;
    let d2_after = m2.get_session_detail(&s2.id, None).await?;
    assert!(
        d2_after.session.pending_summary.is_some(),
        "取消排队答案后待处理摘要应恢复"
    );
    assert_eq!(m2.list_pending().await.1.len(), 1);
    m2.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn user_message_order_and_claude_cache_ttl_route_by_session_role() -> TestResult {
    let claude_specs = Arc::new(Mutex::new(Vec::new()));
    let mut reg = ProviderRegistry::new();
    reg.register(Arc::new(DeferredTestDriver {
        allow_steer: false,
        steered: Arc::new(Mutex::new(Vec::new())),
        captured_specs: Arc::clone(&claude_specs),
        kind: ProviderKind::Claude,
    }));
    let dir = TempDir::new("ttl-and-order")?;
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let m = SessionManager::new(store, Arc::new(reg), dir.0.clone());
    let main_s = m
        .create_session(new_params(ProviderKind::Claude, "主会话"))
        .await?;
    let other_s = m
        .create_session(new_params(ProviderKind::Claude, "置顶一号"))
        .await?;
    let p_main = m.pin_session(&main_s.id, true).await?;
    let _p_other = m.pin_session(&other_s.id, true).await?;
    let reordered = m
        .reorder_pinned_sessions(&[other_s.id.clone(), main_s.id.clone()])
        .await?;
    assert!(reordered[0].id == other_s.id && reordered[0].pinned_at > reordered[1].pinned_at);
    let before_sys = m.get_session(&main_s.id).await?;
    // 系统定时唤醒不得改变 last_user_message_at 或 pinned_at。
    let _ = m.send_system_message(&main_s.id, "定时巡检".into()).await?;
    let after_sys = m.get_session(&main_s.id).await?;
    assert_eq!(
        after_sys.last_user_message_at,
        before_sys.last_user_message_at
    );
    assert_eq!(after_sys.pinned_at, before_sys.pinned_at);
    assert!(p_main.pinned_at.is_some());
    // 用户主动发消息立即推进 last_user_message_at 并将已置顶会话上浮至首位。
    let _ = m
        .send_message(&main_s.id, "用户新消息", Vec::new(), false)
        .await?;
    let after_user = m.get_session(&main_s.id).await?;
    let other_now = m.get_session(&other_s.id).await?;
    assert!(
        after_user.pinned_at > other_now.pinned_at,
        "用户发消息后已置顶会话应上浮至首位"
    );
    assert!(after_user.last_user_message_at >= before_sys.last_user_message_at);

    // 子会话启动规格必须自动将主 TTL 降为 subagent=5m，而主会话保持 1h/5m。
    let child_s = m
        .create_child_session(CreateChildParams {
            id: uuid::Uuid::new_v4().to_string(),
            parent_id: main_s.id.clone(),
            provider: ProviderKind::Claude,
            model: "mock-fast".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            title: "子代理".into(),
            permission: PermissionMode::Auto,
        })
        .await?;
    m.wake_session(&child_s.id).await?;
    {
        let captured = claude_specs.lock().unwrap_or_else(|e| e.into_inner());
        assert!(captured.len() >= 2);
        assert_eq!(
            captured[0].claude_cache_ttl,
            Some(ClaudeCacheTtlConfig {
                main: ClaudeCacheTtl::OneHour,
                subagent: ClaudeCacheTtl::FiveMin,
            })
        );
        assert_eq!(
            captured.last().and_then(|s| s.claude_cache_ttl),
            Some(ClaudeCacheTtlConfig {
                main: ClaudeCacheTtl::FiveMin,
                subagent: ClaudeCacheTtl::FiveMin,
            })
        );
    }
    m.shutdown_all().await;
    Ok(())
}
