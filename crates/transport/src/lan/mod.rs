//! 本机与同局域网 WebSocket 直连传输（支持 Noise XX 端到端加密与局域网 IP 探测）。

pub mod addrs;
mod listener;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use async_trait::async_trait;
use tokio_tungstenite::tungstenite::http::Uri;

use crate::crypto::{NoiseKeypair, handshake_pinned_initiator, require_pinned_pub_key};
use crate::traits::{Channel, Endpoint, Listener, Transport, TransportError};
use crate::ws::{PRE_AUTH_READ_LIMIT, WsChannel, connect_client_ws, ws_config};
use crate::wss::sanitize_relay_url_for_pairing;

pub use addrs::detect_lan_addrs;
use listener::LanListener;

/// 监听地址（`host:port`）对应的直连 WebSocket 地址。
pub fn lan_url(addr: &str) -> String {
    format!("ws://{addr}/ws")
}

/// 校验局域网直连 WebSocket 地址：仅允许 `ws://<lan_ip>:<port>` 或 `/ws`，杜绝 SSRF、路径注入与凭据注入。
fn validate_lan_ws_url(raw: &str) -> Result<String, TransportError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('#') || trimmed.contains('?') {
        return Err(TransportError::Connect("局域网连接地址包含非法参数".into()));
    }
    let uri: Uri = trimmed
        .parse()
        .map_err(|err| TransportError::Connect(format!("局域网连接地址格式非法: {err}")))?;
    if uri.scheme_str() != Some("ws") {
        return Err(TransportError::Connect(
            "局域网直连地址仅允许 ws:// 协议".into(),
        ));
    }
    let authority = uri
        .authority()
        .ok_or_else(|| TransportError::Connect("局域网连接地址缺少主机与端口".into()))?;
    if authority.as_str().contains('@') {
        return Err(TransportError::Connect(
            "局域网连接地址不允许包含用户信息".into(),
        ));
    }
    let sock: SocketAddr = authority
        .as_str()
        .parse()
        .map_err(|_| TransportError::Connect("局域网连接地址必须使用合法 IP:端口".into()))?;
    if sock.port() == 0 || matches!(sock, SocketAddr::V6(v6) if v6.scope_id() != 0) {
        return Err(TransportError::Connect(
            "局域网连接地址端口或 IPv6 作用域非法".into(),
        ));
    }
    let ip = sock.ip();
    let allowed = match ip {
        IpAddr::V4(v4) => {
            !v4.is_unspecified()
                && !v4.is_multicast()
                && !v4.is_broadcast()
                && !v4.is_link_local()
                && (v4.is_loopback()
                    || v4.is_private()
                    || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
                    || (v4.octets()[0] == 198 && (v4.octets()[1] == 18 || v4.octets()[1] == 19)))
        }
        IpAddr::V6(v6) => {
            !v6.is_unspecified()
                && !v6.is_multicast()
                && (v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00)
        }
    };
    if !allowed {
        return Err(TransportError::Connect(
            "局域网连接地址仅允许局域网私网或本机回环 IP".into(),
        ));
    }
    let path = uri.path();
    if !matches!(path, "" | "/" | "/ws") {
        return Err(TransportError::Connect(
            "局域网连接地址路径仅允许 /ws".into(),
        ));
    }
    Ok(format!("ws://{sock}{path}"))
}

/// 局域网 WebSocket 传输实现（`Default` 默认为端到端加密模式，`new()` 仅供底层明文单测使用）。
#[derive(Debug, Clone)]
pub struct LanTransport {
    encrypted: bool,
    keypair: Option<Arc<NoiseKeypair>>,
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
            keypair: keypair.map(Arc::new),
        }
    }
}

impl Default for LanTransport {
    fn default() -> Self {
        Self::encrypted(None)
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
                let normalized = validate_lan_ws_url(url)?;
                let pinned = if self.encrypted {
                    Some(require_pinned_pub_key(expected_pub_key.as_deref())?)
                } else {
                    None
                };
                let display = sanitize_relay_url_for_pairing(&normalized);
                let init_limit = if self.encrypted {
                    PRE_AUTH_READ_LIMIT
                } else {
                    usize::MAX
                };
                let (socket, budget) = connect_client_ws(
                    normalized.as_str(),
                    ws_config(),
                    None,
                    init_limit,
                    false,
                    &display,
                )
                .await?;
                let raw: Box<dyn Channel> =
                    Box::new(WsChannel::from_client(socket, display, budget));
                match pinned {
                    Some(key) => {
                        let ch =
                            handshake_pinned_initiator(raw, self.keypair.as_deref(), key).await?;
                        ch.unlock_large_frames();
                        Ok(ch)
                    }
                    None => Ok(raw),
                }
            }
            Endpoint::WssRelay { .. } => Err(TransportError::Connect(
                "LanTransport 不处理 WSS 中继端点".into(),
            )),
        }
    }

    async fn listen(&self, bind_addr: &str) -> Result<Box<dyn Listener>, TransportError> {
        let kp = if self.encrypted {
            Some(match &self.keypair {
                Some(kp) => Arc::clone(kp),
                None => Arc::new(NoiseKeypair::generate()?),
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

    #[test]
    fn validate_lan_ws_url_blocks_ssrf_and_injection() {
        assert!(validate_lan_ws_url("ws://127.0.0.1:39771/ws").is_ok());
        assert!(validate_lan_ws_url("ws://192.168.1.10:39771/ws").is_ok());
        assert!(validate_lan_ws_url("ws://[::1]:39771/ws").is_ok());
        for bad in [
            "ws://169.254.169.254:80/ws",
            "ws://127.0.0.1:8080/internal?confirm=1",
            "ws://user:pass@127.0.0.1:8080/ws",
            "ws://8.8.8.8:80/ws",
            "ws://example.com:80/ws",
            "wss://127.0.0.1:39771/ws",
            "ws://127.0.0.1:39771/other",
        ] {
            assert!(
                validate_lan_ws_url(bad).is_err(),
                "必须拒绝非法局域网地址: {bad}"
            );
        }
    }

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
        server.unlock_large_frames();
        client.send(payload.clone()).await.expect("send");
        let got = server.recv().await.expect("recv").expect("some");
        assert_eq!(got, payload);
    }

    #[tokio::test]
    async fn encrypted_lan_blocks_oversized_frame_before_unlock_and_rejects_browser_origin() {
        let hub_kp = NoiseKeypair::generate().expect("hub kp");
        let hub_pub = hub_kp.public_base64();
        let server_t = LanTransport::encrypted(Some(hub_kp));
        let client_t = LanTransport::encrypted(None);

        let listener = server_t.listen("127.0.0.1:0").await.expect("监听");
        let addr = listener.local_addr();
        let url = format!("ws://{addr}/ws");

        // 1. 浏览器 Origin 头必须被 403 拒绝（阻断网页 CSWSH）
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut req = url.as_str().into_client_request().expect("req");
        req.headers_mut().insert(
            tokio_tungstenite::tungstenite::http::header::ORIGIN,
            tokio_tungstenite::tungstenite::http::HeaderValue::from_static("https://evil.example"),
        );
        let origin_res = tokio_tungstenite::connect_async(req).await;
        assert!(
            origin_res.is_err(),
            "带浏览器 Origin 头的局域网 WS 必须被拒绝"
        );

        // 2. 未调用 unlock_large_frames() 前，超过 64 KiB 的大帧必须被底层读限额拦截
        let ct = client_t.clone();
        let u2 = url.clone();
        let client_task = tokio::spawn(async move {
            ct.connect(&Endpoint::LanWs {
                url: u2,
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

        let oversized = vec![7u8; 96 * 1024];
        let _ = client.send(oversized).await;
        let recv_res = timeout(Duration::from_secs(3), server.recv())
            .await
            .expect("recv timeout");
        assert!(recv_res.is_err(), "未解锁大帧前超过 64 KiB 必须拒绝");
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
