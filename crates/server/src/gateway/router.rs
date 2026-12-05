//! RPC 指令路由分发模块（占位骨架，由服务端核心子代理落地）。

use mesh_protocol::{Command, ErrorPayload, RpcResult};

/// 占位分发入口。
pub fn unimplemented_reply(command: &Command) -> RpcResult {
    RpcResult::Err(ErrorPayload::new(
        "unimplemented",
        format!("指令尚未实现: {command:?}"),
    ))
}
