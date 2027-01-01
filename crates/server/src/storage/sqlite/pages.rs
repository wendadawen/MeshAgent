//! 事件分页、范围查询与历史字节预算裁剪：将排序方向（`Order`）与外置附件水合（`hydrate_blobs`）正交解耦。

use std::collections::HashSet;
use std::path::Path;

use mesh_protocol::Event;
use sqlx::Row;

use super::codec::{EVENT_COLS, EventRow, as_u64, event_type_name, query_err};
use super::{EventEnvelope, SqliteStore, StoreError, attachments};

/// 超过该类型数时改走 `IN (?, ...)`（上限 900 以保留在 SQLite 999 变量数安全边界内）；再超出才退回 Rust `HashSet` 过滤。
const MAX_UNION_EVENT_TYPES: usize = 64;
const MAX_IN_EVENT_TYPES: usize = 900;
/// 遇尾部连续退役/坏行时内部拉取批上限（消除 `limit=1` 逐行扫退化为 O(N^2)，BUG-770）。
const MAX_SKIP_SCAN_BATCH: usize = 512;

fn before_seq_end(before_seq: Option<u64>) -> Option<i64> {
    let Some(cursor) = before_seq else {
        return Some(i64::MAX);
    };
    if cursor == 0 {
        return None;
    }
    Some(i64::try_from(cursor - 1).unwrap_or(i64::MAX))
}

#[derive(Clone, Copy)]
pub(super) enum Order {
    Asc,
    Desc,
}

#[derive(Clone, Copy)]
pub(super) struct PageOptions<'a> {
    pub(super) order: Order,
    pub(super) hydrate_blobs: bool,
    pub(super) event_types: Option<&'a [&'a str]>,
    pub(super) limit: u32,
}

impl SqliteStore {
    pub async fn list_events_since(
        &self,
        since_seq: u64,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let Ok(seq_i64) = i64::try_from(since_seq) else {
            return Ok(Vec::new());
        };
        let start = if since_seq == 0 {
            0
        } else {
            let Some(next) = seq_i64.checked_add(1) else {
                return Ok(Vec::new());
            };
            next
        };
        self.event_page(
            None,
            start,
            i64::MAX,
            PageOptions {
                order: Order::Asc,
                hydrate_blobs: true,
                event_types: None,
                limit,
            },
        )
        .await
    }

    pub async fn list_recent_events(
        &self,
        before_seq: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let Some(end) = before_seq_end(before_seq) else {
            return Ok(Vec::new());
        };
        self.event_page(
            None,
            0,
            end,
            PageOptions {
                order: Order::Desc,
                hydrate_blobs: true,
                event_types: None,
                limit,
            },
        )
        .await
    }

    pub async fn history_candidates(
        &self,
        session_id: &str,
        before_seq: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let Some(end) = before_seq_end(before_seq) else {
            return Ok(Vec::new());
        };
        let mut page = self
            .event_page(
                Some(session_id),
                0,
                end,
                PageOptions {
                    order: Order::Desc,
                    hydrate_blobs: false,
                    event_types: None,
                    limit,
                },
            )
            .await?;
        page.reverse();
        Ok(page)
    }

    pub async fn finish_history_page(
        &self,
        events: Vec<EventEnvelope>,
        budget: usize,
    ) -> Result<(Vec<EventEnvelope>, bool), StoreError> {
        let dir = self.attachments_dir.clone();
        tokio::task::spawn_blocking(move || finish_history(dir.as_deref(), events, budget))
            .await
            .map_err(|e| StoreError::Query(format!("恢复历史图片失败：{e}")))?
    }

    pub async fn list_session_events_before(
        &self,
        session_id: &str,
        before_seq: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let Some(end) = before_seq_end(before_seq) else {
            return Ok(Vec::new());
        };
        let mut page = self
            .event_page(
                Some(session_id),
                0,
                end,
                PageOptions {
                    order: Order::Desc,
                    hydrate_blobs: true,
                    event_types: None,
                    limit,
                },
            )
            .await?;
        page.reverse();
        Ok(page)
    }

    pub async fn list_session_events_range(
        &self,
        session_id: &str,
        start_seq: Option<u64>,
        end_seq: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        self.session_events_range(
            session_id,
            start_seq,
            end_seq,
            PageOptions {
                order: Order::Asc,
                hydrate_blobs: true,
                event_types: None,
                limit,
            },
        )
        .await
    }

    pub async fn list_session_events_range_by_types(
        &self,
        session_id: &str,
        start_seq: Option<u64>,
        end_seq: Option<u64>,
        event_types: &[&str],
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        self.session_events_range(
            session_id,
            start_seq,
            end_seq,
            PageOptions {
                order: Order::Asc,
                hydrate_blobs: true,
                event_types: Some(event_types),
                limit,
            },
        )
        .await
    }

    pub async fn list_session_events_range_by_types_desc(
        &self,
        session_id: &str,
        start_seq: Option<u64>,
        end_seq: Option<u64>,
        event_types: &[&str],
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        self.session_events_range(
            session_id,
            start_seq,
            end_seq,
            PageOptions {
                order: Order::Desc,
                hydrate_blobs: true,
                event_types: Some(event_types),
                limit,
            },
        )
        .await
    }

    /// 续聊和交接只用图片名，禁止回读原图。
    pub(crate) async fn summary_events_desc(
        &self,
        session_id: &str,
        start_seq: Option<u64>,
        end_seq: Option<u64>,
        event_types: &[&str],
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        self.session_events_range(
            session_id,
            start_seq,
            end_seq,
            PageOptions {
                order: Order::Desc,
                hydrate_blobs: false,
                event_types: Some(event_types),
                limit,
            },
        )
        .await
    }

    pub async fn latest_seq(&self) -> Result<u64, StoreError> {
        let row: (i64,) = sqlx::query_as("SELECT COALESCE(MAX(seq), 0) FROM events WHERE seq >= 0")
            .fetch_one(&self.pool)
            .await
            .map_err(query_err)?;
        as_u64(row.0, "seq")
    }

    /// 退役事件在 LIMIT 前排除；按 `session_id` + 多 `event_type` 查询时拆分覆盖索引 `UNION ALL` 再主键回表，
    /// 避免回表扫全会话大载荷。未知或损坏行按原始序号推进游标并补足页长，防止同步误判到底。
    async fn event_page(
        &self,
        session_id: Option<&str>,
        mut start: i64,
        mut end: i64,
        opts: PageOptions<'_>,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        if opts.limit == 0 || opts.event_types.is_some_and(<[&str]>::is_empty) {
            return Ok(Vec::new());
        }
        let mut type_set = HashSet::new();
        let mut unique_types = Vec::new();
        if let Some(types) = opts.event_types {
            type_set.reserve(types.len());
            for &ty in types {
                if type_set.insert(ty) {
                    unique_types.push(ty);
                }
            }
        }
        let check_type = opts.event_types.is_some();
        let backwards = matches!(opts.order, Order::Desc);
        let dir = if opts.hydrate_blobs {
            self.attachments_dir.as_deref()
        } else {
            None
        };
        let order_sql = if backwards { "DESC" } else { "ASC" };
        let use_covering_union = session_id.is_some()
            && unique_types.len() >= 2
            && unique_types.len() <= MAX_UNION_EVENT_TYPES;
        let use_sql_in =
            unique_types.len() > MAX_UNION_EVENT_TYPES && unique_types.len() <= MAX_IN_EVENT_TYPES;
        let rust_filter_types = unique_types.len() > MAX_IN_EVENT_TYPES;
        let select_cols = if check_type {
            format!("{EVENT_COLS}, event_type")
        } else {
            EVENT_COLS.to_owned()
        };
        let sql = if use_covering_union {
            build_covering_union_sql(unique_types.len(), order_sql).replacen(
                &format!("SELECT {EVENT_COLS} FROM events"),
                &format!("SELECT {select_cols} FROM events"),
                1,
            )
        } else {
            let scope = if session_id.is_some() {
                "AND session_id = ?"
            } else {
                ""
            };
            let type_filter = if use_sql_in {
                let marks = std::iter::repeat_n("?", unique_types.len())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("AND event_type IN ({marks})")
            } else if unique_types.is_empty() || rust_filter_types {
                String::new()
            } else {
                "AND event_type = ?".to_owned()
            };
            format!(
                "SELECT {select_cols} FROM events \
                 WHERE seq BETWEEN ? AND ? {scope} {type_filter} \
                 ORDER BY seq {order_sql} LIMIT ?"
            )
        };
        let mut page = Vec::new();
        let mut fetch_batch = opts.limit as usize;
        while start <= end && page.len() < opts.limit as usize {
            let remaining = opts.limit as usize - page.len();
            let batch_limit = fetch_batch.max(remaining).min(MAX_SKIP_SCAN_BATCH);
            let raw_rows = if use_covering_union {
                let mut query = sqlx::query(&sql)
                    .bind(session_id.unwrap_or_default())
                    .bind(start)
                    .bind(end)
                    .bind(batch_limit as i64);
                for &ty in &unique_types {
                    query = query.bind(ty);
                }
                query.fetch_all(&self.pool).await.map_err(query_err)?
            } else {
                let mut query = sqlx::query(&sql).bind(start).bind(end);
                if let Some(id) = session_id {
                    query = query.bind(id);
                }
                if use_sql_in {
                    for &ty in &unique_types {
                        query = query.bind(ty);
                    }
                } else if unique_types.len() == 1 {
                    query = query.bind(unique_types[0]);
                }
                query
                    .bind(batch_limit as i64)
                    .fetch_all(&self.pool)
                    .await
                    .map_err(query_err)?
            };
            let exhausted = raw_rows.len() < batch_limit;
            let mut last_seq: Option<i64> = None;
            let prev_len = page.len();
            for row in raw_rows {
                let seq = match row.try_get::<i64, _>("seq") {
                    Ok(s) => s,
                    Err(err) => {
                        tracing::warn!("跳过 seq 列类型损坏的事件行：{err}");
                        continue;
                    }
                };
                last_seq = Some(seq);
                let row_event_type = if check_type {
                    match row.try_get::<String, _>("event_type") {
                        Ok(t) => {
                            if rust_filter_types && !type_set.contains(t.as_str()) {
                                continue;
                            }
                            Some(t)
                        }
                        Err(err) => {
                            tracing::warn!(seq, "跳过 event_type 列类型损坏的事件行：{err}");
                            continue;
                        }
                    }
                } else {
                    None
                };
                let decoded = (|| {
                    let ts: i64 = row.try_get("ts")?;
                    let session_id: Option<String> = row.try_get("session_id")?;
                    let payload_json: String = row.try_get("payload_json")?;
                    Ok::<_, sqlx::Error>(EventRow {
                        seq,
                        ts,
                        session_id,
                        payload_json,
                    })
                })();
                match decoded {
                    Ok(event_row) => {
                        if let Some(env) = event_row.decode() {
                            if let Some(ref col_type) = row_event_type {
                                let payload_type = event_type_name(&env.event);
                                if payload_type != Some(col_type.as_str())
                                    || !type_set.contains(col_type.as_str())
                                {
                                    tracing::warn!(
                                        seq,
                                        col_type,
                                        payload_type = payload_type.unwrap_or("unknown"),
                                        "跳过 event_type 列与载荷类型不一致的事件行"
                                    );
                                    continue;
                                }
                            }
                            page.push(env);
                            if page.len() >= opts.limit as usize {
                                break;
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(seq, "跳过列类型损坏的事件行：{err}");
                    }
                }
            }
            if page.len() >= opts.limit as usize || exhausted {
                break;
            }
            // 整批均为退役/坏行时指数放大探测批，避免尾部退化为 O(N^2)（BUG-770）。
            if page.len() == prev_len {
                fetch_batch = (batch_limit * 2).min(MAX_SKIP_SCAN_BATCH);
            } else {
                fetch_batch = opts.limit as usize - page.len();
            }
            match last_seq {
                Some(seq) if backwards => end = seq - 1,
                Some(seq) if seq < end => start = seq + 1,
                _ => break,
            }
        }
        // 历史候选页由 finish_history_page 预裁剪后再水合；其他读取仅在确含外置图片时切一次阻塞池并复用页内缓存。
        if let Some(dir) = dir
            && page.iter().any(|env| attachments::has_blob(&env.event))
        {
            let dir = dir.to_owned();
            return tokio::task::spawn_blocking(move || {
                attachments::hydrate_events(Some(&dir), &mut page);
                page
            })
            .await
            .map_err(|err| StoreError::Query(format!("读取图片附件失败：{err}")));
        }
        Ok(page)
    }

    async fn session_events_range(
        &self,
        session_id: &str,
        start_seq: Option<u64>,
        end_seq: Option<u64>,
        opts: PageOptions<'_>,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        if opts.limit == 0
            || opts.event_types.is_some_and(<[&str]>::is_empty)
            || start_seq
                .zip(end_seq)
                .is_some_and(|(start, end)| start > end)
        {
            return Ok(Vec::new());
        }
        let Ok(start) = i64::try_from(start_seq.unwrap_or(0)) else {
            return Ok(Vec::new());
        };
        let end = end_seq
            .map(|s| i64::try_from(s).unwrap_or(i64::MAX))
            .unwrap_or(i64::MAX);
        self.event_page(Some(session_id), start, end, opts).await
    }
}

/// 直接统计 JSON 编码字节，不为内联图片再分配一份缓冲。至少保留最新事件以便游标推进，
/// 且不把最新回合的 `UserMessage`（含大图）从该回合头部截断丢弃（BUG-891）。
pub(super) fn trim_history_bytes(
    dir: Option<&Path>,
    events: &mut Vec<EventEnvelope>,
    budget: usize,
) -> Result<bool, StoreError> {
    let last_user_idx = events
        .iter()
        .rposition(|e| matches!(e.event, Event::UserMessage { .. }));
    let mut bytes = crate::util::CountingWriter(2); // 数组方括号
    for (idx, event) in events.iter().enumerate().rev() {
        let newest = idx + 1 == events.len();
        bytes.0 += usize::from(!newest);
        serde_json::to_writer(&mut bytes, event)
            .map_err(|err| StoreError::Codec(format!("历史事件编码失败：{err}")))?;
        if let Some(dir) = dir {
            attachments::for_each_event_image(&event.event, |image| {
                if let Some(hydrated_len) =
                    attachments::verified_blob_base64_len(dir, &image.data_base64)
                {
                    bytes.0 = bytes
                        .0
                        .saturating_sub(image.data_base64.len())
                        .saturating_add(hydrated_len);
                }
            });
        }
        if bytes.0 > budget {
            let cut = last_user_idx
                .filter(|&u| u <= idx)
                .unwrap_or(idx + usize::from(!newest));
            events.drain(..cut);
            return Ok(cut > 0);
        }
    }
    Ok(false)
}

/// 构造走覆盖索引 `idx_events_session_type_seq` 分支 `UNION ALL` 再按主键回表的 SQL（参数 `?1=session_id, ?2=start, ?3=end, ?4=limit, ?5..=types`）。
pub(super) fn build_covering_union_sql(type_count: usize, order_sql: &str) -> String {
    let branches: Vec<String> = (0..type_count)
        .map(|i| {
            let param = i + 5;
            format!(
                "SELECT seq FROM ( \
                     SELECT seq FROM events \
                     WHERE session_id = ?1 AND event_type = ?{param} AND seq BETWEEN ?2 AND ?3 \
                     ORDER BY seq {order_sql} LIMIT ?4 \
                 )"
            )
        })
        .collect();
    format!(
        "SELECT {EVENT_COLS} FROM events \
         WHERE seq IN ( \
             SELECT seq FROM ({}) ORDER BY seq {order_sql} LIMIT ?4 \
         ) \
         ORDER BY seq {order_sql}",
        branches.join(" UNION ALL ")
    )
}

/// 已按逻辑回合截取候选页，只有最终需要下发的事件才回读图片（同页重复 `blob_ref` 仅读盘编码一次）。
fn finish_history(
    dir: Option<&Path>,
    mut events: Vec<EventEnvelope>,
    budget: usize,
) -> Result<(Vec<EventEnvelope>, bool), StoreError> {
    let trimmed = trim_history_bytes(dir, &mut events, budget)?;
    attachments::hydrate_events(dir, &mut events);
    Ok((events, trimmed))
}
