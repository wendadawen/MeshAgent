//! 同机回环一键直连配对 RPC 处理函数（严格校验 loopback 来源 + 私有目录密钥）。

use std::net::SocketAddr;
use std::sync::Arc;

use mesh_protocol::{ErrorCode, ErrorPayload, HubScope, Reply};

use super::notify_hub;
use crate::gateway::AppState;
use crate::gateway::idempotency::run_detached;

/// 仅允许真实回环 TCP 地址（IPv4 `127.0.0.0/8`、IPv6 `::1` 及映射为 IPv4 回环的 `::ffff:127.x.x.x`）。
/// 任何局域网地址、公网地址、`relay:...` 标识或非法字符串一律拒绝。
fn is_loopback_peer(peer: &str) -> bool {
    #[cfg(test)]
    if peer == "local" {
        return true;
    }
    peer.parse::<SocketAddr>()
        .is_ok_and(|addr| addr.ip().to_canonical().is_loopback())
}

pub(super) async fn pair_local_host(
    state: &Arc<AppState>,
    peer: &str,
    secret: String,
    link_name: String,
) -> Result<Reply, ErrorPayload> {
    if !is_loopback_peer(peer) {
        return Err(ErrorPayload::new(
            ErrorCode::Forbidden,
            "本机一键配对仅允许回环连接",
        ));
    }
    let peer = peer.to_owned();
    run_detached(state, |s| async move {
        let (_link, token) = s
            .auth
            .redeem_local_secret(&peer, &secret, &link_name)
            .await?;
        notify_hub(&s, HubScope::Links).await;
        Ok(Reply::Paired { token })
    })
    .await
}
