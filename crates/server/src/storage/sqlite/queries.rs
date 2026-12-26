//! 切换 Agent 档案、统计遥测查询、回合启动合批落盘与启动恢复事务。

use futures_util::TryStreamExt;
use mesh_protocol::{ErrorCode, ErrorPayload, Event, EventEnvelope, Session};
use sqlx::FromRow;

use super::SqliteStore;
use super::attachments::{
    BlobCleanupGuard, PreparedEvent, cleanup_unreferenced_blobs, encode_for_storage,
};
use super::codec::{
    EventRow, SESSION_COLS, SessionRow, codec_err, insert_prepared_event, query_err,
    write_session_tx,
};
use super::collab::close_running_turns;
use crate::storage::{AgentProfile, StoreError};

enum SessionTxExtra {
    None,
    AgentProfiles(Option<String>),
    ClearAutoContinuePaused,
}

impl SqliteStore {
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
        extra: SessionTxExtra,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let mut prepared_events: Vec<PreparedEvent> = Vec::with_capacity(events.len());
        let mut created_blobs = Vec::new();
        let mut blob_guards = Vec::new();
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
                    created_blobs.append(&mut prepared.created_blobs);
                    blob_guards.append(&mut prepared.blob_guards);
                    prepared_events.push(prepared);
                }
                Err(err) => {
                    drop(blob_guards);
                    drop(prepared_events);
                    cleanup_unreferenced_blobs(
                        &self.pool,
                        &self.blob_tracker,
                        self.attachments_dir.as_deref(),
                        &created_blobs,
                    )
                    .await;
                    return Err(err);
                }
            }
        }

        let cleanup = BlobCleanupGuard::new(
            self.pool.clone(),
            self.blob_tracker.clone(),
            self.attachments_dir.clone(),
            created_blobs,
            blob_guards,
        );
        let tx_res: Result<Vec<EventEnvelope>, StoreError> = async {
            let mut tx = self
                .pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(query_err)?;
            write_session_tx(&mut tx, session).await?;
            match extra {
                SessionTxExtra::None => {}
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
                envelopes.push(insert_prepared_event(&mut *tx, Some(&session.id), prepared).await?);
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
            .write_session_and_events(session, events, extra)
            .await?;
        self.enqueue_search_batch(session, &envelopes);
        Ok(envelopes)
    }

    /// 只排序覆盖索引中的序号，再按主键取正文，逐行交给统计草稿，避免冷缓存时持有全量历史。
    pub async fn scan_session_telemetry_events(
        &self,
        session_id: &str,
        after_seq: u64,
        through_seq: u64,
        visit: &mut (dyn FnMut(EventEnvelope) + Send),
    ) -> Result<(), StoreError> {
        let mut rows = sqlx::query_as::<_, EventRow>(
            "SELECT seq, ts, session_id, payload_json FROM events WHERE seq IN (\
             SELECT seq FROM events WHERE session_id = ?1 \
             AND seq > ?2 AND seq <= ?3 AND event_type IN ('turn_finished', 'context_updated', 'agent_switched')\
             ) ORDER BY seq ASC",
        )
        .bind(session_id)
        .bind(super::codec::as_i64(after_seq, "after_seq")?)
        .bind(super::codec::as_i64(through_seq, "through_seq")?)
        .fetch(&self.pool);
        while let Some(row) = rows.try_next().await.map_err(query_err)? {
            if let Some(event) = row.decode() {
                visit(event);
            }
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
        let extra = if clear_auto_continue_paused {
            SessionTxExtra::ClearAutoContinuePaused
        } else {
            SessionTxExtra::None
        };
        let envelopes = self
            .write_session_and_events(session, events, extra)
            .await?;
        self.enqueue_search_batch(session, &envelopes);
        Ok(envelopes)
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

    /// 启动恢复：在单个 `BEGIN IMMEDIATE` 事务内复位忙碌会话、为每个被复位会话落盘中断收尾事件、
    /// 同步落库 `SessionUpdated(Idle)`（以及曾残留非空/暂停队列时的 `QueueUpdated` 清空事件）并闭合运行中协作轮次。
    /// 任一步失败整体回滚，保证“状态已复位但缺收尾事件”的中间态不会落盘；重复调用无忙碌会话时为空操作。
    pub async fn reset_busy_sessions(&self, now: i64) -> Result<Vec<String>, StoreError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        let update_sql = format!(
            "UPDATE sessions SET status = 'idle', updated_at = ? \
             WHERE status IN ('running', 'waiting_approval') RETURNING {SESSION_COLS}"
        );
        let rows = sqlx::query(&update_sql)
            .bind(now)
            .fetch_all(&mut *tx)
            .await
            .map_err(query_err)?;
        let mut recovered = Vec::with_capacity(rows.len());
        for row in rows {
            let session = SessionRow::from_row(&row)
                .map_err(query_err)?
                .into_session()?;
            recovered.push(session);
        }
        // 先写事件再闭合协作轮次，使被中断轮次的 end_seq 覆盖到该收尾事件；恢复事件均无附件，纯内存编码。
        let mut envelopes = Vec::with_capacity(recovered.len());
        let mut ids = Vec::with_capacity(recovered.len());
        for session in recovered {
            let id = session.id.clone();
            let finish_event = Event::TurnFinished {
                turn_id: format!("recovered-{now}"),
                ok: false,
                interrupted: true,
                error: Some(ErrorPayload::new(
                    ErrorCode::AgentExited,
                    "Hub 重启，上轮运行已中断",
                )),
                duration_ms: 0,
                wait_ms: 0,
                model: None,
                provider: None,
                usage: None,
                suppress_notify: false,
                git_base_sha: None,
                git_head_sha: None,
            };
            let prepared_finish =
                encode_for_storage(&self.pool, &self.blob_tracker, None, finish_event).await?;
            let finish_env = insert_prepared_event(&mut *tx, Some(&id), prepared_finish).await?;

            // 若崩溃前该会话曾广播过非空或暂停中的内存队列，补发清空事件让增量重连端同步清零。
            let latest_queue_json: Option<String> = sqlx::query_scalar(
                "SELECT payload_json FROM events \
                 WHERE session_id = ? AND event_type = 'queue_updated' \
                 ORDER BY seq DESC LIMIT 1",
            )
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(query_err)?;
            let needs_queue_clear = latest_queue_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Event>(raw).ok())
                .is_some_and(|ev| {
                    matches!(
                        ev,
                        Event::QueueUpdated { queue, held } if !queue.is_empty() || held
                    )
                });
            if needs_queue_clear {
                let clear_queue = encode_for_storage(
                    &self.pool,
                    &self.blob_tracker,
                    None,
                    Event::QueueUpdated {
                        queue: Vec::new(),
                        held: false,
                    },
                )
                .await?;
                insert_prepared_event(&mut *tx, Some(&id), clear_queue).await?;
            }

            // 以全局作用域落库最新 `Idle` 会话快照：所有按 `since_seq` 增量补齐的 Link 与通知缓存立即可收敛至 `Idle`，
            // 且不侵入单会话对话时间线历史页。
            let prepared_session = encode_for_storage(
                &self.pool,
                &self.blob_tracker,
                None,
                Event::SessionUpdated {
                    session: Box::new(session),
                },
            )
            .await?;
            insert_prepared_event(&mut *tx, None, prepared_session).await?;

            envelopes.push((id.clone(), finish_env));
            ids.push(id);
        }
        close_running_turns(&mut tx, None, now).await?;
        tx.commit().await.map_err(query_err)?;
        for (id, env) in envelopes {
            self.search.enqueue_event(Some(&id), env.seq, &env.event);
        }
        Ok(ids)
    }

    /// 直接在 SQL 层跳过子会话高吞吐正文/工具流水，按倒序分页返回可能对 Link 可见的候选事件序号。
    pub async fn recent_visible_event_seqs(
        &self,
        through: u64,
        limit: u32,
    ) -> Result<Vec<u64>, StoreError> {
        let rows: Vec<(i64,)> = sqlx::query_as(
            "SELECT e.seq \
             FROM events e \
             LEFT JOIN sessions s ON s.id = e.session_id \
             WHERE e.seq <= ?1 \
               AND NOT ( \
                 s.parent_id IS NOT NULL \
                 AND e.event_type IN ( \
                   'text_delta', 'thinking_delta', 'stream_rollback', \
                   'tool_started', 'tool_finished', 'user_message', 'user_steered' \
                 ) \
               ) \
             ORDER BY e.seq DESC \
             LIMIT ?2",
        )
        .bind(super::codec::as_i64(through, "through")?)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(query_err)?;
        rows.into_iter()
            .map(|(seq,)| super::codec::as_u64(seq, "seq"))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn telemetry_scan_respects_bounds_and_skips_broken_rows_in_order()
    -> Result<(), StoreError> {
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
        store
            .scan_session_telemetry_events("s", before.seq, last.seq, &mut |event| seen.push(event))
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
            pending_summary: None,
            created_at: 10,
            updated_at: 10,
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
                        queued_at: 12,
                    }],
                    held: true,
                },
            )
            .await?;

        let since = store.latest_seq().await?;
        let mut ids = store.reset_busy_sessions(600).await?;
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
