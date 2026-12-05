//! 单主机长连接管理器（占位骨架，由传输与连接子代理完整落地：心跳、退避重连与 `since_seq` 续传）。

use std::time::Duration;

/// 默认心跳发送间隔。
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
/// 默认单次 RPC 请求超时时间。
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
