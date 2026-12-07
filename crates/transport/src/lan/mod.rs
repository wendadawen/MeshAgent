//! 本机与同局域网 WebSocket 直连传输（支持 Noise XX 端到端加密与局域网 IP 探测）。

pub mod addrs;
mod listener;

use async_trait::async_trait;

use crate::crypto::{NoiseKeypair, decode_public_key, handshake_initiator};
use crate::traits::{Channel, Endpoint, Listener, Transport, TransportError};
use crate::ws::{WsChannel, ws_config};

pub use addrs::detect_lan_addrs;
use listener::LanListener;

/// 监听地址（`host:port`）对应的直连 WebSocket 地址。
pub fn lan_url(addr: &str) -> String {
    format!("ws://{addr}/ws")
}

/// 局域网 WebSocket 传输实现。
#[derive(Debug, Default, Clone)]
pub struct LanTransport {
    encrypted: bool,
    keypair: Option<NoiseKeypair>,
}

impl LanTransport {
    /// 明文模式（仅限底层传输单测或回环调试使用）。
    pub fn new() -> Self {
        Self {
            encrypted: false,
            keypair: None,
        }
    }

    /// 端到端加密模式（Noise XX）。服务端需传入持久化的 Hub 密钥对，客户端可传 `None` 使用临时密钥对。
    pub fn encrypted(keypair: Option<NoiseKeypair>) -> Self {
        Self {
            encrypted: true,
            keypair,
        }
    }
}

#[async_trait]
impl Transport for LanTransport {
    fn name(&self) -> &'static str {
        "lan"
    }

    async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError> {
        match endpoint {
            Endpoint::LanWs {
                url,
                expected_pub_key,
            } => {
                let pinned = if self.encrypted {
                    let key = expected_pub_key
                        .as_deref()
                        .map(str::trim)
                        .filter(|k| !k.is_empty())
                        .ok_or_else(|| {
                            TransportError::Codec(
                                "缺少 Hub 公钥指纹，拒绝建立未钉扎的加密通道".into(),
                            )
                        })?;
                    decode_public_key(key)?;
                    Some(key)
                } else {
                    None
                };
                let (socket, _) =
                    tokio_tungstenite::connect_async_with_config(url, Some(ws_config()), false)
                        .await
                        .map_err(|err| TransportError::Connect(format!("{url}: {err}")))?;
                let raw: Box<dyn Channel> = Box::new(WsChannel::from_client(socket, url.clone()));
                if !self.encrypted {
                    return Ok(raw);
                }
                let kp = match &self.keypair {
                    Some(kp) => kp.clone(),
                    None => NoiseKeypair::generate()?,
                };
                let enc = handshake_initiator(raw, &kp, pinned).await?;
                Ok(Box::new(enc))
            }
            Endpoint::WssRelay { .. } => Err(TransportError::Connect(
                "LanTransport 不处理 WSS 中继端点".into(),
            )),
        }
    }

    async fn listen(&self, bind_addr: &str) -> Result<Box<dyn Listener>, TransportError> {
        let kp = if self.encrypted {
            Some(match &self.keypair {
                Some(kp) => kp.clone(),
                None => NoiseKeypair::generate()?,
            })
        } else {
            None
        };
        Ok(Box::new(LanListener::bind(bind_addr, kp).await?))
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
                .connect(&Endpoint::LanWs {
                    url,
                    expected_pub_key: None,
                })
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
    async fn encrypted_lan_verifies_hub_pub_key() {
        let hub_kp = NoiseKeypair::generate().expect("hub kp");
        let hub_pub = hub_kp.public_base64();
        let server_t = LanTransport::encrypted(Some(hub_kp));
        let client_t = LanTransport::encrypted(None);

        let listener = server_t.listen("127.0.0.1:0").await.expect("监听");
        let url = format!("ws://{}/ws", listener.local_addr());

        let ct = client_t.clone();
        let client_task = tokio::spawn(async move {
            ct.connect(&Endpoint::LanWs {
                url,
                expected_pub_key: Some(hub_pub),
            })
            .await
            .expect("加密连接")
        });
        let server = timeout(Duration::from_secs(3), listener.accept())
            .await
            .expect("accept timeout")
            .expect("accept");
        let client = timeout(Duration::from_secs(3), client_task)
            .await
            .expect("join")
            .expect("connect");

        let payload = vec![42u8; 96 * 1024];
        client.send(payload.clone()).await.expect("send");
        let got = server.recv().await.expect("recv").expect("some");
        assert_eq!(got, payload);
    }

    #[tokio::test]
    async fn raw_tcp_probe_does_not_break_listener() {
        let transport = LanTransport::new();
        let listener = transport.listen("127.0.0.1:0").await.expect("监听");
        let addr = listener.local_addr();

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
                .connect(&Endpoint::LanWs {
                    url,
                    expected_pub_key: None,
                })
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
