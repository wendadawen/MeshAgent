# MeshAgent

在一个统一、极简的界面里，从电脑与手机稳定控制多台机器上的编程助手（**Cursor**、**Antigravity**、**Codex**、**Claude Code**）。

- **Hub**：运行后台服务、托管常驻 Agent CLI 与项目工作区的电脑（目前提供 macOS 安装包，服务端支持源码编译运行于 macOS / Linux / Windows）。
- **Link**：连接并控制 Hub 的客户端（macOS 桌面端、Android 手机 App，共享 100% React 界面，功能完全对等），所有 Link 通过一次性配对码平等接入。
- **WSS 中继（`mesh-wss-relay`）**：可选自建单文件盲转中继，在启用中继的路由下转发端到端加密帧，服务器不可见明文。

---

## 核心特性

> 开发分支使用协议 v4。升级时需同时更新 Hub 与客户端。本分支的自动化测试不代表已通过发布真机验收。

- **四家主力编程 CLI 统一常驻**：同时接入 Cursor（`agent acp`）、Antigravity（`agy acp`）、Codex（`codex app-server --stdio`）、Claude Code（双向 `stream-json` + SDK 控制协议），支持断线按序号 `since_seq` 无损补齐、原生打断与空闲自动休眠。
- **手机操作**：直接从输入框开始新对话，首条消息发送时才创建会话。停止独立于发送，不丢草稿。支持原生插话的驱动默认插话，其余驱动排队，不用中断模拟。
- **统一交互体验**：四家 CLI 均支持可点击结构化提问卡片（单选/多选/多题/自定义回答）与工具审批、交错式流式时间线、图片附件、会话中途无损切换 Agent、厂商官方额度与重置时间。
- **任意会话编组调度子会话**：无需切换模式，任意会话配置编组后即可拉起单层子会话并行协作，支持独立 Git worktree 隔离修改与通用外部 stdio MCP 透传。
- **桌面与手机对等的右侧工作区**：
  - **文件**：按文件类型渲染图标，支持 Markdown 预览/源码切换、代码语法高亮、JSON 格式化、图片预览与大图灯箱、SVG / CSV 表格预览，以及行号引用插入。
  - **Git**：只读增强视图，支持本地与远程分支切换及领先/落后计数、未提交改动列表与红绿 diff、提交搜索与单提交逐文件 diff。
  - **任务**：查看当前会话和直属子会话的托管任务、定时器与日志，按需展开当前会话的操作系统进程树。
  - **网页**：直接控制宿主机真实 Chrome（持久化登录态、多标签页、任意网址、桌面键鼠与手机触控/按需键盘），默认挂载外部 `@playwright/mcp` 与 Agent 随时同屏共控。
- **端到端加密与安全边界**：全链路 `Noise_XX_25519_ChaChaPoly_BLAKE2s` 加密与 Hub 公钥钉扎，区分读写（`write`）与管理（`admin`）两级 Link 权限。

---

## 安装与使用

### 1. 下载客户端

前往 [GitHub Releases](https://github.com/wendadawen/MeshAgent/releases) 下载对应安装包：

- **macOS 桌面端**：下载 `.dmg` 拖入「应用程序」即可，首次启动后可一键拉起本机 Hub 服务并自动完成配对，支持应用内自动更新。
- **Android 手机端**：下载 `.apk` 安装，打开后扫描桌面端「设置 → Link 授权 → 添加 Link」生成的配对二维码即可接入同一 Hub，同样支持应用内验签更新。

### 2. 准备本机 Agent CLI（Hub 侧）

MeshAgent 直接复用本机已登录的官方 CLI（不接管你的账号与代理工具），按需安装以下任意一个或多个并确保在终端中已登录可用：

| Agent | 依赖命令 | 说明 |
| --- | --- | --- |
| **Cursor** | `agent` | Cursor CLI，通过 `agent acp` 接入 |
| **Antigravity** | `agy` | Antigravity CLI，通过 `agy acp` 接入 |
| **Codex** | `codex` | OpenAI Codex CLI，通过 `codex app-server --stdio` 接入 |
| **Claude Code** | `claude` | Anthropic Claude Code CLI，通过双向 `stream-json` 接入 |

打开「设置 → Agents」即可检测本机已安装版本、勾选启用模型与配置上下文自动压缩阈值。

### 3. 外出 4G/5G 远程连接（自建 WSS 中继）

「设置 → 网络」默认自动选择，优先局域网直连，失败后使用已配置中继。选择「仅局域网」或「仅中继」时，只使用指定链路，离线也可切回自动。如需外出跨网连接，只需一台可公网访问的 Linux 云服务器与域名，一行命令即可完成部署：

```bash
curl -fsSL https://raw.githubusercontent.com/wendadawen/MeshAgent/main/scripts/deploy-wss-relay.sh -o deploy-wss-relay.sh
sudo DOMAIN=relay.example.com bash deploy-wss-relay.sh
```

部署完成后将输出的 `wss://你的域名?token=...` 粘贴到桌面端「设置 → 网络 → 远程中继地址」并保存，已配对的手机客户端会自动同步脱敏中继地址，自动模式下离开局域网时切换。详细说明见 [crates/transport/wss-relay/README.md](crates/transport/wss-relay/README.md)。

---

## 本地开发与构建

需本机已安装 Rust（≥ 1.88）与 Node.js（≥ 22）：

```bash
make install        # 首次安装前端与桌面端依赖
make dev            # 开发模式启动桌面端与热更新前端
make fmt            # 格式化全仓 Rust 与前端代码
make test-ui        # 日常界面自检
make test-hub       # 主机流程快检（模拟 Agent、跨片下载）
make test-sessions  # 日常会话回归，不调用真实模型
make test           # 提交前完整验收，包含桌面和移动端检查
make build          # 打包本地 macOS 应用（输出到 target/release/bundle/macos/MeshAgent.app）
```

开发与测试默认不生成调试符号。需要断点调试时运行 `CARGO_PROFILE_DEV_DEBUG=2 make dev`。各工作树使用独立的 `target/`，不要跨分支共用。升级旧工作树后如需释放空间，可在没有编译任务时运行 `cargo clean --profile dev`，只清理开发构建。

运行数据默认保存在 `~/.meshagent/`（可在「设置 → Hub 服务」查看路径与实时日志）。

## 目录与文档

- [crates/](crates/)：协议契约（`protocol`）、加密与中继传输（`transport`）、会话执行隔离（`execution`）、四家 CLI 驱动（`providers`）、Hub 主服务（`server`）、客户端连接引擎（`connector`）、共享更新引擎（`updater`）
- [clients/](clients/)：全端共享界面（`ui`）、macOS 桌面端（`desktop`）、Android 移动端（`mobile`）
- [scripts/deploy-wss-relay.sh](scripts/deploy-wss-relay.sh)：Linux 一键部署 WSS 中继（systemd + Caddy 自动 HTTPS）
- [docs/DESIGN.md](docs/DESIGN.md)：架构设计、7 大抽象边界与分阶段路线
- [AGENTS.md](AGENTS.md)：工程与协作规范
- [tests/](tests/)：架构守卫（`arch/`）与真实进程 E2E 测试（`e2e/`）

## 开源协议

[Apache-2.0](https://www.apache.org/licenses/LICENSE-2.0)
