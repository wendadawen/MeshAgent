//! `WebCdpProxy` HTTP 端点路由（`/json/version`、`/json/list`、`/json`）与单会话目标隔离过滤。

use std::sync::Arc;

use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::time::timeout;

use super::io_util::{extract_ws_path, split_token_path, write_http_json};
use super::{ProxyInner, WRITE_TIMEOUT};

pub(super) async fn handle_http(proxy: Arc<ProxyInner>, mut stream: TcpStream, req: &str) {
    let mut parts = req.lines().next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    if !matches!(method, "GET" | "HEAD") {
        let _ = timeout(
            WRITE_TIMEOUT,
            write_http_json(&mut stream, 405, &json!({"error": "method not allowed"})),
        )
        .await;
        return;
    }
    let (code, payload) = match split_token_path(path).filter(|(_, r)| {
        matches!(
            r.trim_end_matches('/'),
            "json/version" | "json/list" | "json"
        )
    }) {
        None => (404, json!({"error": "not found"})),
        Some((token, rest)) => match proxy.resolve_token(token) {
            None => (403, json!({"error": "forbidden"})),
            Some((owner_id, _)) => {
                if rest.trim_end_matches('/') == "json/version" {
                    match proxy.web.fetch_cdp_version().await {
                        Err(e) => (502, json!({"error": e.to_string()})),
                        Ok((_, mut ver)) => {
                            if let Some(p) = ver
                                .get("webSocketDebuggerUrl")
                                .and_then(Value::as_str)
                                .and_then(extract_ws_path)
                            {
                                ver["webSocketDebuggerUrl"] = Value::String(format!(
                                    "ws://127.0.0.1:{}/{token}{p}",
                                    proxy.addr.port()
                                ));
                            }
                            (200, ver)
                        }
                    }
                } else {
                    match proxy.web.fetch_cdp_targets().await {
                        Err(e) => (502, json!({"error": e.to_string()})),
                        Ok((_, targets)) => (
                            200,
                            Value::Array(
                                targets
                                    .into_iter()
                                    .filter(|t| proxy.web.is_target_owned(&t.id, &owner_id))
                                    .map(|t| {
                                        let ws_url = extract_ws_path(&t.ws_url)
                                            .map(|p| {
                                                format!(
                                                    "ws://127.0.0.1:{}/{token}{p}",
                                                    proxy.addr.port()
                                                )
                                            })
                                            .unwrap_or_default();
                                        json!({
                                            "id": t.id,
                                            "type": "page",
                                            "title": t.title,
                                            "url": t.url,
                                            "webSocketDebuggerUrl": ws_url
                                        })
                                    })
                                    .collect(),
                            ),
                        ),
                    }
                }
            }
        },
    };
    let _ = timeout(WRITE_TIMEOUT, write_http_json(&mut stream, code, &payload)).await;
}
