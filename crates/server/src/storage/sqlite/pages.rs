//! 事件分页、范围查询与历史字节预算裁剪：将排序方向（`Order`）与外置附件水合（`hydrate_blobs`）正交解耦。

use std::collections::HashSet;
use std::path::Path;

use mesh_protocol::Event;

use super::codec::{EVENT_COLS, EventRow, as_u64, query_err};
use super::{EventEnvelope, SqliteStore, StoreError, attachments};

const MAX_UNION_EVENT_TYPES: usize = 64;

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

    pub(crate) async fn catchup_candidates(
        &self,
        since: u64,
        through: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let Some(start) = since.checked_add(1).and_then(|seq| i64::try_from(seq).ok()) else {
            return Ok(Vec::new());
        };
        self.event_page(
            None,
            start,
            through
                .and_then(|seq| i64::try_from(seq).ok())
                .unwrap_or(i64::MAX),
            PageOptions {
                order: Order::Asc,
                hydrate_blobs: false,
                event_types: None,
                limit,
            },
        )
        .await
    }

    pub(crate) fn needs_images(&self, env: &EventEnvelope) -> bool {
        self.attachments_dir.is_some() && attachments::has_blob(&env.event)
    }

    /// 调用方已按焦点与剩余条数筛选。先用文件长度结算可发送的前缀，再按页复用图片。
    pub(crate) async fn catchup_images(
        &self,
        mut batch: Vec<EventEnvelope>,
        mut remaining: usize,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        let dir = self.attachments_dir.clone();
        tokio::task::spawn_blocking(move || {
            let mut keep = 0;
            for env in &batch {
                let bytes =
                    hydrated_bytes(dir.as_deref(), env)?.saturating_add(event_frame_overhead());
                let Some(left) = remaining.checked_sub(bytes) else {
                    break;
                };
                remaining = left;
                keep += 1;
            }
            batch.truncate(keep);
            attachments::hydrate_events(dir.as_deref(), &mut batch);
            Ok(batch)
        })
        .await
        .map_err(super::fs_err)?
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

    /// 按索引逆序流式取候选。保留刚跨预算的一条和继续标记，不把巨大单轮全部搬到内存。
    pub(crate) async fn history_window(
        &self,
        id: &str,
        before: Option<u64>,
        limit: u32,
        budget: usize,
    ) -> Result<(Vec<EventEnvelope>, bool), StoreError> {
        use futures_util::TryStreamExt;
        let Some(end) = before_seq_end(before) else {
            return Ok((Vec::new(), false));
        };
        let sql = format!(
            "SELECT {EVENT_COLS} FROM events WHERE session_id=? AND seq BETWEEN 0 AND ? ORDER BY seq DESC LIMIT ?"
        );
        let mut rows = sqlx::query_as::<_, EventRow>(&sql)
            .bind(id)
            .bind(end)
            .bind(limit.saturating_add(1))
            .fetch(&self.pool);
        let mut page = Vec::new();
        let mut bytes = 0;
        let mut more = false;
        while let Some(row) = rows.try_next().await.map_err(query_err)? {
            if page.len() == limit as usize || bytes > budget {
                more = true;
                break;
            }
            bytes += row.payload_json.len();
            page.push(row.decode()?);
        }
        page.reverse();
        Ok((page, more))
    }

    pub async fn history_candidates(
        &self,
        session_id: &str,
        before_seq: Option<u64>,
        limit: u32,
    ) -> Result<Vec<EventEnvelope>, StoreError> {
        Ok(self
            .history_window(session_id, before_seq, limit, usize::MAX)
            .await?
            .0)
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
        let row: (i64,) = sqlx::query_as(
            "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='events'),0)",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(query_err)?;
        as_u64(row.0, "seq")
    }

    /// 退役事件在 LIMIT 前排除；按 `session_id` + 多 `event_type` 查询时拆分覆盖索引 `UNION ALL` 再主键回表，
    /// 避免回表扫全会话大载荷。任何一行解码失败均拒绝整页。
    async fn event_page(
        &self,
        session_id: Option<&str>,
        start: i64,
        end: i64,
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
        let dir = self
            .attachments_dir
            .as_deref()
            .filter(|_| opts.hydrate_blobs);
        let order_sql = match opts.order {
            Order::Desc => "DESC",
            Order::Asc => "ASC",
        };
        let rows = if let Some(id)=session_id && (2..=MAX_UNION_EVENT_TYPES).contains(&unique_types.len()) {
            let sql=build_covering_union_sql(unique_types.len(),order_sql);
            let mut query=sqlx::query_as::<_,EventRow>(&sql).bind(id).bind(start).bind(end).bind(opts.limit);
            for ty in unique_types{query=query.bind(ty);}
            query.fetch_all(&self.pool).await
        }else{
            let scope=if session_id.is_some(){"AND session_id = ?"}else{""};
            let filter=match unique_types.len(){
                0=>"",
                1=>"AND event_type = ?",
                _=>"AND event_type IN (SELECT value FROM json_each(?))"
            };
            let sql=format!("SELECT {EVENT_COLS} FROM events WHERE seq BETWEEN ? AND ? {scope} {filter} ORDER BY seq {order_sql} LIMIT ?");
            let mut query=sqlx::query_as::<_,EventRow>(&sql).bind(start).bind(end);
            if let Some(id)=session_id{query=query.bind(id);}
            query=match unique_types.as_slice(){
                []=>query,
                [ty]=>query.bind(*ty),
                types=>query.bind(serde_json::to_string(types).map_err(super::codec::codec_err)?),
            };
            query.bind(opts.limit).fetch_all(&self.pool).await
        }.map_err(query_err)?;
        let mut page = rows
            .into_iter()
            .map(EventRow::decode)
            .collect::<Result<Vec<_>, _>>()?;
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

fn event_frame_overhead() -> usize {
    static BYTES: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
        let envelope = EventEnvelope {
            seq: 0,
            ts: 0,
            session_id: None,
            event: Event::BgTasksChanged,
        };
        let len = crate::util::json_serialized_len(&envelope);
        crate::util::json_serialized_len(&mesh_protocol::ServerFrame::Event { envelope }) - len
    });
    *BYTES
}

fn hydrated_bytes(dir: Option<&Path>, env: &EventEnvelope) -> Result<usize, StoreError> {
    let mut bytes = crate::util::CountingWriter(0);
    serde_json::to_writer(&mut bytes, env).map_err(super::codec::codec_err)?;
    if let Some(dir) = dir {
        attachments::for_each_event_image(&env.event, |image| {
            if let Some(len) = attachments::verified_blob_base64_len(dir, &image.data_base64) {
                bytes.0 = bytes
                    .0
                    .saturating_sub(image.data_base64.len())
                    .saturating_add(len);
            }
        });
    }
    Ok(bytes.0)
}

/// 直接统计 JSON 编码字节，不为内联图片再分配一份缓冲。至少保留最新事件以便游标推进，
/// 单条已超预算时仍独占一页，避免游标停在同一条。
pub(super) fn trim_history_bytes(
    dir: Option<&Path>,
    events: &mut Vec<EventEnvelope>,
    budget: usize,
) -> Result<bool, StoreError> {
    let mut bytes = crate::util::CountingWriter(2); // 数组方括号
    let mut saw_user = false;
    for (idx, event) in events.iter().enumerate().rev() {
        let newest = idx + 1 == events.len();
        bytes.0 += usize::from(!newest);
        let event_bytes = hydrated_bytes(dir, event)?;
        bytes.0 = bytes.0.saturating_add(event_bytes);
        if bytes.0 > budget {
            // 完整大图提问只与尚未超预算的同轮尾部同页，不能带入上一轮或放宽整轮工具输出。
            let keep_image = event_bytes > budget
                && !newest
                && !saw_user
                && bytes.0 <= 16 * 1024 * 1024
                && matches!(&event.event,Event::UserMessage{images,..} if !images.is_empty());
            let cut = idx + usize::from(!newest && !keep_image);
            events.drain(..cut);
            return Ok(cut > 0);
        }
        saw_user |= matches!(
            event.event,
            Event::UserMessage { .. } | Event::AgentSwitched { .. }
        );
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
