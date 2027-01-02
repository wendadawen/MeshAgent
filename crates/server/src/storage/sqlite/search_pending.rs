//! 写事务只登记文档键，不复制正文。索引写入和确认共用同一事务，重启只补尚未确认的键。
use super::{
    StoreError,
    codec::{codec_err, query_err},
    search,
};
use mesh_protocol::Event;
use sqlx::{Sqlite, SqlitePool, Transaction};

pub(super) async fn ensure(pool: &SqlitePool) -> Result<(), StoreError> {
    // 触发器每次打开都按当前定义重建：`IF NOT EXISTS` 不会更新老库里已有的旧定义。
    // 会话用 UPSERT 保存，外层冲突策略会盖掉触发器里的 `OR IGNORE`，因此显式判重。
    let mut tx = pool.begin().await.map_err(query_err)?;
    for ddl in [
        "CREATE TABLE IF NOT EXISTS search_pending (session_id TEXT NOT NULL, source_key TEXT NOT NULL,
          PRIMARY KEY(session_id,source_key)) WITHOUT ROWID",
        "DROP TRIGGER IF EXISTS search_new",
        "CREATE TRIGGER search_new AFTER INSERT ON sessions WHEN new.parent_id IS NULL
          BEGIN INSERT INTO search_pending SELECT new.id,'meta'
            WHERE NOT EXISTS(SELECT 1 FROM search_pending WHERE session_id=new.id AND source_key='meta'); END",
        "DROP TRIGGER IF EXISTS search_change",
        "CREATE TRIGGER search_change AFTER UPDATE OF title,cwd,parent_id ON sessions
          WHEN new.title<>old.title OR new.cwd<>old.cwd OR new.parent_id IS NOT old.parent_id
          BEGIN INSERT INTO search_pending SELECT new.id,'meta'
            WHERE NOT EXISTS(SELECT 1 FROM search_pending WHERE session_id=new.id AND source_key='meta'); END",
        "DROP TRIGGER IF EXISTS search_remove",
        "CREATE TRIGGER search_remove AFTER DELETE ON sessions
          BEGIN DELETE FROM search_pending WHERE session_id=old.id; END",
        "DROP TRIGGER IF EXISTS search_event",
        "CREATE TRIGGER search_event AFTER INSERT ON events
          WHEN new.session_id IS NOT NULL AND new.event_type IN ('user_message','user_steered','turn_finished')
           AND NOT EXISTS(SELECT 1 FROM sessions WHERE id=new.session_id AND parent_id IS NOT NULL)
          BEGIN INSERT INTO search_pending VALUES(new.session_id,
            (CASE WHEN new.event_type='turn_finished' THEN 'turn:' ELSE 'msg:' END)||new.seq); END",
    ] {
        sqlx::query(ddl)
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
    }
    tx.commit().await.map_err(query_err)
}

pub(super) async fn acknowledge(
    tx: &mut Transaction<'_, Sqlite>,
    sid: &str,
    key: &str,
) -> Result<(), StoreError> {
    sqlx::query("DELETE FROM search_pending WHERE session_id=? AND source_key=?")
        .bind(sid)
        .bind(key)
        .execute(&mut **tx)
        .await
        .map_err(query_err)?;
    Ok(())
}

pub(super) async fn resume(pool: &SqlitePool) -> Result<(), StoreError> {
    // 固定本次上界，启动期间新提交的文档由实时队列接管。
    let end:Option<(String,String)>=sqlx::query_as("SELECT session_id,source_key FROM search_pending ORDER BY session_id DESC,source_key DESC LIMIT 1")
        .fetch_optional(pool).await.map_err(query_err)?;
    let Some((end_sid, end_key)) = end else {
        return Ok(());
    };
    let mut cursor = (String::new(), String::new());
    loop {
        let keys: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT p.session_id,p.source_key,s.parent_id
            FROM search_pending p JOIN sessions s ON s.id=p.session_id
            WHERE (p.session_id,p.source_key)>(?,?) AND (p.session_id,p.source_key)<=(?,?)
            ORDER BY p.session_id,p.source_key LIMIT 64",
        )
        .bind(&cursor.0)
        .bind(&cursor.1)
        .bind(&end_sid)
        .bind(&end_key)
        .fetch_all(pool)
        .await
        .map_err(query_err)?;
        if keys.is_empty() {
            return Ok(());
        }
        for (sid, key, parent) in keys {
            cursor = (sid.clone(), key.clone());
            if parent.is_some() {
                search::delete_session_docs(pool, &sid).await?;
                continue;
            }
            let text = if key == "meta" {
                String::new()
            } else {
                let (kind, seq) = key
                    .split_once(':')
                    .ok_or_else(|| StoreError::Codec("搜索文档键无效".into()))?;
                let seq = seq
                    .parse::<i64>()
                    .map_err(|e| StoreError::Codec(e.to_string()))?;
                match kind {
                    "turn" => search::collect_turn_text(pool, &sid, seq).await?,
                    "msg" => {
                        let raw: String = sqlx::query_scalar(
                            "SELECT payload_json FROM events WHERE seq=? AND session_id=?",
                        )
                        .bind(seq)
                        .bind(&sid)
                        .fetch_one(pool)
                        .await
                        .map_err(query_err)?;
                        match serde_json::from_str(&raw).map_err(codec_err)? {
                            Event::UserMessage { text, .. } | Event::UserSteered { text, .. } => {
                                text
                            }
                            _ => return Err(StoreError::Codec("待索引消息与事件类型不符".into())),
                        }
                    }
                    _ => return Err(StoreError::Codec("搜索文档类型无效".into())),
                }
            };
            let mut tx = pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(query_err)?;
            search::upsert_doc_tx(&mut tx, &sid, &key, &text).await?;
            tx.commit().await.map_err(query_err)?;
        }
        tokio::task::yield_now().await;
    }
}
