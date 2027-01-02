//! 存储层单元测试共用夹具：RAII 临时目录、样例会话/协作轮次、事件与图片构造器。

use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mesh_protocol::{
    CollabTurn, CollabTurnStatus, Event, ImageAttachment, PermissionMode, ProviderKind, Session,
    SessionStatus,
};
use sqlx::SqlitePool;

use super::SqliteStore;
use super::codec::query_err;
use crate::storage::StoreError;

pub(super) struct TempDir(pub(super) PathBuf);

impl TempDir {
    pub(super) fn new(tag: &str) -> Result<Self, StoreError> {
        let dir = std::env::temp_dir().join(format!("mesh-sqlite-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|e| StoreError::Init(e.to_string()))?;
        Ok(Self(dir))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }

    pub(super) fn attachments_dir(&self) -> PathBuf {
        self.0.join("attachments")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) fn sample_session(
    id: &str,
    title: &str,
    cwd: &str,
    updated_at: i64,
    archived: bool,
) -> Session {
    Session {
        id: id.to_owned(),
        title: title.to_owned(),
        provider: ProviderKind::Agy,
        model: "gemini-2.5-pro".to_owned(),
        effort: Some("medium".to_owned()),
        fast: false,
        thinking: false,
        context_tier: Some("256k".to_owned()),
        agent_models: Default::default(),
        cwd: Some(cwd.to_owned()),
        permission: PermissionMode::Ask,
        status: SessionStatus::Idle,
        external_id: None,
        parent_id: None,
        archived,
        unread: false,
        pinned_at: None,
        context_used: Some(12),
        context_limit: 0,
        auto_compact_threshold: None,
        process_alive: false,
        active_bg_tasks: 0,
        running_commands: 0,
        pending_summary: None,
        created_at: 1,
        updated_at,
        last_user_message_at: updated_at,
    }
}

pub(super) fn sample_turn(
    id: &str,
    parent_id: &str,
    child_id: &str,
    round: u32,
    status: CollabTurnStatus,
) -> CollabTurn {
    CollabTurn {
        turn_id: id.to_owned(),
        parent_id: parent_id.to_owned(),
        child_id: child_id.to_owned(),
        round,
        status,
        start_seq: None,
        end_seq: None,
        error: None,
        handled_at: None,
        created_at: 100 + i64::from(round),
        finished_at: None,
    }
}

pub(super) async fn append_text(
    store: &SqliteStore,
    session_id: &str,
    text: &str,
) -> Result<u64, StoreError> {
    let ev = Event::TextDelta { text: text.into() };
    Ok(store.append_event(Some(session_id), ev).await?.seq)
}

pub(super) fn turn_finished_event(turn_id: &str, provider: Option<ProviderKind>) -> Event {
    Event::TurnFinished {
        turn_id: turn_id.into(),
        ok: true,
        interrupted: false,
        error: None,
        duration_ms: 1,
        wait_ms: 0,
        model: None,
        provider,
        usage: None,
        suppress_notify: false,
        git_base_sha: None,
        git_head_sha: None,
        unseen_steers: Vec::new(),
    }
}

pub(super) fn user_image_event(text: &str, name: &str, raw: &[u8]) -> (Event, String) {
    let b64 = STANDARD.encode(raw);
    let event = Event::UserMessage {
        text: text.into(),
        images: vec![ImageAttachment {
            name: name.into(),
            mime_type: "image/png".into(),
            data_base64: b64.clone(),
        }],
        send_key: None,
    };
    (event, b64)
}

pub(super) fn assert_user_image_b64(event: &Event, expected_b64: &str) {
    match event {
        Event::UserMessage { images, .. } => assert_eq!(images[0].data_base64, expected_b64),
        other => panic!("unexpected event: {other:?}"),
    }
}

pub(super) async fn user_version(pool: &SqlitePool) -> Result<i64, StoreError> {
    sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(pool)
        .await
        .map_err(query_err)
}

impl SqliteStore {
    pub(crate) async fn reject_session_update_for_test(
        &self,
        id: &str,
    ) -> Result<(), super::StoreError> {
        sqlx::query("CREATE TEMP TABLE rejected_sessions(id TEXT)")
            .execute(&self.pool)
            .await
            .map_err(super::query_err)?;
        sqlx::query("INSERT INTO rejected_sessions VALUES(?)")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(super::query_err)?;
        sqlx::query("CREATE TEMP TRIGGER reject_update BEFORE INSERT ON events WHEN NEW.event_type='session_updated' AND EXISTS(SELECT 1 FROM rejected_sessions WHERE id='' OR id=NEW.session_id) BEGIN SELECT RAISE(ABORT,'拒绝快照');END")
            .execute(&self.pool).await.map_err(super::query_err)?;
        Ok(())
    }
}
