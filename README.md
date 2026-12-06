# MeshAgent

在一个统一界面里稳定控制多台机器上的编程助手（Cursor、Antigravity、Codex、Claude Code）。

- **Hub**：运行后台服务、实际执行编程助手的电脑。
- **Link**：连接并控制 Hub 的客户端（桌面端、后续支持移动端），所有 Link 通过配对码平等接入。

## 快速开始

需本机已安装 Rust 和 Node.js：

```bash
make install   # 首次安装前端依赖
make build     # 打包独立桌面应用（输出到 target/release/bundle/macos/MeshAgent.app）
make dev       # 开发模式启动
```

更多命令运行 `make` 查看，运行数据默认保存在 `~/.meshagent/`。

## 目录与文档

- [crates/](crates/)：后台服务、通信、连接管理与编程助手接入
- [clients/](clients/)：桌面客户端与共用界面
- [docs/DESIGN.md](docs/DESIGN.md)：架构设计与分阶段路线
- [AGENTS.md](AGENTS.md)：工程与协作规范
- [tests/](tests/)：规范检查与自动化测试

## 开源协议

[Apache-2.0](https://www.apache.org/licenses/LICENSE-2.0)
