//! 事件分页：统一游标推进；仅历史候选页延后装载外置附件。
use super::codec::{EventRow, as_i64, decode_envelopes, query_err};
use super::{EventEnvelope, SqliteStore, StoreError, codec};
pub(super) enum ReadOrder {
    Asc,
    Desc,
    HistoryCandidates,
}

impl SqliteStore {
    /// 退役事件在 LIMIT 前排除；可选按 `event_types` 白名单精确过滤。未知或损坏行按原始序号推进游标并补足页长，防止同步误判到底。
    pub(super) async fn event_page(
        &self,
        session_id: Option<&str>,
        mut start: i64,
        mut end: i64,
        order: ReadOrder,
        event_types: Option<&[&str]>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        if limit == 0 || event_types.is_some_and(<[&str]>::is_empty) {
            return Ok(Vec::new());
        }
        let scope = if session_id.is_some() {
            "AND session_id = ?"
        } else {
            ""
        };
        let type_filter = match event_types {
            Some(types) => {
                let placeholders = vec!["?"; types.len()].join(", ");
                format!("AND event_type IN ({placeholders})")
            }
            None => "AND event_type NOT IN ('session_cleared', 'native_agents_updated', 'child_archive_failed')".to_owned(),
        };
        let backwards = !matches!(order, ReadOrder::Asc);
        let dir = if matches!(order, ReadOrder::HistoryCandidates) {
            None
        } else {
            self.attachments_dir.as_deref()
        };
        let order = if backwards { "DESC" } else { "ASC" };
        let sql = format!(
            "SELECT seq, ts, session_id, payload_json FROM events \
             WHERE seq BETWEEN ? AND ? {scope} {type_filter} \
             ORDER BY seq {order} LIMIT ?"
        );
        let mut page = Vec::new();
        while start <= end && page.len() < limit as usize {
            let remaining = limit as usize - page.len();
            let mut query = sqlx::query_as::<_, EventRow>(&sql).bind(start).bind(end);
            if let Some(id) = session_id {
                query = query.bind(id);
            }
            if let Some(types) = event_types {
                for ty in types {
                    query = query.bind(*ty);
                }
            }
            let rows = query
                .bind(remaining as i64)
                .fetch_all(&self.pool)
                .await
                .map_err(query_err)?;
            let last = rows.last().map(|row| row.seq);
            let exhausted = rows.len() < remaining;
            page.extend(decode_envelopes(rows, dir)?);
            if exhausted {
                break;
            }
            match last {
                Some(seq) if backwards => end = seq - 1,
                Some(seq) if seq < end => start = seq + 1,
                _ => break,
            }
        }
        Ok(page)
    }

    pub(super) async fn session_events_range(
        &self,
        session_id: &str,
        start_seq: Option<u64>,
        end_seq: Option<u64>,
        event_types: Option<&[&str]>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        if limit == 0
            || event_types.is_some_and(<[&str]>::is_empty)
            || start_seq
                .zip(end_seq)
                .is_some_and(|(start, end)| start > end)
        {
            return Ok(Vec::new());
        }
        let start = as_i64(start_seq.unwrap_or(0), "start_seq")?;
        let end = codec::opt_i64(end_seq, "end_seq")?.unwrap_or(i64::MAX);
        self.event_page(
            Some(session_id),
            start,
            end,
            ReadOrder::Asc,
            event_types,
            limit,
        )
        .await
    }
}
