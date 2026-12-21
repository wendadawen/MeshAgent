//! 基于 SQLite FTS5 的零外置进程跨会话全文搜索索引。
//!
//! - 仅索引顶层会话的标题/路径、用户消息与助手回复文本（不索引工具原始输出与思考流，控制库体积）；
//! - 索引与查询阶段对中日韩字符按字切分并转为 FTS5 短语查询，兼顾 1~2 字中文精确检索与英文前缀匹配。

use std::collections::{HashMap, HashSet};

use mesh_protocol::{Event, Session, SessionSearchHit};
use sqlx::{Row, SqlitePool};

use super::codec::{as_i64, query_err};
use crate::storage::StoreError;

/// 单条索引文本上限（字符数），防止超长粘贴撑大索引体积。
const MAX_INDEX_CHARS: usize = 16_000;
/// 默认与最大返回命中条数。
const DEFAULT_SEARCH_LIMIT: u32 = 20;
const MAX_SEARCH_LIMIT: u32 = 50;

const CREATE_FTS_SQL: &str = "CREATE VIRTUAL TABLE IF NOT EXISTS session_search_fts USING fts5(\
    session_id UNINDEXED, \
    source_key UNINDEXED, \
    raw_text UNINDEXED, \
    tokens, \
    tokenize='unicode61 remove_diacritics 2'\
)";

/// 确保 FTS5 索引表已就绪；若旧 v4 库已有会话而索引表为空，则自动一次性回填。
pub(super) async fn ensure_search_fts(pool: &SqlitePool) -> Result<(), StoreError> {
    sqlx::query(CREATE_FTS_SQL)
        .execute(pool)
        .await
        .map_err(|err| StoreError::Init(format!("初始化全文搜索索引失败: {err}")))?;
    let fts_has_rows: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM session_search_fts)")
        .fetch_one(pool)
        .await
        .map_err(query_err)?;
    if fts_has_rows != 0 {
        return Ok(());
    }
    let has_sessions: i64 =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE parent_id IS NULL)")
            .fetch_one(pool)
            .await
            .map_err(query_err)?;
    if has_sessions != 0 {
        backfill_existing(pool).await?;
    }
    Ok(())
}

/// 同步更新顶层会话的标题与目录元数据索引。
pub(super) async fn index_session_meta(pool: &SqlitePool, session: &Session) {
    if session.parent_id.is_some() {
        return;
    }
    let raw = format_session_meta(&session.title, session.cwd.as_deref().unwrap_or(""));
    if let Err(err) = upsert_doc(pool, &session.id, "meta", &raw).await {
        tracing::debug!(session_id = %session.id, "更新会话搜索元数据索引失败: {err}");
    }
}

/// 按事件类型增量维护全文搜索索引：只收用户消息与回合助手正文，跳过工具输出与思考流。
pub(super) async fn index_event_if_searchable(
    pool: &SqlitePool,
    session_id: Option<&str>,
    seq: u64,
    event: &Event,
) {
    let Some(sid) = session_id else {
        return;
    };
    let res = match event {
        Event::UserMessage { text, .. } | Event::UserSteered { text, .. } => {
            if text.trim().is_empty() || !is_top_level_session(pool, sid).await {
                return;
            }
            upsert_doc(pool, sid, &format!("msg:{seq}"), text).await
        }
        Event::TurnFinished { .. } => {
            if !is_top_level_session(pool, sid).await {
                return;
            }
            index_finished_turn_text(pool, sid, seq).await
        }
        _ => return,
    };
    if let Err(err) = res {
        tracing::debug!(session_id = sid, seq, "更新事件搜索索引失败: {err}");
    }
}

/// 在 FTS5 索引中执行跨会话全文搜索，返回按相关性与时间排序、按会话去重后的命中片段。
pub(super) async fn search_sessions(
    pool: &SqlitePool,
    query: &str,
    include_archived: bool,
    limit: Option<u32>,
) -> Result<Vec<SessionSearchHit>, StoreError> {
    let trimmed = query.trim();
    let Some(fts_query) = build_fts_query(trimmed) else {
        return Ok(Vec::new());
    };
    let cap = limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT) as usize;
    let fetch_limit = (cap * 4).min(200) as i64;
    let rows = sqlx::query(
        "SELECT f.session_id, s.title, s.cwd, s.archived, f.raw_text, s.updated_at \
         FROM session_search_fts f \
         JOIN sessions s ON s.id = f.session_id \
         WHERE session_search_fts MATCH ?1 \
           AND s.parent_id IS NULL \
           AND (?2 <> 0 OR s.archived = 0) \
         ORDER BY bm25(session_search_fts), s.updated_at DESC \
         LIMIT ?3",
    )
    .bind(&fts_query)
    .bind(i64::from(include_archived))
    .bind(fetch_limit)
    .fetch_all(pool)
    .await
    .map_err(query_err)?;

    let mut seen = HashSet::with_capacity(cap);
    let mut hits = Vec::with_capacity(cap);
    for row in rows {
        let session_id: String = row.try_get("session_id").map_err(query_err)?;
        if !seen.insert(session_id.clone()) {
            continue;
        }
        let title: String = row.try_get("title").map_err(query_err)?;
        let cwd_raw: String = row.try_get("cwd").map_err(query_err)?;
        let archived: i64 = row.try_get("archived").map_err(query_err)?;
        let raw_text: String = row.try_get("raw_text").map_err(query_err)?;
        let updated_at: i64 = row.try_get("updated_at").map_err(query_err)?;
        hits.push(SessionSearchHit {
            session_id,
            title,
            cwd: (!cwd_raw.trim().is_empty()).then_some(cwd_raw),
            archived: archived != 0,
            snippet: extract_snippet(&raw_text, trimmed),
            updated_at,
        });
        if hits.len() >= cap {
            break;
        }
    }
    Ok(hits)
}

async fn is_top_level_session(pool: &SqlitePool, session_id: &str) -> bool {
    let row: Result<Option<(Option<String>,)>, _> =
        sqlx::query_as("SELECT parent_id FROM sessions WHERE id = ?")
            .bind(session_id)
            .fetch_optional(pool)
            .await;
    matches!(row, Ok(Some((None,))))
}

async fn index_finished_turn_text(
    pool: &SqlitePool,
    session_id: &str,
    end_seq: u64,
) -> Result<(), StoreError> {
    let end_i64 = as_i64(end_seq, "end_seq")?;
    let start_seq: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(seq) FROM events \
         WHERE session_id = ?1 AND seq < ?2 AND event_type IN ('turn_started', 'turn_finished')",
    )
    .bind(session_id)
    .bind(end_i64)
    .fetch_one(pool)
    .await
    .map_err(query_err)?;
    let lower = start_seq.unwrap_or(0);
    let payloads: Vec<(String,)> = sqlx::query_as(
        "SELECT payload_json FROM events \
         WHERE session_id = ?1 AND seq > ?2 AND seq < ?3 AND event_type = 'text_delta' \
         ORDER BY seq ASC LIMIT 4000",
    )
    .bind(session_id)
    .bind(lower)
    .bind(end_i64)
    .fetch_all(pool)
    .await
    .map_err(query_err)?;
    let mut combined = String::new();
    let mut chars = 0usize;
    for (json,) in payloads {
        if let Ok(Event::TextDelta { text }) = serde_json::from_str::<Event>(&json) {
            for ch in text.chars() {
                if chars >= MAX_INDEX_CHARS {
                    break;
                }
                combined.push(ch);
                chars += 1;
            }
        }
        if chars >= MAX_INDEX_CHARS {
            break;
        }
    }
    if !combined.trim().is_empty() {
        upsert_doc(pool, session_id, &format!("turn:{end_seq}"), &combined).await?;
    }
    Ok(())
}

async fn backfill_existing(pool: &SqlitePool) -> Result<(), StoreError> {
    let sessions: Vec<(String, String, String)> =
        sqlx::query_as("SELECT id, title, cwd FROM sessions WHERE parent_id IS NULL")
            .fetch_all(pool)
            .await
            .map_err(query_err)?;
    if sessions.is_empty() {
        return Ok(());
    }
    let top_ids: HashSet<&str> = sessions.iter().map(|(id, _, _)| id.as_str()).collect();
    let rows: Vec<(i64, Option<String>, String, String)> = sqlx::query_as(
        "SELECT seq, session_id, event_type, payload_json FROM events \
         WHERE event_type IN ('user_message', 'user_steered', 'text_delta', 'turn_started', 'turn_finished') \
         ORDER BY seq ASC",
    )
    .fetch_all(pool)
    .await
    .map_err(query_err)?;

    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    for (id, title, cwd) in &sessions {
        let meta = format_session_meta(title, cwd);
        insert_doc_tx(&mut tx, id, "meta", &meta).await?;
    }
    let mut buffers: HashMap<String, (String, usize)> = HashMap::new();
    for (seq, sid_opt, kind, json) in rows {
        let Some(sid) = sid_opt.as_deref() else {
            continue;
        };
        if !top_ids.contains(sid) {
            continue;
        }
        match kind.as_str() {
            "user_message" | "user_steered" => {
                if let Ok(Event::UserMessage { text, .. } | Event::UserSteered { text, .. }) =
                    serde_json::from_str::<Event>(&json)
                    && !text.trim().is_empty()
                {
                    insert_doc_tx(&mut tx, sid, &format!("msg:{seq}"), &text).await?;
                }
            }
            "turn_started" => {
                buffers.remove(sid);
            }
            "text_delta" => {
                if let Ok(Event::TextDelta { text }) = serde_json::from_str::<Event>(&json) {
                    let entry = buffers.entry(sid.to_owned()).or_default();
                    for ch in text.chars() {
                        if entry.1 >= MAX_INDEX_CHARS {
                            break;
                        }
                        entry.0.push(ch);
                        entry.1 += 1;
                    }
                }
            }
            "turn_finished" => {
                if let Some((text, _)) = buffers.remove(sid)
                    && !text.trim().is_empty()
                {
                    insert_doc_tx(&mut tx, sid, &format!("turn:{seq}"), &text).await?;
                }
            }
            _ => {}
        }
    }
    for (sid, (text, _)) in buffers {
        if !text.trim().is_empty() {
            insert_doc_tx(&mut tx, &sid, "turn:open", &text).await?;
        }
    }
    tx.commit().await.map_err(query_err)?;
    Ok(())
}

async fn upsert_doc(
    pool: &SqlitePool,
    session_id: &str,
    source_key: &str,
    raw: &str,
) -> Result<(), StoreError> {
    let bounded = truncate_chars(raw.trim(), MAX_INDEX_CHARS);
    if bounded.is_empty() {
        return Ok(());
    }
    let tokens = tokenize_for_fts(&bounded);
    if tokens.is_empty() {
        return Ok(());
    }
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    sqlx::query("DELETE FROM session_search_fts WHERE session_id = ?1 AND source_key = ?2")
        .bind(session_id)
        .bind(source_key)
        .execute(&mut *tx)
        .await
        .map_err(query_err)?;
    sqlx::query(
        "INSERT INTO session_search_fts (session_id, source_key, raw_text, tokens) \
         VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(session_id)
    .bind(source_key)
    .bind(&bounded)
    .bind(&tokens)
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;
    tx.commit().await.map_err(query_err)?;
    Ok(())
}

async fn insert_doc_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    session_id: &str,
    source_key: &str,
    raw: &str,
) -> Result<(), StoreError> {
    let bounded = truncate_chars(raw.trim(), MAX_INDEX_CHARS);
    if bounded.is_empty() {
        return Ok(());
    }
    let tokens = tokenize_for_fts(&bounded);
    if tokens.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO session_search_fts (session_id, source_key, raw_text, tokens) \
         VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(session_id)
    .bind(source_key)
    .bind(&bounded)
    .bind(&tokens)
    .execute(&mut **tx)
    .await
    .map_err(query_err)?;
    Ok(())
}

fn format_session_meta(title: &str, cwd: &str) -> String {
    match (title.trim(), cwd.trim()) {
        ("", "") => String::new(),
        (t, "") => t.to_owned(),
        ("", c) => c.to_owned(),
        (t, c) => format!("{t} {c}"),
    }
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
    )
}

/// 将连续中日韩字符拆成空格分隔单字，保留英文/数字完整词元，供 FTS5 `unicode61` 索引。
pub(super) fn tokenize_for_fts(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    let mut prev_space = true;
    for ch in text.chars() {
        if is_cjk(ch) {
            if !prev_space {
                out.push(' ');
            }
            out.push(ch);
            out.push(' ');
            prev_space = true;
        } else if ch.is_alphanumeric() {
            out.push(ch);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_owned()
}

/// 构造安全的 FTS5 MATCH 表达式：中文连续串用精确短语，英文词元用前缀通配，防止 FTS 语法注入。
pub(super) fn build_fts_query(raw: &str) -> Option<String> {
    let mut clauses = Vec::new();
    for part in raw.split_whitespace() {
        let mut cjk_run = Vec::new();
        let mut word_run = String::new();
        let flush_cjk = |run: &mut Vec<char>, out: &mut Vec<String>| {
            if !run.is_empty() {
                let spaced = run
                    .iter()
                    .map(char::to_string)
                    .collect::<Vec<_>>()
                    .join(" ");
                out.push(format!("\"{spaced}\""));
                run.clear();
            }
        };
        let flush_word = |run: &mut String, out: &mut Vec<String>| {
            if !run.is_empty() {
                out.push(format!("\"{run}\"*"));
                run.clear();
            }
        };
        for ch in part.chars() {
            if is_cjk(ch) {
                flush_word(&mut word_run, &mut clauses);
                cjk_run.push(ch);
            } else if ch.is_alphanumeric() {
                flush_cjk(&mut cjk_run, &mut clauses);
                word_run.push(ch);
            } else {
                flush_cjk(&mut cjk_run, &mut clauses);
                flush_word(&mut word_run, &mut clauses);
            }
        }
        flush_cjk(&mut cjk_run, &mut clauses);
        flush_word(&mut word_run, &mut clauses);
    }
    if clauses.is_empty() {
        None
    } else {
        Some(clauses.join(" AND "))
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// 在原文中围绕首个命中词裁剪一段单行摘要（安全处理 UTF-8 字符边界与换行）。
pub(super) fn extract_snippet(raw: &str, query: &str) -> String {
    let compact: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = compact.chars().collect();
    if chars.len() <= 120 {
        return compact;
    }
    let lower_chars: Vec<char> = compact.to_lowercase().chars().collect();
    let needle_chars: Vec<char> = query
        .split_whitespace()
        .next()
        .unwrap_or(query)
        .to_lowercase()
        .chars()
        .collect();
    let match_pos = if !needle_chars.is_empty() && needle_chars.len() <= lower_chars.len() {
        lower_chars
            .windows(needle_chars.len())
            .position(|w| w == needle_chars.as_slice())
            .unwrap_or(0)
    } else {
        0
    };
    let start = match_pos.saturating_sub(32);
    let end = (start + 120).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    for &ch in &chars[start..end] {
        out.push(ch);
    }
    if end < chars.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
