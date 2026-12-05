//! 单条连接上的握手、心跳与 `since_seq` 增量补齐推流模块（占位骨架，由服务端核心子代理落地）。

/// 每次断线重连默认最大一次性补齐事件条数。
pub const DEFAULT_CATCHUP_LIMIT: u32 = 2000;
