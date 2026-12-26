//! 子进程双向标准输入/输出消息通道层（与具体 Agent 会话协议解耦）。

pub(crate) mod jsonrpc;
mod jsonrpc_guard;
pub(crate) mod ndjson;
mod ndjson_io;

#[cfg(test)]
mod boundary_tests;
