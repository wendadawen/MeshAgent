//! 本机与同局域网 WebSocket 直连传输。

mod channel;
mod listener;

use async_trait::async_trait;

use crate::traits::{Channel, Endpoint, Listener, Transport, TransportError};

use listener::LanListener;

/// 监听地址（`host:port`）对应的直连 WebSocket 地址。
pub fn lan_url(addr: &str) -> String {
    format!("ws://{addr}/ws")
}

/// 局域网 WebSocket 传输实现。
#[derive(Debug, Default, Clone)]
pub struct LanTransport;

impl LanTransport {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Transport for LanTransport {
    fn name(&self) -> &'static str {
        "lan"
    }

    async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
        match endpoint {
            Endpoint::LanWs { url } => {
                let (socket, _) = tokio_tungstenite::connect_async(url)
                    .await
                    .map_err(|err| TransportError::Connect(format!("{url}: {err}")))?;
                Ok(Box::new(channel::LanChannel::from_client(
                    socket,
                    url.clone(),
                )))
            }
            Endpoint::WssRelay { .. } => {
                Err(TransportError::Connect("暂不支持 WSS 中继连接".into()))
            }
        }
    }

    async fn listen(&self, bind_addr: &str) -> Result<Box<dyn Listener>, TransportError> {
        Ok(Box::new(LanListener::bind(bind_addr).await?))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;

    #[tokio::test]
    async fn listen_connect_exchange_and_close() {
        let transport = LanTransport::new();
        let listener = transport.listen("127.0.0.1:0").await.expect("监听");
        let addr = listener.local_addr();
        assert!(addr.starts_with("127.0.0.1:"));
        assert_ne!(addr, "127.0.0.1:0");

        let url = format!("ws://{addr}");
        let connector = transport.clone();
        let client_task = tokio::spawn(async move {
            connector
                .connect(&Endpoint::LanWs { url })
                .await
                .expect("连接")
        });
        let server = timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("等待接入超时")
            .expect("接入");
        let client = timeout(Duration::from_secs(2), client_task)
            .await
            .expect("客户端任务")
            .expect("连接结果");
        assert!(!client.peer_label().is_empty());
        assert!(!server.peer_label().is_empty());

        let text = b"hello".to_vec();
        let binary = vec![0xff, 0xfe, 0x00];
        client.send(text.clone()).await.expect("发送文本");
        server.send(binary.clone()).await.expect("发送二进制");

        let got_text = timeout(Duration::from_secs(2), server.recv())
            .await
            .expect("收文本超时")
            .expect("收文本");
        let got_binary = timeout(Duration::from_secs(2), client.recv())
            .await
            .expect("收二进制超时")
            .expect("收二进制");
        assert_eq!(got_text, Some(text));
        assert_eq!(got_binary, Some(binary));

        client.close().await.expect("关闭");
        client.close().await.expect("重复关闭");
        let closed = timeout(Duration::from_secs(2), server.recv())
            .await
            .expect("等待关闭超时")
            .expect("关闭读取");
        assert_eq!(closed, None);
        let err = client.send(b"x".to_vec()).await.expect_err("关闭后发送");
        assert!(matches!(err, TransportError::Closed));
    }

    #[tokio::test]
    async fn skip_ping_and_reject_relay() {
        let transport = LanTransport::new();
        let listener = transport.listen("127.0.0.1:0").await.expect("监听");
        let url = format!("ws://{}", listener.local_addr());
        let client_task = tokio::spawn(async move {
            tokio_tungstenite::connect_async(url)
                .await
                .expect("原始连接")
        });
        let server = timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("等待接入超时")
            .expect("接入");
        let (mut raw, _) = timeout(Duration::from_secs(2), client_task)
            .await
            .expect("原始客户端")
            .expect("握手");

        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;
        raw.send(Message::Ping(Default::default()))
            .await
            .expect("发送 Ping");
        raw.send(Message::text("payload")).await.expect("发送文本");

        let got = timeout(Duration::from_secs(2), server.recv())
            .await
            .expect("接收超时")
            .expect("接收");
        assert_eq!(got, Some(b"payload".to_vec()));

        match transport
            .connect(&Endpoint::WssRelay {
                relay_url: "wss://relay.invalid/ws".into(),
                node_id: "node".into(),
            })
            .await
        {
            Err(TransportError::Connect(_)) => {}
            Ok(_) => panic!("中继连接应当失败"),
            Err(err) => panic!("中继错误类型不符: {err}"),
        }

        match transport.listen("not-an-address").await {
            Err(TransportError::Bind(_)) => {}
            Ok(_) => panic!("非法地址应当绑定失败"),
            Err(err) => panic!("绑定错误类型不符: {err}"),
        }
    }

    #[tokio::test]
    async fn raw_tcp_probe_does_not_break_listener() {
        let transport = LanTransport::new();
        let listener = transport.listen("127.0.0.1:0").await.expect("监听");
        let addr = listener.local_addr();

        // 模拟桌面端本机探活：只做裸 TCP 建连后立刻断开，不应导致监听退出。
        for _ in 0..3 {
            let probe = tokio::net::TcpStream::connect(&addr)
                .await
                .expect("裸 TCP 探活连接");
            drop(probe);
        }

        let url = format!("ws://{addr}");
        let connector = transport.clone();
        let client_task = tokio::spawn(async move {
            connector
                .connect(&Endpoint::LanWs { url })
                .await
                .expect("探活后的正式 WebSocket 连接")
        });
        let server = timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("等待正式连接超时")
            .expect("监听仍应正常接入");
        let client = timeout(Duration::from_secs(2), client_task)
            .await
            .expect("客户端连接任务超时")
            .expect("客户端连接");

        client.send(b"after-probe".to_vec()).await.expect("发送");
        let got = timeout(Duration::from_secs(2), server.recv())
            .await
            .expect("接收超时")
            .expect("接收");
        assert_eq!(got, Some(b"after-probe".to_vec()));
    }
}
