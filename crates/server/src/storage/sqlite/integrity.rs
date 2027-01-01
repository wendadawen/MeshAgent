//! 只有正常停机且所有数据库写入均已结束，才允许下次启动跳过同步全库检查。

use sqlx::{Connection, SqliteConnection, SqlitePool};
use std::time::Duration;

use super::{
    StoreError,
    codec::{query_err, verify_integrity},
};

pub(super) async fn startup(
    conn: &mut SqliteConnection,
    read_only: bool,
) -> Result<(), StoreError> {
    if read_only {
        return verify_integrity(conn).await;
    }
    let clean: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key='clean_exit' AND value='1')",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(query_err)?;
    if !clean {
        verify_integrity(conn).await?;
    } else {
        sqlx::query("DELETE FROM meta WHERE key='clean_exit'")
            .execute(&mut *conn)
            .await
            .map_err(query_err)?;
    }
    Ok(())
}

pub(super) struct IdleCheck {
    stop: tokio::sync::oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<()>,
}

impl IdleCheck {
    pub(super) fn spawn(pool: &SqlitePool) -> Self {
        let pool = pool.clone();
        let (stop, mut shutdown) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            let mut delay = Duration::from_secs(60);
            loop {
                tokio::select! {
                    _=&mut shutdown=>return,
                    _=tokio::time::sleep(delay)=>{}
                }

                if pool.num_idle() < pool.size() as usize {
                    continue;
                }
                let Some(mut conn) = pool.try_acquire() else {
                    continue;
                };
                let busy=sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM sessions WHERE status IN ('running','waiting_approval'))")
                    .fetch_one(&mut *conn).await;
                if !matches!(busy, Ok(false)) {
                    continue;
                }
                if let Err(error) = verify_integrity(&mut conn).await {
                    tracing::error!(%error,"空闲校验失败，已停止数据库读写");
                    drop(conn);
                    pool.close().await;
                    return;
                }
                delay = Duration::from_secs(24 * 3600);
            }
        });
        Self { stop, handle }
    }

    pub(super) async fn close(self, pool: &SqlitePool) -> Result<(), StoreError> {
        let _ = self.stop.send(());
        let joined = self.handle.await;

        // 关闭池后没有新借用者，所有已借出的连接（包括并发写事务）都已归还。
        let options = pool.connect_options();
        let failed = pool.is_closed();
        pool.close().await;
        joined.map_err(super::fs_err)?;
        if failed {
            return Ok(());
        }
        let mut conn = SqliteConnection::connect_with(&options)
            .await
            .map_err(query_err)?;
        sqlx::query("INSERT INTO meta(key,value) VALUES ('clean_exit','1')")
            .execute(&mut conn)
            .await
            .map_err(query_err)?;
        conn.close().await.map_err(query_err)
    }
}
