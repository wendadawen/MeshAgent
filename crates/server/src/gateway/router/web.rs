//! 桌面端内置浏览器注册 RPC 处理函数（由 `router/mod.rs` 穷尽分派）。

use std::net::SocketAddr;

use mesh_protocol::{ErrorCode, ErrorPayload, Reply};
use uuid::Uuid;

use crate::gateway::AppState;

fn is_loopback_peer(peer: &str) -> bool {
    if cfg!(test) && peer == "local" {
        return true;
    }
    peer.parse::<SocketAddr>()
        .is_ok_and(|addr| addr.ip().to_canonical().is_loopback())
}

pub(super) async fn register_desktop_browser(
    state: &AppState,
    conn_id: Uuid,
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
    state
        .web_preview
        .register_desktop_browser(conn_id, port, token)?;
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
