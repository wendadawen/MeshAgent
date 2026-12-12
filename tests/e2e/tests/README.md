# tests/e2e/tests

常规测试分两组，同组共用一个测试程序。新增场景要在对应的 `main.rs` 声明模块，避免只放文件却没有执行。

- `cargo test --workspace --test hub`：会话全流程、重连、网络、交接、协作及文件访问。
- `cargo test --workspace --test sessions`：会话隔离、续聊、插话、历史授权与后台命令。追加 `cursor_continuity::` 等模块名可单独验证。需改变运行环境的用例仍通过独立子进程执行，必须检查确有一个用例通过。
- `cursor_live.rs`：单独的真机入口，默认不请求模型。使用条件见 [设计文档](../../../docs/DESIGN.md)。
