//! 本机环回总控 RPC 服务：承载 `mesh-server mcp-bridge` 与 Hub 主进程间的 per-session 令牌鉴权短连接调用。

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore};
use tracing::debug;

use crate::team::TeamCoordinator;

const CONN_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_REQ_BYTES: usize = 2 * 1024 * 1024;
const MAX_CONCURRENT_CONNS: usize = 64;

/// 桥接进程发往 Hub 的单次总控工具调用请求（父会话身份严格由令牌在服务端反查，绝不信任客户端自报）。
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct BridgeRequest {
    pub token: String,
    pub tool: String,
    #[serde(default)]
    pub arguments: Value,
}

/// Hub 返回给桥接进程的调用结果。
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct BridgeResponse {
    pub ok: bool,
    pub text: String,
}

/// 启动本机环回监听循环，供总控 MCP 桥接进程回连。
pub(super) async fn serve_loopback(
    listener: TcpListener,
    coord: Arc<TeamCoordinator>,
    shutdown: Arc<Notify>,
) {
    let limiter = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));
    loop {
        let accepted = tokio::select! {
            _ = shutdown.notified() => break,
            res = listener.accept() => res,
        };
        let Ok((stream, _)) = accepted else {
            continue;
        };
        let Ok(permit) = Arc::clone(&limiter).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let coord = Arc::clone(&coord);
        tokio::spawn(async move {
            let _permit = permit;
            handle_conn(stream, coord).await;
        });
    }
}

async fn handle_conn(stream: TcpStream, coord: Arc<TeamCoordinator>) {
    let mut deadline = tokio::time::Instant::now() + CONN_TIMEOUT;
    let (reader, mut writer) = stream.into_split();
    // 先套用字节上限再读行，彻底杜绝无换行大数据流在检查前触发 OOM。
    let mut limited = BufReader::new(reader.take((MAX_REQ_BYTES + 1) as u64));
    let mut line = String::new();
    let Ok(read) = tokio::time::timeout_at(deadline, limited.read_line(&mut line)).await else {
        return;
    };
    match read {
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
        Ok(req) => match coord.resolve_parent_by_token(&req.token, &req.tool) {
            Some(parent_id) => {
                if req.tool == super::HISTORY_TOOL {
                    deadline += crate::sessions::HISTORY_APPROVAL_WINDOW;
                }
                match tokio::time::timeout_at(
                    deadline,
                    coord.call_tool(&parent_id, &req.tool, &req.arguments),
                )
                .await
                {
                    Ok(Ok(text)) => BridgeResponse { ok: true, text },
                    Ok(Err(text)) => BridgeResponse { ok: false, text },
                    Err(_) => return,
                }
            }
            None => BridgeResponse {
                ok: false,
                text: "总控鉴权失败或会话令牌已失效".into(),
            },
        },
        Err(err) => {
            debug!("解析总控环回请求失败: {err}");
            BridgeResponse {
                ok: false,
                text: format!("请求格式无效: {err}"),
            }
        }
    };
    let _ = tokio::time::timeout_at(deadline, write_resp(&mut writer, resp)).await;
}

async fn write_resp(writer: &mut tokio::net::tcp::OwnedWriteHalf, resp: BridgeResponse) {
    let Ok(mut payload) = serde_json::to_string(&resp) else {
        return;
    };
    payload.push('\n');
    let _ = writer.write_all(payload.as_bytes()).await;
    let _ = writer.flush().await;
}
