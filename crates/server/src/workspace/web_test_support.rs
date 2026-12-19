//! `web_*` 测试共享的模拟 CDP HTTP/WS 服务端与托管浏览器夹具。

use std::future::Future;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::WebSocketStream;

use crate::workspace::web_browser::ManagedBrowser;

pub(super) async fn write_json(socket: &mut TcpStream, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(resp.as_bytes()).await;
}

/// 启动回环模拟 CDP 服务端并挂载占位子进程；按请求是否升级为 WebSocket 分发至对应回调。
pub(super) async fn mock_cdp_server<WsFn, WsFut, HttpFn, HttpFut>(
    headed: bool,
    on_ws: WsFn,
    on_http: HttpFn,
) -> (ManagedBrowser, u16)
where
    WsFn: Fn(WebSocketStream<TcpStream>, u16) -> WsFut + Send + Sync + 'static,
    WsFut: Future<Output = ()> + Send + 'static,
    HttpFn: Fn(TcpStream, String, u16) -> HttpFut + Send + Sync + 'static,
    HttpFut: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let child = tokio::process::Command::new("sleep")
        .arg("60")
        .kill_on_drop(true)
        .spawn()
        .expect("spawn dummy browser child");
    let browser = ManagedBrowser::for_test(port, headed, child);

    let on_ws = Arc::new(on_ws);
    let on_http = Arc::new(on_http);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let on_ws = Arc::clone(&on_ws);
            let on_http = Arc::clone(&on_http);
            tokio::spawn(async move {
                let mut peek = [0u8; 512];
                let n = socket.peek(&mut peek).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&peek[..n]).into_owned();
                if head.to_ascii_lowercase().contains("upgrade: websocket") {
                    let Ok(ws) = tokio_tungstenite::accept_async(socket).await else {
                        return;
                    };
                    on_ws(ws, port).await;
                } else {
                    let mut buf = [0u8; 2048];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let first_line = String::from_utf8_lossy(&buf[..n])
                        .lines()
                        .next()
                        .unwrap_or("")
                        .to_owned();
                    on_http(socket, first_line, port).await;
                }
            });
        }
    });
    (browser, port)
}
