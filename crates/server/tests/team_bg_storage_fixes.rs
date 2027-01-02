//! 针对 `team`、`workspace/bg_tasks`、`storage/sqlite` 缺陷修复的确定性集成回归测试。

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mesh_protocol::{
    Event, ExternalMcpServer, ImageAttachment, PermissionMode, ProviderKind, Session, SessionStatus,
};
use mesh_providers::{MockDriver, ProviderRegistry};
use tokio::sync::broadcast;

use mesh_server::sessions::SessionManager;
use mesh_server::storage::{SqliteStore, StoredLink};
use mesh_server::team::TeamCoordinator;
use mesh_server::workspace::BackgroundTaskManager;

type TestResult = Result<(), Box<dyn Error>>;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!("mesh-fix-it-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn bug_042_read_log_honors_max_chars_below_256() -> TestResult {
    let dir = TempDir::new("bug042")?;
    let (tx, _rx) = broadcast::channel(16);
    let bg = BackgroundTaskManager::new(tx, dir.0.clone());
    let info = bg
        .spawn_command(
            "s1",
            dir.0.clone(),
            None,
            "printf '0123456789abcdef'".into(),
            false,
        )
        .await?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        if let Some(t) = bg.list("s1").await.into_iter().find(|t| t.id == info.id)
            && t.status != mesh_protocol::BgTaskStatus::Running
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "命令超时未退出");
        tokio::task::yield_now().await;
    }
    let (tail, truncated) = bg.read_log("s1", &info.id, 6).await?;
    assert_eq!(tail, "abcdef");
    assert!(truncated);
    bg.shutdown().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn bug_235_and_945_team_coordinator_rejects_symlink_and_cleans_on_drop() -> TestResult {
    let dir = TempDir::new("bug235")?;
    let outside = TempDir::new("bug235-out")?;
    std::os::unix::fs::symlink(&outside.0, dir.0.join("runtime"))?;
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let mut reg = ProviderRegistry::new();
    reg.register(Arc::new(MockDriver::new()));
    let sessions = Arc::new(SessionManager::new(store, Arc::new(reg), dir.0.clone()));
    assert!(
        TeamCoordinator::start(Arc::clone(&sessions), dir.0.clone())
            .await
            .is_err(),
        "runtime 为软链时 TeamCoordinator::start 必须拒绝启动"
    );

    let clean = TempDir::new("bug945")?;
    let store2 = Arc::new(SqliteStore::open_in_memory().await?);
    let mut reg2 = ProviderRegistry::new();
    reg2.register(Arc::new(MockDriver::new()));
    let sessions2 = Arc::new(SessionManager::new(store2, Arc::new(reg2), clean.0.clone()));
    let coord = TeamCoordinator::start(Arc::clone(&sessions2), clean.0.clone()).await?;
    let weak = Arc::downgrade(&coord);
    drop(coord);
    assert!(weak.upgrade().is_none(), "Drop 后不得存在强引用环泄漏");
    Ok(())
}

#[tokio::test]
async fn bug_333_337_338_356_358_915_920_921_storage_fixes() -> TestResult {
    let dir = TempDir::new("storage")?;
    let store = SqliteStore::open(&dir.0).await?;

    // BUG-915: reject invalid base64 on write instead of storing arbitrary garbage in SQLite.
    let bad_img = Event::UserMessage {
        text: "bad".into(),
        images: vec![ImageAttachment {
            name: "bad.png".into(),
            mime_type: "image/png".into(),
            data_base64: "not-valid-base64!!!".into(),
        }],
        send_key: None,
    };
    assert!(store.append_event(Some("s1"), bad_img).await.is_err());

    // BUG-333: line-wrapped base64 must be externalized instead of bypassing blob storage.
    let raw = vec![7u8; 512];
    let mut wrapped = String::new();
    for (i, chunk) in STANDARD.encode(&raw).as_bytes().chunks(60).enumerate() {
        if i > 0 {
            wrapped.push('\n');
        }
        wrapped.push_str(std::str::from_utf8(chunk)?);
    }
    let ok_ev = Event::UserMessage {
        text: "wrapped".into(),
        images: vec![ImageAttachment {
            name: "wrapped.png".into(),
            mime_type: "image/png".into(),
            data_base64: wrapped,
        }],
        send_key: None,
    };
    store.append_event(Some("s1"), ok_ev).await?;
    let raw_pool =
        sqlx::SqlitePool::connect(&format!("sqlite://{}", dir.0.join("mesh.db").display())).await?;
    let stored_json: String =
        sqlx::query_scalar("SELECT payload_json FROM events WHERE session_id = 's1' LIMIT 1")
            .fetch_one(&raw_pool)
            .await?;
    assert!(
        stored_json.contains("mesh-blob:sha256:"),
        "折行 Base64 必须外置为 blob 引用: {stored_json}"
    );

    // BUG-920: plain text mentioning mesh-blob:sha256:<digest> must NOT pin an orphan blob.
    let fake_digest = "a".repeat(64);
    let bucket = dir.0.join("attachments").join("aa");
    std::fs::create_dir_all(&bucket)?;
    let orphan_bin = bucket.join(format!("{fake_digest}.bin"));
    std::fs::write(&orphan_bin, b"orphan")?;
    // BUG-338: stale .*.tmp must also be cleaned and allow empty bucket removal.
    let orphan_tmp = bucket.join(".stale.tmp");
    std::fs::write(&orphan_tmp, b"tmp")?;
    store
        .append_event(
            Some("s1"),
            Event::UserMessage {
                text: format!("mention mesh-blob:sha256:{fake_digest}"),
                images: Vec::new(),
                send_key: None,
            },
        )
        .await?;
    let removed = store.prune_orphan_attachments().await?;
    assert_eq!(removed, 2);
    assert!(!orphan_bin.exists());
    assert!(!orphan_tmp.exists());
    assert!(!bucket.exists(), "空分桶目录应被回收");

    // BUG-337: extreme sequence cursors must return gracefully instead of Codec/Storage error.
    assert!(
        store
            .list_session_events_before("s1", Some(u64::MAX), 10)
            .await
            .is_ok()
    );
    assert!(
        store
            .list_session_events_range("s1", Some(i64::MAX as u64), Some(u64::MAX), 10)
            .await?
            .is_empty()
    );

    // BUG-358: negative seq row must not break latest_seq().
    sqlx::query("INSERT INTO events (seq, ts, session_id, event_type, payload_json) VALUES (-5, 0, 's1', 'text_delta', '{}')")
        .execute(&raw_pool)
        .await?;
    let _ = store.latest_seq().await?;

    // 损坏的名称导致完整列表报错，不影响单条健康记录和只投影哈希的查询。
    store
        .save_link(&StoredLink {
            info: mesh_protocol::LinkInfo {
                id: "link-ok".into(),
                name: "ok".into(),
                last_seen_at: 10,
            },
            token_hash: "h-ok".into(),
            paired_at: 10,
        })
        .await?;
    sqlx::query("INSERT INTO links (id, name, token_hash, paired_at, last_seen_at) VALUES ('link-bad', X'FF', 'h-bad', 'nan', 1)")
        .execute(&raw_pool)
        .await?;
    assert!(store.list_links().await.is_err());
    assert_eq!(
        store.get_link("link-ok").await?.ok_or("有效连接丢失")?.id,
        "link-ok"
    );
    assert_eq!(store.list_link_token_hashes().await?.len(), 2);
    assert!(store.delete_link("link-bad").await?);
    let links = store.list_links().await?;
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].id, "link-ok");

    // BUG-921: case-insensitive duplicate external MCP name must be rejected.
    let mcp = ExternalMcpServer {
        name: "MyMcp".into(),
        command: "echo".into(),
        args: Vec::new(),
        env: Vec::new(),
    };
    store.save_external_mcp(&mcp, None).await?;
    let mut dup = mcp;
    dup.name = "mymcp".into();
    assert!(
        store.save_external_mcp(&dup, None).await.is_err(),
        "仅大小写不同的重名 MCP 必须被拒绝"
    );

    // BUG-362: > 500 event_types must not trigger SQLite compound SELECT limit.
    let many_types: Vec<String> = (0..520).map(|i| format!("t{i}")).collect();
    let refs: Vec<&str> = many_types.iter().map(String::as_str).collect();
    let _ = store
        .list_session_events_range_by_types("s1", None, None, &refs, 10)
        .await?;

    store
        .save_session(&Session {
            id: "s1".into(),
            title: "t".into(),
            provider: ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            status: SessionStatus::Idle,
            permission: PermissionMode::Auto,
            external_id: None,
            agent_models: Default::default(),
            context_used: None,
            context_limit: 0,
            auto_compact_threshold: None,
            process_alive: false,
            active_bg_tasks: 0,
            running_commands: 0,
            pending_summary: None,
            unread: false,
            pinned_at: None,
            archived: false,
            parent_id: None,
            created_at: 0,
            updated_at: 0,
            last_user_message_at: 0,
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn offline_cleanup_removes_retired_tail_and_keeps_newest_turn_user_message() -> TestResult {
    let dir = TempDir::new("bug770-891")?;
    let store = SqliteStore::open(&dir.0).await?;
    let valid = store
        .append_event(
            Some("s1"),
            Event::UserMessage {
                text: "keep-me".into(),
                images: Vec::new(),
                send_key: None,
            },
        )
        .await?;

    // 当前库读到退役行应报错。旧库首次启动按批次清理，再打开仍保持原始高水位。
    let raw_pool =
        sqlx::SqlitePool::connect(&format!("sqlite://{}", dir.0.join("mesh.db").display())).await?;
    let mut tx = raw_pool.begin().await?;
    for i in 1..=1000i64 {
        sqlx::query("INSERT INTO events (seq, ts, session_id, event_type, payload_json) VALUES (?, 0, 's1', 'retired', '{}')")
            .bind(valid.seq as i64 + i)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    assert!(
        store
            .list_session_events_before("s1", None, 1)
            .await
            .is_err()
    );
    sqlx::query("DELETE FROM meta WHERE key='event_contract'")
        .execute(&raw_pool)
        .await?;
    raw_pool.close().await;
    store.close().await;
    let store = SqliteStore::open(&dir.0).await?;
    assert_eq!(store.latest_seq().await?, valid.seq + 1000);
    let latest = store.list_session_events_before("s1", None, 1).await?;
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].seq, valid.seq);

    // BUG-891: newest turn with oversized image UserMessage must NOT be beheaded.
    let big_b64 = STANDARD.encode(vec![9u8; 2_100_000]);
    store
        .append_event(
            Some("s2"),
            Event::UserMessage {
                text: "big-image".into(),
                images: vec![ImageAttachment {
                    name: "big.png".into(),
                    mime_type: "image/png".into(),
                    data_base64: big_b64,
                }],
                send_key: None,
            },
        )
        .await?;
    store
        .append_event(
            Some("s2"),
            Event::TurnStarted {
                turn_id: "t1".into(),
                kind: mesh_protocol::TurnKind::Chat,
            },
        )
        .await?;
    store
        .append_event(
            Some("s2"),
            Event::TurnFinished {
                turn_id: "t1".into(),
                ok: true,
                interrupted: false,
                error: None,
                duration_ms: 0,
                wait_ms: 0,
                model: None,
                provider: None,
                usage: None,
                suppress_notify: false,
                git_base_sha: None,
                git_head_sha: None,
                unseen_steers: Vec::new(),
            },
        )
        .await?;
    let candidates = store.history_candidates("s2", None, 10).await?;
    let (page, _) = store
        .finish_history_page(candidates, 2 * 1024 * 1024)
        .await?;
    assert!(
        page.iter()
            .any(|e| matches!(e.event, Event::UserMessage { .. })),
        "最新回合含大图时不得把 UserMessage 截断丢弃"
    );
    Ok(())
}
