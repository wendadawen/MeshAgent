//! 基于 SQLite FTS5 的零外置进程跨会话全文搜索索引。
//!
//! - 仅索引顶层会话的标题/路径、用户消息与助手回复文本（不索引工具原始输出与思考流，控制库体积）；
//! - 通过 `session_search_docs` 唯一键映射表与 FTS5 `rowid` 一一对应，确保更新/删除严格 `O(log N)`；
//! - 索引与查询阶段对中日韩字符按字切分并转为 FTS5 短语查询，兼顾 1~2 字中文精确检索与英文前缀匹配。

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
    session_id UNINDEXED, source_key UNINDEXED, raw_text UNINDEXED, tokens, \
    tokenize='unicode61 remove_diacritics 2')";
const CREATE_DOCS_SQL: &str = "CREATE TABLE IF NOT EXISTS session_search_docs (\
    doc_id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, source_key TEXT NOT NULL, \
    UNIQUE(session_id, source_key))";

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

/// 在 FTS5 索引中执行跨会话全文搜索：在 SQL 层先按 `session_id` 去重分组取最佳命中后再 `LIMIT`，
/// 避免单个高频命中会话耗尽扫描窗口遮蔽其他会话。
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
    if limit == Some(0) {
        return Ok(Vec::new());
    }
    let cap = limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT) as i64;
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
    .bind(cap)
    .fetch_all(pool)
    .await
    .map_err(query_err)?;

    let mut hits = Vec::with_capacity(rows.len());
    for row in rows {
        // 逐行容错解码，单条损坏会话记录不得拖垮健康会话检索（BUG-357）。
        let decoded = (|| -> Result<SessionSearchHit, sqlx::Error> {
            let cwd_raw: String = row.try_get("cwd")?;
            let raw_text: String = row.try_get("raw_text")?;
            Ok(SessionSearchHit {
                session_id: row.try_get("session_id")?,
                title: row.try_get("title")?,
                cwd: (!cwd_raw.trim().is_empty()).then_some(cwd_raw),
                archived: row.try_get::<i64, _>("archived")? != 0,
                snippet: extract_snippet(&raw_text, trimmed),
                updated_at: row.try_get("updated_at")?,
            })
        })();
        match decoded {
            Ok(hit) => hits.push(hit),
            Err(err) => tracing::warn!("跳过损坏的搜索命中行：{err}"),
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

/// 从上一轮起止边界分页归集一轮内全部 `text_delta` 并按序抵消 `stream_rollback`（供实时索引与跨分片回填共用）。
/// 按分片直连连接池并在每次查询后归还连接，避免跨 `yield_now()` 长时间占用连接槽位。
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

    let mut cursor = start_seq.unwrap_or(0);
    let mut combined = BoundedText::default();
    let mut scanned = 0usize;
    while scanned < TURN_SCAN_MAX_ROWS {
        let rows: Vec<(i64, String, String)> = sqlx::query_as(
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
        for (seq, kind, json) in rows {
            cursor = seq;
            scanned += 1;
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

/// 维护已累积字符数与超限溢出字符数的有界正文缓冲：将流式追加与尾部回滚从 `O(N)` 降为 `O(delta)`，
/// 触及上限后再遇 `StreamRollback` 时先抵扣被截断的溢出尾段，防止误删已落定正文。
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

    /// 抵消流式正文回滚：先抵扣因上限未写入的溢出字符，仅对剩余部分裁切 `buf`。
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

/// 经 `session_search_docs(session_id, source_key)` 唯一索引执行 `O(log N)` FTS5 覆写、插入或清空删除，绝不全表扫。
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
    let c = ch as u32;
    if matches!(c, 0x3099 | 0x309A) {
        return false;
    }
    (0x3040..=0x30FF).contains(&c)
        || (0x31F0..=0x31FF).contains(&c)
        || (0x3400..=0x4DBF).contains(&c)
        || (0x4E00..=0x9FFF).contains(&c)
        || (0xAC00..=0xD7AF).contains(&c)
        || (0xF900..=0xFAFF).contains(&c)
        || (0xFF65..=0xFF9F).contains(&c)
        || (0x20000..=0x2A6DF).contains(&c)
        || (0x2A700..=0x2EE5F).contains(&c)
        || (0x2F800..=0x2FA1F).contains(&c)
        || (0x30000..=0x323AF).contains(&c)
}

fn is_combining_diacritic(ch: char) -> bool {
    let c = ch as u32;
    (0x0300..=0x036F).contains(&c)
        || (0x1AB0..=0x1AFF).contains(&c)
        || (0x1DC0..=0x1DFF).contains(&c)
        || (0x20D0..=0x20FF).contains(&c)
        || (0x3099..=0x309A).contains(&c)
        || (0xFE20..=0xFE2F).contains(&c)
}

/// 将日文 NFD 假名 + 组合浊音/半浊音（`U+3099/309A`）归一化为 NFC 单字（BUG-075）。
fn compose_kana_mark(prev: char, mark: char) -> Option<char> {
    let (c, voiced, semi) = (prev as u32, mark == '\u{3099}', mark == '\u{309A}');
    let step = u32::from(voiced) + 2 * u32::from(semi);
    let out = match c {
        0x304B..=0x3061 | 0x30AB..=0x30C1 if voiced && c % 2 == 1 => c + 1,
        0x3064..=0x3068 | 0x30C4..=0x30C8 if voiced && c % 2 == 0 => c + 1,
        0x309D | 0x30FD if voiced => c + 1,
        0x306F..=0x307B if step > 0 && (c - 0x306F) % 3 == 0 => c + step,
        0x30CF..=0x30DB if step > 0 && (c - 0x30CF) % 3 == 0 => c + step,
        0x3046 if voiced => 0x3094,
        0x30A6 if voiced => 0x30F4,
        0x30EF..=0x30F2 if voiced => c + 8,
        _ => return None,
    };
    char::from_u32(out)
}

/// 将连续中日韩字符（含 Ext-B..I 与假名 `・`）拆成空格分隔单字，合并 NFD 组合浊音与音标。
pub(super) fn tokenize_for_fts(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    let mut prev_space = true;
    let mut last_cjk: Option<char> = None;
    for ch in text.chars() {
        if is_cjk(ch) {
            if !prev_space {
                out.push(' ');
            }
            out.push(ch);
            out.push(' ');
            (prev_space, last_cjk) = (true, Some(ch));
        } else if ch.is_alphanumeric() {
            out.push(ch);
            (prev_space, last_cjk) = (false, None);
        } else if is_combining_diacritic(ch) {
            if let Some(prev) = last_cjk {
                if let Some(composed) = compose_kana_mark(prev, ch) {
                    let sp = out.ends_with(' ');
                    if sp {
                        out.pop();
                    }
                    out.pop();
                    out.push(composed);
                    if sp {
                        out.push(' ');
                    }
                    last_cjk = Some(composed);
                }
            } else if !prev_space {
                out.push(ch);
            }
        } else {
            if !prev_space {
                out.push(' ');
            }
            (prev_space, last_cjk) = (true, None);
        }
    }
    out.trim().to_owned()
}

/// 构造安全的 FTS5 MATCH 表达式：中文连续串用精确短语，英文词元用前缀通配，并严格限制长度与子句数防表达式栈溢出。
pub(super) fn build_fts_query(raw: &str) -> Option<String> {
    let bounded = crate::util::truncate_chars(raw, MAX_QUERY_CHARS);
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
            } else if is_combining_diacritic(ch) {
                if let Some(prev) = cjk_run.last().copied() {
                    if let Some(composed) = compose_kana_mark(prev, ch)
                        && let Some(slot) = cjk_run.last_mut()
                    {
                        *slot = composed;
                    }
                } else if !word_run.is_empty() {
                    word_run.push(ch);
                }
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

fn first_snippet_term(query: &str) -> String {
    let mut term = String::new();
    let mut is_cjk_term = false;
    for ch in query.chars() {
        if is_cjk(ch) {
            if !term.is_empty() && !is_cjk_term {
                break;
            }
            is_cjk_term = true;
            term.push(ch);
        } else if ch.is_alphanumeric() {
            if !term.is_empty() && is_cjk_term {
                break;
            }
            term.push(ch);
        } else if is_combining_diacritic(ch) && !term.is_empty() {
            if is_cjk_term {
                if let Some(c) = term.pop().and_then(|p| compose_kana_mark(p, ch)) {
                    term.push(c);
                }
            } else {
                term.push(ch);
            }
        } else if !term.is_empty() {
            break;
        }
    }
    term
}

/// 在原文中围绕首个命中词裁剪单行摘要（将小写展开下标映射回原文字符索引）。
pub(super) fn extract_snippet(raw: &str, query: &str) -> String {
    let compact = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = compact.chars().collect();
    if chars.len() <= 120 {
        return compact;
    }
    let (mut lower_chars, mut lower_to_orig) = (
        Vec::with_capacity(chars.len()),
        Vec::with_capacity(chars.len()),
    );
    for (orig_idx, &ch) in chars.iter().enumerate() {
        for lc in ch.to_lowercase() {
            lower_chars.push(lc);
            lower_to_orig.push(orig_idx);
        }
    }
    let needle: Vec<char> = first_snippet_term(query)
        .chars()
        .flat_map(char::to_lowercase)
        .collect();
    let match_pos = (!needle.is_empty() && needle.len() <= lower_chars.len())
        .then(|| {
            lower_chars
                .windows(needle.len())
                .position(|w| w == needle.as_slice())
                .and_then(|pos| lower_to_orig.get(pos).copied())
        })
        .flatten()
        .unwrap_or(0);
    let start = match_pos.saturating_sub(32).min(chars.len());
    let end = start.saturating_add(120).min(chars.len());
    let mut out = String::with_capacity(124);
    if start > 0 {
        out.push('…');
    }
    out.extend(chars.get(start..end).unwrap_or(&[]));
    if end < chars.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
