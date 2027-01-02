//! 仅在独占打开旧库时整理一次。备份验证失败、读库失败或事务中断均不得放行写入。

use std::path::Path;
use std::time::Duration;

use mesh_protocol::{Event, ProviderKind};
use rusqlite::{Connection, DatabaseName, OpenFlags};
use sqlx::{Sqlite, SqlitePool, Transaction};

use super::codec::{codec_err, parse_enum, query_err};
use super::{fs_err, search};
use crate::fs_util::{precreate_private_file, verify_single_link_regular_or_missing};
use crate::storage::{AgentProfile, StoreError};

const BACKUP_FILE: &str = "mesh.before-cleanup.db";
pub(super) const MARK: &str = "INSERT INTO meta(key,value) VALUES ('event_contract','1')";

/// 整理前备份与库一样大，确认新库正常用过一段时间后清掉。
const BACKUP_KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

fn drop_old_backup(dir: &Path) {
    let path = dir.join(BACKUP_FILE);
    let old = std::fs::symlink_metadata(&path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|age| age > BACKUP_KEEP);
    if old && let Err(err) = std::fs::remove_file(&path) {
        tracing::warn!("清理过期的数据库备份失败: {err}");
    }
}

fn backup(dir: &Path) -> Result<(), StoreError> {
    let dest = dir.join(BACKUP_FILE);
    let tmp = dir.join(".mesh.before-cleanup.tmp");
    verify_single_link_regular_or_missing(&dest).map_err(fs_err)?;
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let path = dir.join(format!(".mesh.before-cleanup.tmp{suffix}"));
        if verify_single_link_regular_or_missing(&path).map_err(fs_err)? {
            std::fs::remove_file(path).map_err(fs_err)?;
        }
    }
    precreate_private_file(&tmp).map_err(fs_err)?;
    let src = Connection::open_with_flags(dir.join("mesh.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(fs_err)?;
    src.backup(DatabaseName::Main, &tmp, None).map_err(fs_err)?;
    let copy = Connection::open(&tmp).map_err(fs_err)?;
    copy.execute_batch("PRAGMA journal_mode=DELETE")
        .map_err(fs_err)?;
    let check: String = copy
        .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
        .map_err(fs_err)?;
    if check != "ok" {
        return Err(StoreError::Init(format!("清理前备份校验失败：{check}")));
    }
    copy.close().map_err(|(_, e)| fs_err(e))?;
    std::fs::File::open(&tmp)
        .and_then(|file| file.sync_all())
        .map_err(fs_err)?;
    std::fs::rename(&tmp, &dest).map_err(fs_err)?;
    std::fs::File::open(dir)
        .and_then(|file| file.sync_all())
        .map_err(fs_err)?;
    tracing::info!(path=%dest.display(),"清理前数据库备份已验证");
    Ok(())
}

async fn clean_events(tx: &mut Transaction<'_, Sqlite>) -> Result<u64, StoreError> {
    let mut cursor = -1;
    let mut stats = std::collections::HashMap::<String, mesh_protocol::SessionStats>::new();
    let mut removed = 0;
    loop {
        let page: Vec<(i64, i64, Option<String>, String)> = sqlx::query_as(
            "SELECT seq,ts,session_id,payload_json FROM events WHERE seq>? ORDER BY seq LIMIT 256",
        )
        .bind(cursor)
        .fetch_all(&mut **tx)
        .await
        .map_err(query_err)?;
        if page.is_empty() {
            for (sid, snapshot) in stats {
                super::stats::save(tx, &sid, &snapshot).await?;
            }
            return Ok(removed);
        }
        for (seq, ts, session_id, payload) in page {
            cursor = seq;
            match serde_json::from_str::<Event>(&payload) {
                Ok(event) => {
                    if let Some(sid) = session_id
                        && super::stats::counted(&event)
                    {
                        let env = mesh_protocol::EventEnvelope {
                            seq: seq as u64,
                            ts,
                            session_id: None,
                            event,
                        };
                        super::stats::extend_session_stats(stats.entry(sid).or_default(), &[env]);
                    }
                }
                Err(err) => {
                    // 只移除格式完整但当前契约不再支持的事件。截断或非 JSON 的内容留待修复。
                    if !err.is_data()
                        || serde_json::from_str::<serde_json::Value>(&payload).is_err()
                    {
                        return Err(StoreError::Codec(format!(
                            "事件 {seq} 数据损坏，已取消清理：{err}"
                        )));
                    }
                    removed += sqlx::query("DELETE FROM events WHERE seq=?")
                        .bind(seq)
                        .execute(&mut **tx)
                        .await
                        .map_err(query_err)?
                        .rows_affected();
                }
            }
        }
    }
}

async fn clean_profiles(tx: &mut Transaction<'_, Sqlite>) -> Result<(), StoreError> {
    let sessions: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT id,provider,agent_profiles_json FROM sessions")
            .fetch_all(&mut **tx)
            .await
            .map_err(query_err)?;
    for (sid, provider, json) in sessions {
        let mut profiles: Vec<serde_json::Value> =
            serde_json::from_str(json.as_deref().unwrap_or("[]")).map_err(codec_err)?;
        let n = profiles.len();
        profiles.retain(|v| {
            !v["provider"]
                .as_str()
                .is_some_and(|name| parse_enum::<ProviderKind>(name).is_err())
        });
        let kept = serde_json::to_string(&profiles).map_err(codec_err)?;
        let valid: Vec<AgentProfile> = serde_json::from_str(&kept).map_err(codec_err)?;
        if n != valid.len() {
            sqlx::query("UPDATE sessions SET agent_profiles_json=? WHERE id=?")
                .bind((!valid.is_empty()).then_some(kept))
                .bind(&sid)
                .execute(&mut **tx)
                .await
                .map_err(query_err)?;
        }
        if parse_enum::<ProviderKind>(&provider).is_ok() {
            continue;
        }
        sqlx::query("UPDATE sessions SET parent_id=NULL WHERE parent_id=?")
            .bind(&sid)
            .execute(&mut **tx)
            .await
            .map_err(query_err)?;
        let has_history: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM events WHERE session_id=?)")
                .bind(&sid)
                .fetch_one(&mut **tx)
                .await
                .map_err(query_err)?;
        if !has_history {
            sqlx::query("DELETE FROM sessions WHERE id=?")
                .bind(&sid)
                .execute(&mut **tx)
                .await
                .map_err(query_err)?;
            continue;
        }
        // 旧厂商仍有可读历史时保留归档。清除已失效的线程，不自动续跑。
        let last = valid.iter().max_by_key(|profile| profile.last_seq);
        sqlx::query("UPDATE sessions SET archived=1, pinned_at=NULL, status='idle', external_id=NULL, provider=?, model=?, effort=NULL, fast=0, thinking=0, context_tier=NULL WHERE id=?")
            .bind(last.map_or(ProviderKind::Codex,|p|p.provider).as_str())
            .bind(last.map_or("",|p|p.model.as_str())).bind(&sid).execute(&mut **tx).await.map_err(query_err)?;
    }
    Ok(())
}

/// 一次性清掉已取消的「上报给人」事件；已经交给用户的提问仍归用户。
/// 单独记标记，不抬事件版本，回退到旧版本仍能打开数据库。
async fn drop_escalations(pool: &SqlitePool) -> Result<(), StoreError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    let done: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM meta WHERE key='escalations_removed')")
            .fetch_one(&mut *tx)
            .await
            .map_err(query_err)?;
    if done {
        return Ok(());
    }
    for sql in [
        "UPDATE events SET payload_json=json_set(payload_json,'$.request.awaiting_parent',json('false')) \
         WHERE event_type='question_requested' AND json_valid(payload_json) \
           AND EXISTS(SELECT 1 FROM events e WHERE e.session_id=events.session_id \
             AND e.event_type='request_escalated' AND e.seq>events.seq AND json_valid(e.payload_json) \
             AND json_extract(e.payload_json,'$.request_id')=json_extract(events.payload_json,'$.request.id'))",
        "DELETE FROM events WHERE event_type='request_escalated'",
        "INSERT INTO meta(key,value) VALUES ('escalations_removed','1')",
    ] {
        sqlx::query(sql)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
    }
    tx.commit().await.map_err(query_err)
}

pub(super) async fn run(pool: &SqlitePool, dir: &Path) -> Result<(), StoreError> {
    // 须早于按契约清理事件，否则归用户的提问会丢掉这层归属。
    drop_escalations(pool).await?;
    let version: Option<String> =
        sqlx::query_scalar("SELECT value FROM meta WHERE key='event_contract'")
            .fetch_optional(pool)
            .await
            .map_err(query_err)?;
    match version.as_deref() {
        Some("1") => {
            drop_old_backup(dir);
            return Ok(());
        }
        Some(other) => return Err(StoreError::Init(format!("不支持的事件版本 {other}"))),
        None => {}
    }
    let dir = dir.to_owned();
    tokio::task::spawn_blocking(move || backup(&dir))
        .await
        .map_err(fs_err)??;
    // 只有没有指针映射的旧库需要离线转换。此时备份已验证，尚未启动后台工作器。
    let mut conn = pool.acquire().await.map_err(query_err)?;
    let mode: i64 = sqlx::query_scalar("PRAGMA auto_vacuum")
        .fetch_one(&mut *conn)
        .await
        .map_err(query_err)?;
    if mode != 2 {
        sqlx::query("PRAGMA auto_vacuum=INCREMENTAL")
            .execute(&mut *conn)
            .await
            .map_err(query_err)?;
        if mode == 0 {
            sqlx::query("VACUUM")
                .execute(&mut *conn)
                .await
                .map_err(query_err)?;
        }
        super::schema::verify_integrity(&mut conn).await?;
    }
    drop(conn);
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    let removed = clean_events(&mut tx).await?;
    clean_profiles(&mut tx).await?;
    for ddl in [
        "DELETE FROM search_pending",
        "DELETE FROM session_search_fts",
        "DELETE FROM session_search_docs",
    ] {
        sqlx::query(ddl)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
    }
    search::clear_backfill_markers_tx(&mut tx).await?;
    sqlx::query(MARK)
        .execute(&mut *tx)
        .await
        .map_err(query_err)?;
    tx.commit().await.map_err(query_err)?;
    tracing::info!(removed, "历史事件与厂商档案已整理");
    Ok(())
}
