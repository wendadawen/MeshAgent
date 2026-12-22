//! 基于 SQLite FTS5 的零外置进程跨会话全文搜索索引。
//!
//! - 仅索引顶层会话的标题/路径、用户消息与助手回复文本（不索引工具原始输出与思考流，控制库体积）；
//! - 通过 `session_search_docs` 唯一键映射表与 FTS5 `rowid` 一一对应，确保更新/删除严格 `O(log N)`；
//! - 索引与查询阶段对中日韩字符按字切分并转为 FTS5 短语查询，兼顾 1~2 字中文精确检索与英文前缀匹配。

use std::collections::HashSet;

use mesh_protocol::{Event, SessionSearchHit, StreamChannel};
use sqlx::{Row, SqlitePool};

use super::codec::{as_i64, query_err};
use crate::storage::StoreError;

/// 单条索引文本上限（字符数），防止超长粘贴撑大索引体积。
pub(super) const MAX_INDEX_CHARS: usize = 16_000;
/// 默认与最大返回命中条数。
const DEFAULT_SEARCH_LIMIT: u32 = 20;
const MAX_SEARCH_LIMIT: u32 = 50;
/// 检索表达式最大字符数与子句数，防止粘贴超长文本撞上 SQLite 表达式深度上限。
const MAX_QUERY_CHARS: usize = 256;
const MAX_QUERY_CLAUSES: usize = 32;
/// 单轮正文索引读取分批大小与总行数安全上限。
const TURN_SCAN_CHUNK: i64 = 1000;
const TURN_SCAN_MAX_ROWS: usize = 20_000;

pub(super) const BACKFILL_DONE_KEY: &str = "fts_backfill_v2_done";
pub(super) const BACKFILL_CURSOR_KEY: &str = "fts_backfill_v2_cursor";

const CREATE_FTS_SQL: &str = "CREATE VIRTUAL TABLE IF NOT EXISTS session_search_fts USING fts5(\
    session_id UNINDEXED, \
    source_key UNINDEXED, \
    raw_text UNINDEXED, \
    tokens, \
    tokenize='unicode61 remove_diacritics 2'\
)";

const CREATE_DOCS_SQL: &str = "CREATE TABLE IF NOT EXISTS session_search_docs (\
    doc_id INTEGER PRIMARY KEY AUTOINCREMENT, \
    session_id TEXT NOT NULL, \
    source_key TEXT NOT NULL, \
    UNIQUE(session_id, source_key)\
)";

/// 毫秒级初始化 FTS5 虚表与 `rowid` 映射表；历史回填由 `SearchIndexer` 在后台分页渐进执行，绝不阻塞启动。
pub(super) async fn ensure_search_fts(pool: &SqlitePool) -> Result<(), StoreError> {
    sqlx::query(CREATE_FTS_SQL)
        .execute(pool)
        .await
        .map_err(|err| StoreError::Init(format!("初始化全文搜索索引失败: {err}")))?;
    sqlx::query(CREATE_DOCS_SQL)
        .execute(pool)
        .await
        .map_err(|err| StoreError::Init(format!("初始化全文搜索索引映射表失败: {err}")))?;
    Ok(())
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

pub(super) async fn is_top_level_session(pool: &SqlitePool, session_id: &str) -> bool {
    let row: Result<Option<(Option<String>,)>, _> =
        sqlx::query_as("SELECT parent_id FROM sessions WHERE id = ?")
            .bind(session_id)
            .fetch_optional(pool)
            .await;
    matches!(row, Ok(Some((None,))))
}

/// 分页归集一轮内全部 `text_delta` 并按序抵消 `stream_rollback`，以 `O(log N)` 写入 FTS5。
pub(super) async fn index_finished_turn_text(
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

    let mut cursor = start_seq.unwrap_or(0);
    let mut combined = String::new();
    let mut scanned = 0usize;
    while scanned < TURN_SCAN_MAX_ROWS {
        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT seq, event_type, payload_json FROM events \
             WHERE session_id = ?1 AND seq > ?2 AND seq < ?3 \
               AND event_type IN ('text_delta', 'stream_rollback') \
             ORDER BY seq ASC LIMIT ?4",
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
        for (seq, kind, json) in rows {
            cursor = seq;
            scanned += 1;
            match kind.as_str() {
                "text_delta" => {
                    if let Ok(Event::TextDelta { text }) = serde_json::from_str::<Event>(&json) {
                        apply_text_delta_capped(&mut combined, &text, MAX_INDEX_CHARS);
                    }
                }
                "stream_rollback" => {
                    if let Ok(Event::StreamRollback { channel, chars }) =
                        serde_json::from_str::<Event>(&json)
                    {
                        apply_text_rollback(&mut combined, channel, chars);
                    }
                }
                _ => {}
            }
        }
        if exhausted {
            break;
        }
    }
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

/// 按字符上限追加流式正文片段。
pub(super) fn apply_text_delta_capped(buf: &mut String, delta: &str, max_chars: usize) {
    let existing = buf.chars().count();
    if existing >= max_chars {
        return;
    }
    for ch in delta.chars().take(max_chars - existing) {
        buf.push(ch);
    }
}

/// 抵消流式正文回滚，确保被撤回的草稿文本绝不进入全文索引。
pub(super) fn apply_text_rollback(buf: &mut String, channel: StreamChannel, chars: u64) {
    if channel != StreamChannel::Text || chars == 0 {
        return;
    }
    let total = buf.chars().count();
    let drop = usize::try_from(chars).unwrap_or(usize::MAX);
    let keep = total.saturating_sub(drop);
    if keep == 0 {
        buf.clear();
        return;
    }
    if let Some((byte_idx, _)) = buf.char_indices().nth(keep) {
        buf.truncate(byte_idx);
    }
}

/// 经 `session_search_docs(session_id, source_key)` 唯一索引执行 `O(log N)` FTS5 覆写或插入，绝不全表扫。
pub(super) async fn upsert_doc_tx(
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
    let existing: Option<(i64,)> = sqlx::query_as(
        "SELECT doc_id FROM session_search_docs WHERE session_id = ?1 AND source_key = ?2",
    )
    .bind(session_id)
    .bind(source_key)
    .fetch_optional(&mut **tx)
    .await
    .map_err(query_err)?;

    let doc_id = if let Some((id,)) = existing {
        sqlx::query("DELETE FROM session_search_fts WHERE rowid = ?1")
            .bind(id)
            .execute(&mut **tx)
            .await
            .map_err(query_err)?;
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

pub(super) fn format_session_meta(title: &str, cwd: &str) -> String {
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

/// 构造安全的 FTS5 MATCH 表达式：中文连续串用精确短语，英文词元用前缀通配，并严格限制长度与子句数防表达式栈溢出。
pub(super) fn build_fts_query(raw: &str) -> Option<String> {
    let bounded = truncate_chars(raw.trim(), MAX_QUERY_CHARS);
    let mut clauses = Vec::new();
    for part in bounded.split_whitespace() {
        let mut cjk_run = Vec::new();
        let mut word_run = String::new();
        let flush_cjk = |run: &mut Vec<char>, out: &mut Vec<String>| {
            if !run.is_empty() && out.len() < MAX_QUERY_CLAUSES {
                let spaced = run
                    .iter()
                    .map(char::to_string)
                    .collect::<Vec<_>>()
                    .join(" ");
                out.push(format!("\"{spaced}\""));
            }
            run.clear();
        };
        let flush_word = |run: &mut String, out: &mut Vec<String>| {
            if !run.is_empty() && out.len() < MAX_QUERY_CLAUSES {
                out.push(format!("\"{run}\"*"));
            }
            run.clear();
        };
        for ch in part.chars() {
            if clauses.len() >= MAX_QUERY_CLAUSES {
                break;
            }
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
        if clauses.len() >= MAX_QUERY_CLAUSES {
            break;
        }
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
