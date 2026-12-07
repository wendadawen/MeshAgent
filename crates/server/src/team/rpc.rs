//! 总控本机环回 NDJSON RPC 服务：承接 `mesh-server mcp-bridge` 的单次工具调用请求（绕开系统代理）。

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tracing::debug;

use crate::team::TeamCoordinator;

const MAX_REQ_BYTES: usize = 2 * 1024 * 1024;
const CONN_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct BridgeRequest {
    pub token: String,
    pub session_id: String,
    pub tool: String,
    #[serde(default)]
    pub arguments: Value,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct BridgeResponse {
    pub ok: bool,
    pub text: String,
}

pub(super) async fn serve_loopback(
    listener: TcpListener,
    coord: Arc<TeamCoordinator>,
    shutdown: Arc<Notify>,
) {
    loop {
        let accepted = tokio::select! {
            _ = shutdown.notified() => break,
            res = listener.accept() => res,
        };
        let Ok((stream, _peer)) = accepted else {
            break;
        };
        let coord = Arc::clone(&coord);
        tokio::spawn(async move {
            let _ = tokio::time::timeout(CONN_TIMEOUT, handle_conn(stream, coord)).await;
        });
    }
}

async fn handle_conn(stream: TcpStream, coord: Arc<TeamCoordinator>) {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    match reader.read_line(&mut line).await {
        Ok(0) | Err(_) => return,
        Ok(n) if n > MAX_REQ_BYTES => {
            let _ = write_resp(
                &mut writer,
                BridgeResponse {
                    ok: false,
                    text: "请求载荷超出上限".into(),
                },
            )
            .await;
            return;
        }
        Ok(_) => {}
    }

    let resp = match serde_json::from_str::<BridgeRequest>(&line) {
        Ok(req) if req.token == coord.rpc_token => {
            match coord
                .call_tool(&req.session_id, &req.tool, &req.arguments)
                .await
            {
                Ok(text) => BridgeResponse { ok: true, text },
                Err(err) => BridgeResponse {
                    ok: false,
                    text: err,
                },
            }
        }
        Ok(_) => BridgeResponse {
            ok: false,
            text: "总控鉴权失败".into(),
        },
        Err(err) => {
            debug!("解析总控环回请求失败: {err}");
            BridgeResponse {
                ok: false,
                text: format!("请求格式无效: {err}"),
            }
        }
    };
    let _ = write_resp(&mut writer, resp).await;
}

async fn write_resp(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    resp: BridgeResponse,
) -> std::io::Result<()> {
    let mut payload = serde_json::to_string(&resp)
        .unwrap_or_else(|_| r#"{"ok":false,"text":"响应序列化失败"}"#.to_owned());
    payload.push('\n');
    writer.write_all(payload.as_bytes()).await?;
    writer.flush().await
}
