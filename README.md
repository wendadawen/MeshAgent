# MeshAgent

MeshAgent 是一个开源的多端编程助手控制工具，用于在一个统一界面里管理并操作一台或多台机器上的主流编程助手。

## 支持的编程助手

- **Cursor**
- **Antigravity**
- **Codex**
- **Claude Code**

## 核心概念

- **Hub**：运行 MeshAgent 后台服务、实际执行编程助手的电脑，可以有多台。
- **Link**：用于连接和控制 Hub 的客户端（桌面端、后续支持移动端）。所有 Link 权限平等，通过配对码接入。

## 主要特性

- **统一多助手管理**：同时管理多家编程助手的多个会话，按项目目录分组，也支持不选目录直接新建对话。
- **稳定不断线**：消息按序号落盘，网络波动重连后自动补齐遗漏内容，服务重启或休眠后可继续原会话。
- **完整交互体验**：实时流式输出、模型与思考深度切换、图片附件、工具执行原文记录、审批与提问卡片、排队与打断、系统通知。
- **平等配对与权限管理**：首次配对自动完成，管理员可管理已配对客户端、调整服务设置与启停后台。

## 使用与构建

### 1. 安装依赖

首次从源码构建前，需本机已安装 Rust 与 Node.js，并执行：

```bash
make install
```

### 2. 打包桌面应用（macOS）

```bash
make build
```

生成的应用位于 `target/release/bundle/macos/MeshAgent.app`，已内置后台服务，双击即可使用，也可拖入「应用程序」文件夹。

### 3. 本地开发与测试

```bash
make dev     # 编译后台并启动桌面端开发模式
make fmt     # 格式化全部后端与前端代码
make check   # 快速检查（目录规范、代码格式、前端类型）
make test    # 完整测试与验收（提交前运行）
make help    # 查看全部命令
```

平时运行产生的聊天记录、配置与日志保存在 `~/.meshagent/`（可通过环境变量 `MESHAGENT_HOME` 修改）。

## 项目目录

- [crates/](crates/)：核心服务、网络通信、连接管理与各家编程助手接入
- [clients/](clients/)：桌面客户端与共用界面
- [docs/](docs/)：设计文档与界面原型
- [tests/](tests/)：规范检查与自动化测试

每个目录与子目录下都附有简短的 `README.md`，说明各自用途。

## 文档与协作

- 设计文档：[docs/DESIGN.md](docs/DESIGN.md)
- 工程规范：[AGENTS.md](AGENTS.md)

## 开源协议

基于 [Apache-2.0](https://www.apache.org/licenses/LICENSE-2.0) 协议开源。
