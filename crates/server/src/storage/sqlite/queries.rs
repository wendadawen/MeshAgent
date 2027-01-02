//! 切换 Agent 档案、统计遥测查询、回合启动合批落盘与启动恢复事务。

use futures_util::TryStreamExt;
use mesh_protocol::{CollabTurn, CollabTurnStatus, Event, EventEnvelope, Session};

use super::SqliteStore;
use super::attachments::{BlobCleanupGuard, PreparedEvent, encode_for_storage};
use super::codec::{EventRow, codec_err, insert_prepared_event, query_err, write_session_tx};
use crate::storage::{AgentProfile, StoreError};

enum SessionTxExtra<'a> {
    Turn {
        collab: Option<&'a CollabTurn>,
        snapshot: bool,
        receipts: &'a [String],
    },
    None,
    AgentProfiles(Option<String>),
    ClearAutoContinuePaused,
}

impl SqliteStore {
    /// 置顶重排与各会话快照同时提交，任何一项失效均回滚。
    pub(crate) async fn save_pins(
        &self,
        sessions: &[&Session],
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let mut saved = Vec::with_capacity(sessions.len());
        if sessions.is_empty() {
            return Ok(saved);
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        for session in sessions {
            let eligible:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND pinned_at IS NOT NULL AND archived=0 AND parent_id IS NULL)")
                .bind(&session.id).fetch_one(&mut *tx).await.map_err(query_err)?;
            if !eligible {
                return Err(StoreError::Conflict("置顶会话已变化".into()));
            }
            // 推进的是整个会话的版本，一并提交先前已写入内存、尚未排到提交锁的变更。
            write_session_tx(&mut tx, session).await?;
            let prepared = encode_for_storage(
                &self.pool,
                &self.blob_tracker,
                None,
                Event::SessionUpdated {
                    session: Box::new((*session).clone()),
                },
            )
            .await?;
            saved.push(insert_prepared_event(&mut *tx, Some(&session.id), prepared).await?);
        }
        tx.commit().await.map_err(query_err)?;
        Ok(saved)
    }

    /// 读取会话内部保存的各 Agent 模型参数与原生线程标识。
    pub async fn get_agent_profiles(
        &self,
        session_id: &str,
    ) -> Result<Vec<AgentProfile>, StoreError> {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT agent_profiles_json FROM sessions WHERE id = ?")
                .bind(session_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(query_err)?;
        let Some((profiles_json,)) = row else {
            return Ok(Vec::new());
        };
        Ok(profiles_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(codec_err)?
            .unwrap_or_default())
    }

    /// 仅更新会话的 `agent_profiles_json` 字段（用于跨 Agent 交接后推进 `last_seq` 而不覆盖并发会话状态）。
    pub async fn save_agent_profiles(
        &self,
        session_id: &str,
        profiles: &[AgentProfile],
    ) -> Result<(), StoreError> {
        let profiles_json = (!profiles.is_empty())
            .then(|| serde_json::to_string(profiles))
            .transpose()
            .map_err(codec_err)?;
        let res = sqlx::query("UPDATE sessions SET agent_profiles_json = ? WHERE id = ?")
            .bind(profiles_json)
            .bind(session_id)
            .execute(&self.pool)
            .await
            .map_err(query_err)?;
        if res.rows_affected() == 0 {
            return Err(StoreError::Conflict(format!(
                "会话 {session_id} 不存在，无法保存 Agent 档案"
            )));
        }
        Ok(())
    }

    /// 统一「事务前预编码附件 -> BEGIN IMMEDIATE -> 纯 SQL 写入会话/扩展列/事件 -> commit」骨架；
    /// 若预编码中断或事务回滚，立即回收本次新建且未被数据库引用的附件文件。
    async fn write_session_and_events(
        &self,
        session: &Session,
        events: Vec<Event>,
        extra: SessionTxExtra<'_>,
        incoming: Option<(&mesh_protocol::QueuedMessage, Option<&str>)>,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let mut prepared_events: Vec<PreparedEvent> = Vec::with_capacity(events.len());
        // 进编码循环前即用 BlobCleanupGuard 逐条托管，确保任意 await 点取消都能自动回收已落盘附件。
        let mut cleanup = BlobCleanupGuard::new(
            self.pool.clone(),
            self.blob_tracker.clone(),
            self.attachments_dir.clone(),
            Vec::new(),
            Vec::new(),
        );
        for event in events {
            match encode_for_storage(
                &self.pool,
                &self.blob_tracker,
                self.attachments_dir.as_deref(),
                event,
            )
            .await
            {
                Ok(mut prepared) => {
                    cleanup.extend(
                        std::mem::take(&mut prepared.created_blobs),
                        std::mem::take(&mut prepared.blob_guards),
                    );
                    prepared_events.push(prepared);
                }
                Err(err) => {
                    drop(prepared_events);
                    cleanup.rollback().await;
                    return Err(err);
                }
            }
        }
        let tx_res: Result<Vec<EventEnvelope>, StoreError> = async {
            let mut tx = self
                .pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(query_err)?;
            if !matches!(
                extra,
                SessionTxExtra::Turn {
                    snapshot: false,
                    ..
                }
            ) {
                write_session_tx(&mut tx, session).await?;
            }
            let mut receipts = &[][..];
            let mut collab = None;
            match extra {
                SessionTxExtra::None => {}
                SessionTxExtra::Turn {
                    receipts: ids,
                    collab: record,
                    ..
                } => {
                    receipts = ids;
                    collab = record;
                }
                SessionTxExtra::AgentProfiles(profiles_json) => {
                    sqlx::query("UPDATE sessions SET agent_profiles_json = ? WHERE id = ?")
                        .bind(profiles_json)
                        .bind(&session.id)
                        .execute(&mut *tx)
                        .await
                        .map_err(query_err)?;
                }
                SessionTxExtra::ClearAutoContinuePaused => {
                    sqlx::query(
                        "UPDATE sessions SET auto_continue_paused = 0 \
                         WHERE id = ? AND auto_continue_paused != 0",
                    )
                    .bind(&session.id)
                    .execute(&mut *tx)
                    .await
                    .map_err(query_err)?;
                }
            }
            let mut envelopes = Vec::with_capacity(prepared_events.len());
            for prepared in prepared_events {
                if let Event::QueueUpdated { queue, .. } = &prepared.event {
                    super::pending::sync_queue(&mut tx, &session.id, queue, incoming).await?;
                    #[cfg(test)]
                    if self
                        .fail_append_event
                        .load(std::sync::atomic::Ordering::SeqCst)
                    {
                        return Err(StoreError::Query("模拟队列事件写盘失败".into()));
                    }
                }
                envelopes.push(insert_prepared_event(&mut *tx, Some(&session.id), prepared).await?);
            }
            if let Some(mut turn) = collab.cloned() {
                let seq = envelopes.last().map(|e| e.seq);
                if turn.status == CollabTurnStatus::Running {
                    turn.start_seq = seq;
                } else {
                    turn.end_seq = seq;
                }
                let saved = Self::upsert_turn_tx(&mut tx, &turn).await?;
                envelopes.push(self.collab_event_tx(&mut tx, saved).await?);
            }
            let changed =
                Self::ack_tx(&mut tx, &session.id, receipts, crate::util::now_ms()).await?;
            for turn in changed {
                envelopes.push(self.collab_event_tx(&mut tx, turn).await?);
            }
            tx.commit().await.map_err(query_err)?;
            Ok(envelopes)
        }
        .await;

        // 事务已提交或已回滚：提交释放活跃守卫，回滚确定性回收孤儿附件；异步取消由 Drop 触发回收。
        match tx_res {
            Ok(envelopes) => {
                cleanup.commit();
                Ok(envelopes)
            }
            Err(err) => {
                cleanup.rollback().await;
                Err(err)
            }
        }
    }

    async fn collab_event_tx(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        mut turn: mesh_protocol::CollabTurn,
    ) -> Result<EventEnvelope, StoreError> {
        let pid = turn.parent_id.clone();
        turn.error = None;
        let prepared = encode_for_storage(
            &self.pool,
            &self.blob_tracker,
            None,
            Event::CollabTurnUpdated { turn },
        )
        .await?;
        insert_prepared_event(&mut **tx, Some(&pid), prepared).await
    }

    pub(crate) async fn save_turn_events(
        &self,
        session: &Session,
        snapshot: bool,
        events: Vec<Event>,
        receipts: &[String],
        collab: Option<&CollabTurn>,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let envelopes = self
            .write_session_and_events(
                session,
                events,
                SessionTxExtra::Turn {
                    snapshot,
                    receipts,
                    collab,
                },
                None,
            )
            .await?;
        self.enqueue_search_batch(session, &envelopes);
        Ok(envelopes)
    }

    /// 在单个 `BEGIN IMMEDIATE` 事务内原子写入会话快照、各 Agent 线程档案与切换事件。
    /// `profiles` 为空时保留既有 `agent_profiles_json`，避免空切片误清空已落盘档案。
    pub async fn save_session_switch_events(
        &self,
        session: &Session,
        profiles: &[AgentProfile],
        events: Vec<Event>,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let extra = if profiles.is_empty() {
            SessionTxExtra::None
        } else {
            let profiles_json = serde_json::to_string(profiles).map_err(codec_err)?;
            SessionTxExtra::AgentProfiles(Some(profiles_json))
        };
        let envelopes = self
            .write_session_and_events(session, events, extra, None)
            .await?;
        self.enqueue_search_batch(session, &envelopes);
        Ok(envelopes)
    }

    /// 只排序覆盖索引中的序号，再按主键取正文，逐行交给统计草稿。
    pub async fn scan_session_telemetry_events(
        &self,
        session_id: &str,
        after_seq: u64,
        through_seq: u64,
        visit: &mut (dyn FnMut(EventEnvelope) + Send),
    ) -> Result<(), StoreError> {
        let mut rows = sqlx::query_as::<_,EventRow>(
            "SELECT seq, ts, session_id, payload_json, event_type FROM events WHERE seq IN (\
             SELECT seq FROM events WHERE session_id = ?1 \
             AND seq > ?2 AND seq <= ?3 AND event_type IN ('turn_finished', 'context_updated', 'agent_switched')\
             ) ORDER BY seq ASC",
        )
        .bind(session_id)
        .bind(super::codec::as_i64(after_seq, "after_seq")?)
        .bind(super::codec::as_i64(through_seq, "through_seq")?)
        .fetch(&self.pool);
        while let Some(row) = rows.try_next().await.map_err(query_err)? {
            visit(row.decode()?);
        }
        Ok(())
    }

    /// 在单个 `BEGIN IMMEDIATE` 事务内原子写入会话快照、可选解除自动继续暂停标记并追加多条会话事件。
    pub async fn save_session_events_and_resume(
        &self,
        session: &Session,
        events: Vec<Event>,
        clear_auto_continue_paused: bool,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        self.save_with_pending(session, events, clear_auto_continue_paused, None)
            .await
    }

    pub(crate) async fn save_with_pending(
        &self,
        session: &Session,
        events: Vec<Event>,
        clear_auto_continue_paused: bool,
        incoming: Option<(&mesh_protocol::QueuedMessage, Option<&str>)>,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let extra = if clear_auto_continue_paused {
            SessionTxExtra::ClearAutoContinuePaused
        } else {
            SessionTxExtra::None
        };
        let envelopes = self
            .write_session_and_events(session, events, extra, incoming)
            .await?;
        self.enqueue_search_batch(session, &envelopes);
        Ok(envelopes)
    }

    /// 经索引 `idx_sessions_parent_id` 快速判断顶层会话是否曾经派发过任意子会话。
    pub async fn has_child_sessions(&self, parent_id: &str) -> Result<bool, StoreError> {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE parent_id = ?1)")
            .bind(parent_id)
            .fetch_one(&self.pool)
            .await
            .map_err(query_err)
    }

    /// 仅返回存在过 `question_requested` 事件的未归档子会话（命中 `idx_sessions_parent_archived_created` + `idx_events_session_type_seq`），
    /// 避免 `list_collab_pending_questions` 对全部无提问冷子会话执行 N+1 三分支 `UNION ALL`。
    pub async fn list_child_sessions_with_questions(
        &self,
        parent_id: Option<&str>,
    ) -> Result<Vec<Session>, StoreError> {
        let rows = match parent_id {
            Some(pid) => {
                let sql = format!(
                    "SELECT {cols} FROM sessions s \
                     WHERE s.parent_id = ?1 AND s.archived = 0 \
                       AND EXISTS ( \
                           SELECT 1 FROM events e \
                           WHERE e.session_id = s.id AND e.event_type = 'question_requested' \
                       ) \
                     ORDER BY s.created_at ASC, s.id ASC",
                    cols = super::codec::SESSION_COLS
                );
                sqlx::query(&sql).bind(pid).fetch_all(&self.pool).await
            }
            None => {
                let sql = format!(
                    "SELECT {cols} FROM sessions s \
                     WHERE s.parent_id IS NOT NULL AND s.archived = 0 \
                       AND EXISTS ( \
                           SELECT 1 FROM events e \
                           WHERE e.session_id = s.id AND e.event_type = 'question_requested' \
                       ) \
                     ORDER BY s.created_at ASC, s.id ASC",
                    cols = super::codec::SESSION_COLS
                );
                sqlx::query(&sql).fetch_all(&self.pool).await
            }
        }
        .map_err(query_err)?;
        super::codec::decode_session_rows(rows)
    }

    /// 经部分索引 `idx_events_session_reset_seq` 以 O(1) 检索指定会话在 `after_seq` 之后最新的原生线程重置序号。
    pub async fn latest_session_switch_reset_seq(
        &self,
        session_id: &str,
        after_seq: u64,
    ) -> Result<Option<u64>, StoreError> {
        let after_i64 = super::codec::as_i64(after_seq, "after_seq")?;
        let seq: Option<i64> = sqlx::query_scalar(
            "SELECT MAX(seq) FROM events \
             WHERE session_id = ?1 AND seq > ?2 \
               AND event_type = 'context_updated' \
               AND instr(payload_json, '\"reset\":\"switch\"') > 0",
        )
        .bind(session_id)
        .bind(after_i64)
        .fetch_one(&self.pool)
        .await
        .map_err(query_err)?;
        seq.map(|v| super::codec::as_u64(v, "seq")).transpose()
    }

    /// 原子写入会话快照和对应事件（不触碰协作自动继续暂停标记）。
    pub async fn save_session_events(
        &self,
        session: &Session,
        events: Vec<Event>,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        self.save_session_events_and_resume(session, events, false)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn telemetry_scan_respects_bounds_and_reports_broken_rows() -> Result<(), StoreError> {
        let store = SqliteStore::open_in_memory().await?;
        let sample = |used| Event::ContextUpdated {
            used,
            limit: 1024,
            measured: Some(true),
            reset: None,
        };
        let before = store.append_event(Some("s"), sample(1)).await?;
        let first = store.append_event(Some("s"), sample(2)).await?;
        sqlx::query("INSERT INTO events(ts, session_id, event_type, payload_json) VALUES (1, 's', 'context_updated', 'invalid')")
            .execute(&store.pool).await.map_err(query_err)?;
        store.append_event(Some("other"), sample(3)).await?;
        let last = store.append_event(Some("s"), sample(4)).await?;
        store.append_event(Some("s"), sample(5)).await?;
        let mut seen = vec![];
        assert!(
            store
                .scan_session_telemetry_events("s", before.seq, last.seq, &mut |event| seen
                    .push(event))
                .await
                .is_err()
        );
        assert_eq!(seen, std::slice::from_ref(&first));
        store
            .scan_session_telemetry_events("s", first.seq + 1, last.seq, &mut |event| {
                seen.push(event)
            })
            .await?;
        assert_eq!(seen, [first, last]);
        Ok(())
    }

    #[tokio::test]
    async fn reset_busy_sessions_writes_idle_session_updated_and_clears_stale_queue()
    -> Result<(), StoreError> {
        use mesh_protocol::{PermissionMode, ProviderKind, QueuedMessage, SessionStatus};
        use std::collections::BTreeMap;

        let store = SqliteStore::open_in_memory().await?;
        let mk = |id: &str, parent_id: Option<&str>| Session {
            id: id.into(),
            title: id.into(),
            provider: ProviderKind::Mock,
            model: "mock".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            agent_models: BTreeMap::new(),
            cwd: None,
            permission: PermissionMode::Auto,
            status: SessionStatus::Running,
            external_id: None,
            parent_id: parent_id.map(str::to_owned),
            archived: false,
            unread: false,
            pinned_at: None,
            context_used: None,
            context_limit: 0,
            auto_compact_threshold: None,
            process_alive: true,
            active_bg_tasks: 0,
            running_commands: 0,
            pending_summary: None,
            created_at: 10,
            updated_at: 10,
            last_user_message_at: 10,
        };
        store.save_session(&mk("p1", None)).await?;
        store.save_session(&mk("c1", Some("p1"))).await?;
        store
            .append_event(
                Some("p1"),
                Event::QueueUpdated {
                    queue: vec![QueuedMessage {
                        id: "q1".into(),
                        text: "queued".into(),
                        images: vec![],
                        send_key: None,
                    }],
                    held: true,
                },
            )
            .await?;

        let since = store.latest_seq().await?;
        let mut ids = store.reset_busy_sessions(600, &[]).await?;
        ids.sort();
        assert_eq!(ids, ["c1", "p1"]);

        let catchup = store.list_events_since(since, 100).await?;
        for id in ["p1", "c1"] {
            assert!(catchup.iter().any(|env| matches!(
                &env.event,
                Event::SessionUpdated { session }
                    if session.id == id && session.status == SessionStatus::Idle && !session.process_alive
            )));
        }
        assert!(catchup.iter().any(|env| {
            env.session_id.as_deref() == Some("p1")
                && matches!(&env.event, Event::QueueUpdated { queue, held } if queue.is_empty() && !*held)
        }));
        Ok(())
    }
}
