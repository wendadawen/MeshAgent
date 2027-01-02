//! 协作与浏览器场景共用的模拟会话、回合记录。
use mesh_protocol::{
    CollabTurn, CollabTurnStatus, Event, PermissionMode, ProviderKind, Session, SessionStatus,
    TurnKind,
};
use mesh_server::storage::SqliteStore;
use uuid::Uuid;

pub async fn seed_session(
    store: &SqliteStore,
    parent_id: Option<&str>,
    title: &str,
    permission: PermissionMode,
) -> Result<String, String> {
    let session = session(parent_id, title, permission);
    let ev = Event::SessionUpdated {
        session: Box::new(session.clone()),
    };
    store
        .save_session_events(&session, vec![ev])
        .await
        .map_err(|e| e.to_string())?;
    Ok(session.id)
}

pub fn session(parent_id: Option<&str>, title: &str, permission: PermissionMode) -> Session {
    Session {
        id: Uuid::new_v4().to_string(),
        title: title.to_owned(),
        provider: ProviderKind::Mock,
        model: "mock-fast".to_owned(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        agent_models: Default::default(),
        cwd: None,
        permission,
        status: SessionStatus::Idle,
        external_id: None,
        parent_id: parent_id.map(str::to_owned),
        archived: false,
        unread: false,
        pinned_at: None,
        context_used: None,
        context_limit: 0,
        auto_compact_threshold: None,
        process_alive: false,
        active_bg_tasks: 0,
        running_commands: 0,
        pending_summary: None,
        created_at: 1_700_000_000,
        updated_at: 1_700_000_000,
        last_user_message_at: 1_700_000_000,
    }
}

pub async fn seed_collab_turn(
    store: &SqliteStore,
    parent_id: &str,
    child_id: &str,
    round: u32,
    chunks: &[&str],
) -> Result<(String, u64, u64), String> {
    let turn_id = Uuid::new_v4().to_string();
    let start_ev = Event::TurnStarted {
        turn_id: turn_id.clone(),
        kind: TurnKind::Chat,
    };
    let started = store
        .append_event(Some(child_id), start_ev)
        .await
        .map_err(|e| e.to_string())?;
    for chunk in chunks {
        let ev = Event::TextDelta {
            text: (*chunk).to_owned(),
        };
        store
            .append_event(Some(child_id), ev)
            .await
            .map_err(|e| e.to_string())?;
    }
    let fin_ev = finished(turn_id.clone());
    let finished = store
        .append_event(Some(child_id), fin_ev)
        .await
        .map_err(|e| e.to_string())?;
    let turn = CollabTurn {
        turn_id: turn_id.clone(),
        parent_id: parent_id.into(),
        child_id: child_id.into(),
        round,
        status: CollabTurnStatus::Done,
        start_seq: Some(started.seq),
        end_seq: Some(finished.seq),
        error: None,
        handled_at: None,
        created_at: 1_700_000_010,
        finished_at: Some(1_700_000_020),
    };
    store
        .upsert_collab_turn(&turn)
        .await
        .map_err(|e| e.to_string())?;
    Ok((turn_id, started.seq, finished.seq))
}

pub fn finished(turn_id: String) -> Event {
    Event::TurnFinished {
        turn_id,
        ok: true,
        interrupted: false,
        error: None,
        duration_ms: 10,
        wait_ms: 0,
        model: Some("mock-fast".into()),
        provider: Some(ProviderKind::Mock),
        usage: None,
        suppress_notify: false,
        git_base_sha: None,
        git_head_sha: None,
        unseen_steers: Vec::new(),
    }
}
