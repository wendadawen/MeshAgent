//! 传输层核心抽象接口（7 大交接点之一）。
//!
//! 局域网直连（`lan`）、远程 WSS 中继（`wss`）与未来 P2P 打洞（`p2p`）均实现本文件接口，
//! 上层 `server` 与 `connector` 只依赖这里的抽象，更换或新增传输方式时零改动。

use async_trait::async_trait;
use thiserror::Error;

/// 传输层统一错误。
#[derive(Debug, Error)]
pub enum TransportError {
    #[error("建立连接失败: {0}")]
    Connect(String),
    #[error("监听绑定失败: {0}")]
    Bind(String),
    #[error("收发数据失败: {0}")]
    Io(String),
    #[error("数据帧编解码或加解密失败: {0}")]
    Codec(String),
    #[error("Hub 公钥指纹不匹配: {0}")]
    PublicKeyMismatch(String),
    #[error("通道已关闭")]
    Closed,
}

/// 抽象连接目标（可平滑扩展局域网、WSS 中继与 P2P 节点）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// 本机或同局域网 WebSocket 地址（例如 `ws://127.0.0.1:39771/ws`）。
    LanWs {
        url: String,
        /// 期望的 Hub 静态公钥（Base64）；启用 Noise XX 加密且有值时校验防中间人。
        expected_pub_key: Option<String>,
    },
    /// 经由远程加密 WSS 中继接入指定节点。
    WssRelay {
        relay_url: String,
        node_id: String,
        /// 期望的 Hub 静态公钥（Base64）；有值时校验防中间人。
        expected_pub_key: Option<String>,
    },
}

/// 全双工字节帧通道（一条连接同时承载请求/响应与实时事件推送）。
#[async_trait]
pub trait Channel: Send + Sync {
    /// 发送一帧原始字节（通常为 JSON 编码后的协议帧）。
    async fn send(&self, payload: Vec<u8>) -> Result<(), TransportError>;
    /// 接收下一帧字节；对端正常关闭返回 `Ok(None)`。
    async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError>;
    /// 主动关闭通道。
    async fn close(&self) -> Result<(), TransportError>;
    /// 同步标记通道失效并唤醒并发等待者（用于异步取消 `Drop` 路径立即打断阻塞中的 `recv`）。
    fn close_now(&self) {}
    /// 返回对端可读地址，便于日志排查。
    fn peer_label(&self) -> String;
    /// 鉴权完成后解除握手期小流量读限额，允许传输大文件与实况画面帧；中继链路须待对端放行确认。
    async fn unlock_large_frames(&self) -> Result<(), TransportError> {
        Ok(())
    }
    /// 返回底层最近一次分片写推进的单调时间戳（不支持分片追踪的模拟通道返回 `None`）。
    fn last_write_progress(&self) -> Option<tokio::time::Instant> {
        None
    }
    /// 返回底层最近一次入站分片读推进的单调时间戳（不支持分片追踪的模拟通道返回 `None`）。
    fn last_read_progress(&self) -> Option<tokio::time::Instant> {
        None
    }
}

/// 服务端连接监听器。
#[async_trait]
pub trait Listener: Send + Sync {
    /// 阻塞等待下一条接入通道。
    async fn accept(&self) -> Result<Box<dyn Channel>, TransportError>;
    /// 返回实际监听地址（传入 `:0` 随机端口时可获取真实端口）。
    fn local_addr(&self) -> String;
}

/// 客户端拨号工厂接口（仅负责主动建连；服务端监听直接使用具体 `LanListener` / `WssListener`）。
#[async_trait]
pub trait Dialer: Send + Sync {
    /// 主动连接到远端或本机目标。
    async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Channel>, TransportError>;
    /// 同局域网零中继自动发现指定 Hub 的实时直连地址（默认空实现，避免测试拨号器向外发包）。
    async fn discover_lan_urls(
        &self,
        _node_id: &str,
        _timeout: std::time::Duration,
    ) -> Vec<String> {
        Vec::new()
    }
}
