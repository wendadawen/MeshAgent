//! 桌面端内置浏览器注册与断线宽限注销（瞬态重连不清空在用 AI 会话浏览器配额）。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ErrorCode, ErrorPayload, Reply};
use uuid::Uuid;

use crate::gateway::AppState;

/// 桌面端连接意外闪断时的浏览器注册宽限期；重连并重新注册同一 `(port, token)` 时无缝保活配额。
pub(in crate::gateway) const DESKTOP_BROWSER_GRACE_PERIOD: Duration = Duration::from_secs(15);

fn is_loopback_peer(peer: &str) -> bool {
    if cfg!(test) && peer == "local" {
        return true;
    }
    peer.parse::<SocketAddr>()
        .is_ok_and(|addr| addr.ip().to_canonical().is_loopback())
}

/// 在 `desktop_browser_conn` 同一把锁下串行注销 `web_preview` 与清理归属记录，消除双锁竞态。
fn unregister_browser_under_lock(state: &AppState, conn_id: Uuid) {
    let mut owner = crate::util::lock_unpoisoned(&state.desktop_browser_conn);
    if owner.as_ref().is_some_and(|(cur, _)| *cur == conn_id) {
        *owner = None;
    }
    state
        .web_preview
        .unregister_desktop_browser_for_conn(conn_id);
}

/// 连接断开时清理桌面端浏览器注册：撤销/停机立即注销；普通闪断给予宽限期避免清空 AI 会话配额。
pub(in crate::gateway) fn schedule_desktop_browser_unregister(
    state: &Arc<AppState>,
    conn_id: Uuid,
    immediate: bool,
) {
    let _ = schedule_desktop_browser_unregister_with_grace(
        state,
        conn_id,
        immediate,
        DESKTOP_BROWSER_GRACE_PERIOD,
        None,
    );
}

fn schedule_desktop_browser_unregister_with_grace(
    state: &Arc<AppState>,
    conn_id: Uuid,
    immediate: bool,
    grace: Duration,
    done_notify: Option<Arc<tokio::sync::Notify>>,
) -> bool {
    if immediate || *state.shutdown_rx.borrow() {
        unregister_browser_under_lock(state, conn_id);
        if let Some(notify) = done_notify {
            notify.notify_waiters();
        }
        return false;
    }
    let link_id = {
        let owner = crate::util::lock_unpoisoned(&state.desktop_browser_conn);
        match owner.as_ref() {
            Some((cur, link_id)) if *cur == conn_id => link_id.clone(),
            _ => return false,
        }
    };
    let state = Arc::clone(state);
    let mut shutdown_rx = state.shutdown_rx.clone();
    let mut revocations = state.auth.subscribe_revocations();
    tokio::spawn(async move {
        // 订阅撤销频道后再复核一次在线态，消除订阅前已撤销导致的宽限期滞留窗口。
        if state.auth.link(&link_id).await.is_err() {
            unregister_browser_under_lock(&state, conn_id);
            if let Some(notify) = done_notify {
                notify.notify_waiters();
            }
            return;
        }
        let sleep = tokio::time::sleep(grace);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                rev = revocations.recv() => match rev {
                    Ok(id) if id == link_id => break,
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if state.auth.link(&link_id).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
                _ = &mut sleep => break,
            }
        }
        unregister_browser_under_lock(&state, conn_id);
        if let Some(notify) = done_notify {
            notify.notify_waiters();
        }
    });
    true
}

pub(super) async fn register_desktop_browser(
    state: &AppState,
    conn_id: Uuid,
    link_id: &str,
    peer: &str,
    port: u16,
    token: Option<String>,
) -> Result<Reply, ErrorPayload> {
    if !is_loopback_peer(peer) {
        return Err(ErrorPayload::new(
            ErrorCode::Forbidden,
            "仅允许本机桌面端连接注册内置浏览器",
        ));
    }
    let mut owner = crate::util::lock_unpoisoned(&state.desktop_browser_conn);
    state
        .web_preview
        .register_desktop_browser(conn_id, port, token)?;
    if port == 0 {
        if owner.as_ref().is_some_and(|(cur, _)| *cur == conn_id) {
            *owner = None;
        }
    } else {
        *owner = Some((conn_id, link_id.to_owned()));
    }
    Ok(Reply::Ok)
}

pub(super) async fn web_remote_snapshot(
    state: &AppState,
    owner_id: &str,
    tab_id: Option<&str>,
    max_width: Option<u32>,
    quality: Option<u8>,
) -> Result<Reply, ErrorPayload> {
    let snapshot = state
        .web_preview
        .fetch_remote_snapshot(owner_id, tab_id, max_width, quality)
        .await?;
    Ok(Reply::WebRemoteSnapshot(snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::tests::test_app_state;

    #[tokio::test]
    async fn transient_disconnect_preserves_browser_registration_and_expiry_clears()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, state) = test_app_state().await?;
        let (link_a, _) = crate::gateway::tests::pair_link(&state, "桌面A").await;
        let (link_b, _) = crate::gateway::tests::pair_link(&state, "桌面B").await;
        let old_conn = Uuid::new_v4();
        let new_conn = Uuid::new_v4();
        register_desktop_browser(&state, old_conn, &link_a.id, "local", 9444, None).await?;

        // 瞬态断连后，宽限期内旧注册保留；新连接重注册同一端口接管归属后旧定时退出为空操作。
        let old_done = Arc::new(tokio::sync::Notify::new());
        let wait_old = old_done.notified();
        tokio::pin!(wait_old);
        wait_old.as_mut().enable();
        assert!(schedule_desktop_browser_unregister_with_grace(
            &state,
            old_conn,
            false,
            Duration::from_millis(40),
            Some(Arc::clone(&old_done)),
        ));
        assert_eq!(state.web_preview.desktop_browser_upstream()?, (9444, None));
        register_desktop_browser(&state, new_conn, &link_a.id, "local", 9444, None).await?;
        tokio::time::timeout(Duration::from_secs(2), wait_old).await?;
        assert_eq!(state.web_preview.desktop_browser_upstream()?, (9444, None));

        // 撤销/停机标记 immediate=true 时立即注销。
        assert!(!schedule_desktop_browser_unregister_with_grace(
            &state,
            new_conn,
            true,
            Duration::from_secs(10),
            None,
        ));
        assert!(state.web_preview.desktop_browser_upstream().is_err());

        // 无人重连时宽限期到期自动注销。
        let orphan = Uuid::new_v4();
        register_desktop_browser(&state, orphan, &link_b.id, "local", 9445, None).await?;
        let orphan_done = Arc::new(tokio::sync::Notify::new());
        let wait_orphan = orphan_done.notified();
        tokio::pin!(wait_orphan);
        wait_orphan.as_mut().enable();
        assert!(schedule_desktop_browser_unregister_with_grace(
            &state,
            orphan,
            false,
            Duration::from_millis(30),
            Some(Arc::clone(&orphan_done)),
        ));
        tokio::time::timeout(Duration::from_secs(2), wait_orphan).await?;
        assert!(state.web_preview.desktop_browser_upstream().is_err());

        // 并发注册与注销经同一把锁串行后，归属记录与 web_preview 端口状态必须严格一致。
        let (c1, c2) = (Uuid::new_v4(), Uuid::new_v4());
        let mut tasks = Vec::new();
        for i in 0..32u16 {
            let s = Arc::clone(&state);
            let (conn, link, port) = if i % 2 == 0 {
                (c1, "link-1", if i % 4 == 0 { 9501 } else { 0 })
            } else {
                (c2, "link-2", if i % 4 == 1 { 9502 } else { 0 })
            };
            tasks.push(tokio::spawn(async move {
                let _ = register_desktop_browser(&s, conn, link, "local", port, None).await;
                if port > 0 && i % 8 == 0 {
                    unregister_browser_under_lock(&s, conn);
                }
            }));
        }
        for t in tasks {
            t.await?;
        }
        let owner = crate::util::lock_unpoisoned(&state.desktop_browser_conn).clone();
        let upstream = state.web_preview.desktop_browser_upstream().ok();
        assert_eq!(owner.is_some(), upstream.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn grace_unregister_exits_immediately_when_link_already_revoked()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, state) = test_app_state().await?;
        let (admin, _) = crate::gateway::tests::pair_link(&state, "管理端").await;
        let (link, _) = crate::gateway::tests::pair_link(&state, "待撤销桌面").await;
        let conn = Uuid::new_v4();
        register_desktop_browser(&state, conn, &link.id, "local", 9446, None).await?;
        state.auth.revoke_link(&admin.id, &link.id).await?;
        let done = Arc::new(tokio::sync::Notify::new());
        let wait = done.notified();
        tokio::pin!(wait);
        wait.as_mut().enable();
        assert!(schedule_desktop_browser_unregister_with_grace(
            &state,
            conn,
            false,
            Duration::from_secs(60),
            Some(Arc::clone(&done)),
        ));
        tokio::time::timeout(Duration::from_secs(2), wait).await?;
        assert!(state.web_preview.desktop_browser_upstream().is_err());
        assert!(crate::util::lock_unpoisoned(&state.desktop_browser_conn).is_none());
        Ok(())
    }
}
