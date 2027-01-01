//! 基于 SQLite FTS5 的零外置进程跨会话全文搜索索引。
//!
//! - 仅索引顶层会话的标题/路径、用户消息与助手回复文本（不索引工具原始输出与思考流，控制库体积）；
//! - 通过 `session_search_docs` 唯一键映射表与 FTS5 `rowid` 一一对应，确保更新/删除严格 `O(log N)`；
//! - 索引与查询阶段对中日韩字符按字切分并转为 FTS5 短语查询，兼顾 1~2 字中文精确检索与英文前缀匹配。

use mesh_protocol::{Event, SessionSearchHit, StreamChannel};
use sqlx::{Row, SqlitePool};

use super::codec::{as_i64, query_err};
#[cfg(test)]
pub(super) use super::search_tokens::build_fts_query;
pub(super) use super::search_tokens::{
    build_fts_query_parts, extract_snippet, format_session_meta, normalize_for_match,
    tokenize_for_fts,
};
use crate::storage::StoreError;

/// 单条索引文本上限（字符数），防止超长粘贴撑大索引体积。
pub(super) const MAX_INDEX_CHARS: usize = 16_000;
/// 默认与最大返回命中条数。
const DEFAULT_SEARCH_LIMIT: u32 = 20;
const MAX_SEARCH_LIMIT: u32 = 50;
/// 单轮正文索引读取分批大小与极端异常安全上限。
const TURN_SCAN_CHUNK: i64 = 1000;
const TURN_SCAN_MAX_ROWS: usize = 500_000;
/// 超过 32 子句后置过滤的最大扫描行数（单次流式查询，凑满即停）。
const EXTRA_TERMS_MAX_SCAN: usize = 4_096;

pub(super) const BACKFILL_DONE_KEY: &str = "fts_backfill_v2_done";
pub(super) const BACKFILL_CURSOR_KEY: &str = "fts_backfill_v2_cursor";

const CREATE_FTS_SQL: &str = "CREATE VIRTUAL TABLE IF NOT EXISTS session_search_fts USING fts5(\
    session_id UNINDEXED, source_key UNINDEXED, raw_text UNINDEXED, tokens, \
    tokenize='unicode61 remove_diacritics 2 tokenchars ''・''')";
const CREATE_DOCS_SQL: &str = "CREATE TABLE IF NOT EXISTS session_search_docs (\
    doc_id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, source_key TEXT NOT NULL, \
    UNIQUE(session_id, source_key))";
const CREATE_SESSION_DELETE_CASCADE_TRIGGER_SQL: &str = "CREATE TRIGGER IF NOT EXISTS trg_sessions_after_delete \
     AFTER DELETE ON sessions \
     BEGIN \
         DELETE FROM events WHERE session_id = OLD.id; \
         DELETE FROM collab_turns WHERE parent_id = OLD.id OR child_id = OLD.id; \
         DELETE FROM session_search_fts WHERE rowid IN ( \
             SELECT doc_id FROM session_search_docs WHERE session_id = OLD.id \
         ); \
         DELETE FROM session_search_docs WHERE session_id = OLD.id; \
     END";

const EXPECTED_FTS_COLS: &[&str] = &["session_id", "source_key", "raw_text", "tokens"];
const EXPECTED_DOCS_COLS: &[&str] = &["doc_id", "session_id", "source_key"];

async fn verify_fts_schema(pool: &SqlitePool) -> Result<(), StoreError> {
    let fts_ddl: Option<String> = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE name = 'session_search_fts' AND type = 'table'",
    )
    .fetch_optional(pool)
    .await
    .map_err(|err| StoreError::Init(format!("校验全文搜索索引结构失败: {err}")))?;
    if !fts_ddl
        .as_deref()
        .is_some_and(|sql| sql.to_ascii_lowercase().contains("fts5"))
    {
        return Err(StoreError::Init(
            "全文搜索索引表 session_search_fts 不是 FTS5 虚表，禁止继续运行".into(),
        ));
    }
    let fts_cols: Vec<(i64, String, String, i64, Option<String>, i64)> =
        sqlx::query_as("PRAGMA table_info(session_search_fts)")
            .fetch_all(pool)
            .await
            .map_err(|err| StoreError::Init(format!("校验全文搜索索引列失败: {err}")))?;
    let actual_fts: Vec<&str> = fts_cols.iter().map(|c| c.1.as_str()).collect();
    if actual_fts != EXPECTED_FTS_COLS {
        return Err(StoreError::Init(format!(
            "全文搜索索引表 session_search_fts 列定义异常（实际 {actual_fts:?}，期望 {EXPECTED_FTS_COLS:?}）"
        )));
    }
    let docs_cols: Vec<(i64, String, String, i64, Option<String>, i64)> =
        sqlx::query_as("PRAGMA table_info(session_search_docs)")
            .fetch_all(pool)
            .await
            .map_err(|err| StoreError::Init(format!("校验全文搜索映射表列失败: {err}")))?;
    let actual_docs: Vec<&str> = docs_cols.iter().map(|c| c.1.as_str()).collect();
    if !EXPECTED_DOCS_COLS.iter().all(|c| actual_docs.contains(c)) {
        return Err(StoreError::Init(format!(
            "全文搜索映射表 session_search_docs 列定义异常（实际 {actual_docs:?}）"
        )));
    }
    Ok(())
}

/// 毫秒级初始化并校验 FTS5 虚表、`rowid` 映射表与删会话级联触发器；历史回填由 `SearchIndexer` 在后台渐进执行。
pub(super) async fn ensure_search_fts(pool: &SqlitePool) -> Result<(), StoreError> {
    sqlx::query(CREATE_FTS_SQL)
        .execute(pool)
        .await
        .map_err(|err| StoreError::Init(format!("初始化全文搜索索引失败: {err}")))?;
    sqlx::query(CREATE_DOCS_SQL)
        .execute(pool)
        .await
        .map_err(|err| StoreError::Init(format!("初始化全文搜索索引映射表失败: {err}")))?;
    verify_fts_schema(pool).await?;
    sqlx::query(CREATE_SESSION_DELETE_CASCADE_TRIGGER_SQL)
        .execute(pool)
        .await
        .map_err(|err| StoreError::Init(format!("初始化会话删除级联触发器失败: {err}")))?;
    Ok(())
}

/// 在 FTS5 索引中执行跨会话全文搜索：在 SQL 层按 `session_id` 去重分组取最佳命中；
/// 当查询超过 32 子句时，对溢出必含词做 Rust 精确后置过滤，确保不静默丢词。
pub(super) async fn search_sessions(
    pool: &SqlitePool,
    query: &str,
    include_archived: bool,
    limit: Option<u32>,
) -> Result<Vec<SessionSearchHit>, StoreError> {
    let trimmed = query.trim();
    let Some((fts_query, extra_terms)) = build_fts_query_parts(trimmed) else {
        return Ok(Vec::new());
    };
    if limit == Some(0) {
        return Ok(Vec::new());
    }
    let cap = limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT) as usize;
    let mut hits = Vec::with_capacity(cap);
    if extra_terms.is_empty() {
        let rows = sqlx::query(
            "WITH matched AS MATERIALIZED ( \
                 SELECT f.rowid AS doc_rowid, f.session_id, s.updated_at, bm25(session_search_fts) AS rank \
                 FROM session_search_fts f JOIN sessions s ON s.id = f.session_id \
                 WHERE session_search_fts MATCH ?1 AND s.parent_id IS NULL AND (?2 <> 0 OR s.archived = 0)), \
             top_hits AS ( \
                 SELECT doc_rowid, session_id, updated_at, MIN(rank) AS best_rank \
                 FROM matched GROUP BY session_id ORDER BY best_rank ASC, updated_at DESC LIMIT ?3) \
             SELECT top_hits.session_id, s.title, s.cwd, s.archived, f.raw_text, top_hits.updated_at \
             FROM top_hits JOIN sessions s ON s.id = top_hits.session_id \
             JOIN session_search_fts f ON f.rowid = top_hits.doc_rowid \
             ORDER BY top_hits.best_rank ASC, top_hits.updated_at DESC",
        )
        .bind(&fts_query)
        .bind(i64::from(include_archived))
        .bind(cap as i64)
        .fetch_all(pool)
        .await
        .map_err(query_err)?;
        for row in rows {
            if hits.len() >= cap {
                break;
            }
            if let Some((hit, _)) = decode_search_row(&row, trimmed) {
                hits.push(hit);
            }
        }
        return Ok(hits);
    }

    // 超过 32 子句时改为单次有界流式查询（无 OFFSET 重排与跨批漂移），凑满 cap 个去重会话后立即终止。
    use futures_util::TryStreamExt as _;
    let mut seen_sessions = std::collections::HashSet::new();
    let mut rows = sqlx::query(
        "SELECT f.session_id, s.title, s.cwd, s.archived, f.raw_text, s.updated_at \
         FROM session_search_fts f JOIN sessions s ON s.id = f.session_id \
         WHERE session_search_fts MATCH ?1 AND s.parent_id IS NULL AND (?2 <> 0 OR s.archived = 0) \
         ORDER BY bm25(session_search_fts) ASC, s.updated_at DESC, f.rowid ASC \
         LIMIT ?3",
    )
    .bind(&fts_query)
    .bind(i64::from(include_archived))
    .bind(EXTRA_TERMS_MAX_SCAN as i64)
    .fetch(pool);
    while let Some(row) = rows.try_next().await.map_err(query_err)? {
        if let Some((hit, raw_text)) = decode_search_row(&row, trimmed) {
            if seen_sessions.contains(&hit.session_id) {
                continue;
            }
            let hay = normalize_for_match(&raw_text);
            if extra_terms.iter().all(|term| hay.contains(term.as_str())) {
                seen_sessions.insert(hit.session_id.clone());
                hits.push(hit);
                if hits.len() >= cap {
                    break;
                }
            }
        }
    }
    Ok(hits)
}

fn decode_search_row(
    row: &sqlx::sqlite::SqliteRow,
    trimmed: &str,
) -> Option<(SessionSearchHit, String)> {
    // 逐行容错解码，单条损坏会话记录不得拖垮健康会话检索（BUG-357）。
    let decoded = (|| -> Result<(SessionSearchHit, String), sqlx::Error> {
        let cwd_raw: String = row.try_get("cwd")?;
        let raw_text: String = row.try_get("raw_text")?;
        let title: String = row.try_get("title")?;
        let hit = SessionSearchHit {
            session_id: row.try_get("session_id")?,
            title,
            cwd: (!cwd_raw.trim().is_empty()).then_some(cwd_raw),
            archived: row.try_get::<i64, _>("archived")? != 0,
            snippet: extract_snippet(&raw_text, trimmed),
            updated_at: row.try_get("updated_at")?,
        };
        Ok((hit, raw_text))
    })();
    match decoded {
        Ok(pair) => Some(pair),
        Err(err) => {
            tracing::warn!("跳过损坏的搜索命中行：{err}");
            None
        }
    }
}

pub(super) enum SessionScope {
    TopLevel,
    Child,
    Missing,
    Error,
}

pub(super) async fn session_scope(pool: &SqlitePool, session_id: &str) -> SessionScope {
    let row: Result<Option<(Option<String>,)>, _> =
        sqlx::query_as("SELECT parent_id FROM sessions WHERE id = ?")
            .bind(session_id)
            .fetch_optional(pool)
            .await;
    match row {
        Ok(Some((None,))) => SessionScope::TopLevel,
        Ok(Some((Some(_),))) => SessionScope::Child,
        Ok(None) => SessionScope::Missing,
        Err(err) => {
            tracing::warn!(
                session_id,
                "查询会话搜索作用域失败，将触发进程内补建: {err}"
            );
            SessionScope::Error
        }
    }
}

/// 从上一轮起止边界分页归集一轮内全部 `text_delta` 并按序抵消 `stream_rollback`（供实时索引与跨分片回填共用）。
pub(super) async fn collect_turn_text(
    pool: &SqlitePool,
    session_id: &str,
    end_i64: i64,
) -> Result<String, StoreError> {
    let start_seq: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(seq) FROM ( \
             SELECT MAX(seq) AS seq FROM events \
             WHERE session_id = ?1 AND event_type = 'turn_started' AND seq < ?2 \
             UNION ALL \
             SELECT MAX(seq) AS seq FROM events \
             WHERE session_id = ?1 AND event_type = 'turn_finished' AND seq < ?2 \
         )",
    )
    .bind(session_id)
    .bind(end_i64)
    .fetch_one(pool)
    .await
    .map_err(query_err)?;

    let mut cursor = start_seq.unwrap_or(-1);
    let mut combined = BoundedText::default();
    let mut scanned = 0usize;
    loop {
        if scanned >= TURN_SCAN_MAX_ROWS {
            tracing::warn!(
                session_id,
                end_i64,
                scanned,
                "单轮事件数达到安全上限，停止继续扫描尾部 delta"
            );
            break;
        }
        let rows = sqlx::query(
            "SELECT seq, event_type, payload_json FROM events WHERE seq IN ( \
                 SELECT seq FROM ( \
                     SELECT seq FROM (SELECT seq FROM events WHERE session_id = ?1 AND event_type = 'text_delta' AND seq > ?2 AND seq < ?3 ORDER BY seq ASC LIMIT ?4) \
                     UNION ALL \
                     SELECT seq FROM (SELECT seq FROM events WHERE session_id = ?1 AND event_type = 'stream_rollback' AND seq > ?2 AND seq < ?3 ORDER BY seq ASC LIMIT ?4) \
                 ) ORDER BY seq ASC LIMIT ?4) ORDER BY seq ASC",
        )
        .bind(session_id)
        .bind(cursor)
        .bind(end_i64)
        .bind(TURN_SCAN_CHUNK)
        .fetch_all(pool)
        .await
        .map_err(query_err)?;
        if rows.is_empty() {
            break;
        }
        let exhausted = (rows.len() as i64) < TURN_SCAN_CHUNK;
        for row in rows {
            let Ok(seq) = row.try_get::<i64, _>("seq") else {
                continue;
            };
            cursor = seq;
            scanned += 1;
            let (Ok(kind), Ok(json)) = (
                row.try_get::<String, _>("event_type"),
                row.try_get::<String, _>("payload_json"),
            ) else {
                tracing::warn!(session_id, seq, "跳过列类型损坏的回合事件行");
                continue;
            };
            match kind.as_str() {
                "text_delta" => {
                    if let Ok(Event::TextDelta { text }) = serde_json::from_str::<Event>(&json) {
                        combined.push_capped(&text, MAX_INDEX_CHARS);
                    }
                }
                "stream_rollback" => {
                    if let Ok(Event::StreamRollback { channel, chars }) =
                        serde_json::from_str::<Event>(&json)
                    {
                        combined.rollback(channel, chars);
                    }
                }
                _ => {}
            }
        }
        if exhausted {
            break;
        }
        tokio::task::yield_now().await;
    }
    Ok(combined.into_string())
}

/// 分页归集一轮内全部 `text_delta` 并按序抵消 `stream_rollback`，以 `O(log N)` 写入 FTS5。
pub(super) async fn index_finished_turn_text(
    pool: &SqlitePool,
    session_id: &str,
    end_seq: u64,
) -> Result<(), StoreError> {
    let end_i64 = as_i64(end_seq, "end_seq")?;
    let combined = collect_turn_text(pool, session_id, end_i64).await?;
    if !combined.trim().is_empty() {
        let mut tx = pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        upsert_doc_tx(&mut tx, session_id, &format!("turn:{end_seq}"), &combined).await?;
        tx.commit().await.map_err(query_err)?;
    }
    Ok(())
}

/// 在事务内清扫已删除或已转为非顶层子会话的孤儿 FTS 行，保证全量重扫后不残留幽灵命中。
pub(super) async fn prune_non_top_level_docs_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
) -> Result<(), StoreError> {
    sqlx::query(
        "DELETE FROM session_search_fts WHERE rowid IN ( \
             SELECT d.doc_id FROM session_search_docs d \
             LEFT JOIN sessions s ON s.id = d.session_id \
             WHERE s.id IS NULL OR s.parent_id IS NOT NULL \
         )",
    )
    .execute(&mut **tx)
    .await
    .map_err(query_err)?;
    sqlx::query(
        "DELETE FROM session_search_docs WHERE session_id NOT IN ( \
             SELECT id FROM sessions WHERE parent_id IS NULL \
         )",
    )
    .execute(&mut **tx)
    .await
    .map_err(query_err)?;
    Ok(())
}

/// 清理某会话在 FTS5 与映射表中的全部文档（用于顶层会话转为子会话时移除幽灵索引）。
pub(super) async fn delete_session_docs(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<(), StoreError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    sqlx::query(
        "DELETE FROM session_search_fts WHERE rowid IN ( \
             SELECT doc_id FROM session_search_docs WHERE session_id = ?1 \
         )",
    )
    .bind(session_id)
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;
    sqlx::query("DELETE FROM session_search_docs WHERE session_id = ?1")
        .bind(session_id)
        .execute(&mut *tx)
        .await
        .map_err(query_err)?;
    tx.commit().await.map_err(query_err)?;
    Ok(())
}

/// 维护已累积字符数与超限溢出字符数的有界正文缓冲：将流式追加与尾部回滚从 `O(N)` 降为 `O(delta)`。
#[derive(Default)]
pub(super) struct BoundedText {
    buf: String,
    char_count: usize,
    overflow_chars: usize,
}

impl BoundedText {
    pub(super) fn push_capped(&mut self, delta: &str, max_chars: usize) {
        let mut remaining = max_chars.saturating_sub(self.char_count);
        if remaining == 0 {
            self.overflow_chars = self.overflow_chars.saturating_add(delta.chars().count());
            return;
        }
        let mut overflow = 0usize;
        for ch in delta.chars() {
            if remaining > 0 {
                self.buf.push(ch);
                self.char_count += 1;
                remaining -= 1;
            } else {
                overflow += 1;
            }
        }
        self.overflow_chars = self.overflow_chars.saturating_add(overflow);
    }

    pub(super) fn rollback(&mut self, channel: StreamChannel, chars: u64) {
        if channel != StreamChannel::Text || chars == 0 {
            return;
        }
        let drop_count = usize::try_from(chars).unwrap_or(usize::MAX);
        let absorbed = drop_count.min(self.overflow_chars);
        self.overflow_chars -= absorbed;
        let drop_count = drop_count - absorbed;
        if drop_count == 0 {
            return;
        }
        if drop_count >= self.char_count {
            self.buf.clear();
            self.char_count = 0;
            return;
        }
        if let Some((byte_idx, _)) = self.buf.char_indices().rev().nth(drop_count - 1) {
            self.buf.truncate(byte_idx);
            self.char_count -= drop_count;
        }
    }

    pub(super) fn into_string(self) -> String {
        self.buf
    }
}

async fn delete_doc_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    session_id: &str,
    source_key: &str,
) -> Result<(), StoreError> {
    let existing: Option<(i64,)> = sqlx::query_as(
        "SELECT doc_id FROM session_search_docs WHERE session_id = ?1 AND source_key = ?2",
    )
    .bind(session_id)
    .bind(source_key)
    .fetch_optional(&mut **tx)
    .await
    .map_err(query_err)?;
    if let Some((id,)) = existing {
        sqlx::query("DELETE FROM session_search_fts WHERE rowid = ?1")
            .bind(id)
            .execute(&mut **tx)
            .await
            .map_err(query_err)?;
        sqlx::query("DELETE FROM session_search_docs WHERE doc_id = ?1")
            .bind(id)
            .execute(&mut **tx)
            .await
            .map_err(query_err)?;
    }
    Ok(())
}

/// 经 `session_search_docs(session_id, source_key)` 唯一索引执行 `O(log N)` FTS5 覆写、插入或清空删除；
/// 插入前无条件清理同 `rowid` 孤儿记录，防止残留 FTS 行阻断新文档落库（V50-960）。
pub(super) async fn upsert_doc_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    session_id: &str,
    source_key: &str,
    raw: &str,
) -> Result<(), StoreError> {
    let bounded = crate::util::truncate_chars(raw, MAX_INDEX_CHARS);
    if bounded.is_empty() {
        return delete_doc_tx(tx, session_id, source_key).await;
    }
    let tokens = tokenize_for_fts(&bounded);
    if tokens.is_empty() {
        return delete_doc_tx(tx, session_id, source_key).await;
    }
    let existing: Option<(i64,)> = sqlx::query_as(
        "SELECT doc_id FROM session_search_docs WHERE session_id = ?1 AND source_key = ?2",
    )
    .bind(session_id)
    .bind(source_key)
    .fetch_optional(&mut **tx)
    .await
    .map_err(query_err)?;

    let doc_id = if let Some((id,)) = existing {
        id
    } else {
        sqlx::query("INSERT INTO session_search_docs (session_id, source_key) VALUES (?1, ?2)")
            .bind(session_id)
            .bind(source_key)
            .execute(&mut **tx)
            .await
            .map_err(query_err)?
            .last_insert_rowid()
    };
    sqlx::query("DELETE FROM session_search_fts WHERE rowid = ?1")
        .bind(doc_id)
        .execute(&mut **tx)
        .await
        .map_err(query_err)?;
    sqlx::query(
        "INSERT INTO session_search_fts (rowid, session_id, source_key, raw_text, tokens) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(doc_id)
    .bind(session_id)
    .bind(source_key)
    .bind(&bounded)
    .bind(&tokens)
    .execute(&mut **tx)
    .await
    .map_err(query_err)?;
    Ok(())
}

pub(super) async fn set_meta_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    key: &str,
    value: &str,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(&mut **tx)
    .await
    .map_err(query_err)?;
    Ok(())
}

pub(super) async fn clear_backfill_markers_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
) -> Result<(), StoreError> {
    sqlx::query("DELETE FROM meta WHERE key IN (?1, ?2)")
        .bind(BACKFILL_DONE_KEY)
        .bind(BACKFILL_CURSOR_KEY)
        .execute(&mut **tx)
        .await
        .map_err(query_err)?;
    Ok(())
}

pub(super) async fn mark_backfill_done_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
) -> Result<(), StoreError> {
    clear_backfill_markers_tx(tx).await?;
    set_meta_tx(tx, BACKFILL_DONE_KEY, "1").await
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
