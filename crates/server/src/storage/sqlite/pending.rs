//! 待发消息单独存储。图片仅入队时写一次，出队随启动事务删除，历史事件始终只含预览。
use super::codec::{codec_err, query_err};
use super::{SqliteStore, StoreError};
use mesh_protocol::{Event, QueuedMessage};
use sqlx::SqliteConnection;

pub(super) async fn sync_queue(
    conn: &mut SqliteConnection,
    sid: &str,
    queue: &[QueuedMessage],
    incoming: Option<(&QueuedMessage, Option<&str>)>,
) -> Result<(), StoreError> {
    if let Some((msg, question_id)) = incoming {
        sqlx::query(
            "INSERT INTO pending_messages(session_id,id,images_json,question_id) VALUES (?,?,?,?)",
        )
        .bind(sid)
        .bind(&msg.id)
        .bind(serde_json::to_string(&msg.images).map_err(codec_err)?)
        .bind(question_id)
        .execute(&mut *conn)
        .await
        .map_err(query_err)?;
    }
    let ids: Vec<_> = queue.iter().map(|m| &m.id).collect();
    sqlx::query("DELETE FROM pending_messages WHERE session_id=? AND id NOT IN (SELECT value FROM json_each(?))")
        .bind(sid).bind(serde_json::to_string(&ids).map_err(codec_err)?)
        .execute(&mut *conn).await.map_err(query_err)?;
    for (pos, msg) in queue.iter().enumerate() {
        sqlx::query(
            "UPDATE pending_messages SET position=?, preview=? WHERE session_id=? AND id=?",
        )
        .bind(pos as i64)
        .bind(serde_json::to_string(msg).map_err(codec_err)?)
        .bind(sid)
        .bind(&msg.id)
        .execute(&mut *conn)
        .await
        .map_err(query_err)?;
    }
    Ok(())
}

pub(super) async fn recover_queue(
    conn: &mut SqliteConnection,
    sid: &str,
) -> Result<Event, StoreError> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT preview FROM pending_messages WHERE session_id=? ORDER BY position",
    )
    .bind(sid)
    .fetch_all(conn)
    .await
    .map_err(query_err)?;
    let queue = rows
        .into_iter()
        .map(|s| serde_json::from_str(&s).map_err(codec_err))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Event::QueueUpdated {
        held: !queue.is_empty(),
        queue,
    })
}

impl SqliteStore {
    pub(crate) async fn pending_messages(
        &self,
        sid: &str,
    ) -> Result<Vec<(QueuedMessage, Option<String>)>, StoreError> {
        let rows: Vec<(String,String,Option<String>)>=sqlx::query_as(
            "SELECT preview, images_json, question_id FROM pending_messages WHERE session_id=? ORDER BY position")
            .bind(sid).fetch_all(&self.pool).await.map_err(query_err)?;
        rows.into_iter()
            .map(|(preview, images, qid)| {
                let mut msg: QueuedMessage = serde_json::from_str(&preview).map_err(codec_err)?;
                msg.images = serde_json::from_str(&images).map_err(codec_err)?;
                Ok((msg, qid))
            })
            .collect()
    }
}
