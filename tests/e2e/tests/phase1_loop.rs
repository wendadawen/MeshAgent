//! 第 1 阶段精简真实链路端到端验证入口（由 CLI 与 E2E 子代理完整落地）。
//!
//! 覆盖：真实 `mesh-server` + 真实 SQLite + 确定性 `mock` 驱动：
//! 新建会话 → 流式输出 → 排队与插话 → 工具审批 → 打断 → 切换模型 → 服务重启续聊 → 断线按序号补齐。

#[test]
fn e2e_harness_compiles() {
    assert_eq!(mesh_protocol::PROTOCOL_VERSION, 1);
}
