# MeshAgent

**在一个统一、端到端加密的工作台里，通过 macOS 与 Android 随时控制多台机器上的本地编程助手。**

[English](README.md) · 简体中文 · [下载发布版](https://github.com/wendadawen/MeshAgent/releases) · [CI 状态](https://github.com/wendadawen/MeshAgent/actions/workflows/ci.yml) · [MITNC-1.0](LICENSE)

---

MeshAgent 直接复用你本机已登录的官方编程助手 CLI —— **Antigravity**、**Codex** 与 **Claude Code** —— 由常驻 Rust Hub 统一托管，并通过 Noise 端到端加密通道连接桌面端与手机端。

```text
┌──────────────────────────────┐         局域网直连（Noise 加密）        ┌────────────────────────┐
│         Hub（后台主机）       │ ◄───────────────────────────────────► │ Link（macOS / Android） │
│                              │                                       │                        │
│  mesh-server (Rust + SQLite) │       或自建盲转 WSS 中继转发          │  全端共享 React 界面    │
│   ├─ Agy     (agy acp)       │ ◄─────────► mesh-wss-relay ◄────────► │  多端平等配对接入      │
│   ├─ Codex   (app-server)    │             （仅转发密文）             │  实时同步与系统通知    │
│   └─ Claude  (stream-json)   │                                       └────────────────────────┘
└──────────────────────────────┘
```

## 核心特性

- **原生多 Agent 热常驻**：复用本机已登录的 **Antigravity**、**Codex**、**Claude Code**。支持原生执行中插话（Codex）、消息排队、单会话休眠/唤醒，以及停止时精准回收子进程树。
- **对话内协作**：内置 `mesh_team` MCP，仅在用户于「设置 → Agents」显式授权的模型范围内派发单层子会话；主对话内集中查看进度、按轮回看与按需停止。
- **Mac 与手机无缝接续**：通过一次性配对码/二维码平等接入多台设备；会话、已读状态、队列、审批与提问跨端同步，未发送草稿保留在各自设备本地。
- **一体化工作区**：
  - **文件**：文件名与内容统一搜索、大文件虚拟滚动按需高亮预览、下载与只读交互画布。
  - **Git**：只读分支、彩色提交图、变更列表与差异查看。
  - **任务**：通过 `mesh_bg` MCP 管理持久化后台命令、日志、会话进程树与到期提醒定时器。
  - **网页**：通过 CDP 实时查看与交互操作 Agent 驱动的浏览器标签，按会话隔离互不干扰。
- **端到端加密网络**：局域网直连与可选自建盲转 WSS 中继（`mesh-wss-relay`）均采用 Noise 加密与 Hub 公钥校验，中继服务器不可见任何明文。
- **额度与性能可视化**：官方额度与重置时间、上下文占用曲线、按 Agent 配置自动压缩阈值、TTFT 与整轮吞吐统计。

## 快速开始

### 1. 下载客户端

前往 [GitHub Releases](https://github.com/wendadawen/MeshAgent/releases) 下载对应安装包：

- **macOS 桌面端（`MeshAgent_*.dmg`）**：拖入「应用程序」即可使用，启动本机 Hub 后自动完成配对，支持应用内签名自动更新。
- **Android 手机端（`MeshAgent-*.apk`）**：安装后扫描桌面端「设置 → Link → 添加新 Link（生成配对码）」生成的配对二维码即可接入同一 Hub。

### 2. 准备本机 Agent CLI（Hub 侧）

MeshAgent 不接管你的账号或代理配置，按需安装并登录任意一个或多个官方 CLI：

| Agent | 命令 | 接入协议 |
| --- | --- | --- |
| **Antigravity** | `agy` | `agy acp` |
| **Codex** | `codex` | `codex app-server --stdio` |
| **Claude Code** | `claude` | 双向 `stream-json` |

在「设置 → Agents」中可检测已安装版本、勾选启用模型及设置上下文自动压缩阈值。

### 3. 可选：外出 4G/5G 远程连接（自建 WSS 中继）

网络模式默认「自动」：局域网内直连，离开局域网自动切换中继。从 [Releases](https://github.com/wendadawen/MeshAgent/releases) 下载 `mesh-wss-relay` 单文件，配置 `RELAY_TOKEN` 并用你自己的 Nginx / Caddy 挂上 HTTPS 反代，最后把 `wss://...` 地址填入桌面端「设置 → 网络 → 中继地址」保存即可。详见 [crates/transport/wss-relay/README.md](crates/transport/wss-relay/README.md)。

> **可选外部请求说明**：内置更新器对所有清单与安装包执行 Minisign 验签，并支持自动回落公开镜像（可在设置中切换为直连或关闭自动检查）；桌面应用自带 `@playwright/mcp`，独立 Hub 缺少对应版本的缓存时会按需通过 `npx` 下载（可在设置中关闭）。

## 本地构建与开发

需提前安装 **Rust ≥ 1.89** 与 **Node.js ≥ 22**（完整命令说明见 `make help`）：

```bash
make install        # 首次安装前端与桌面端依赖
make dev            # 编译本地 Hub 并启动桌面端开发模式
make fmt            # 格式化全部 Rust 与前端代码
make test-ui        # 前端格式、类型与单元测试
make test           # 全量验收（架构守卫、Clippy、全量单测与 E2E、前后端构建）
make build          # 打包本地 macOS 应用至 target/release/bundle/macos/
make release        # 正式发版打包 macOS 安装包与自动更新签名
make clean          # 清理全部编译缓存与前端构建产物
```

Hub 默认将数据存放在 `~/.meshagent/v4/`（可通过 `--data-dir` 或 `MESHAGENT_HOME` 自定义）。

## 目录结构

```text
├── crates/
│   ├── protocol/    # 唯一通信契约源（自动导出前端 TypeScript 类型）
│   ├── transport/   # Noise 端到端加密、局域网传输与 WSS 盲转中继
│   ├── execution/   # PATH 补全与子进程树回收
│   ├── providers/   # 三家原生 CLI 驱动与 Mock 驱动
│   ├── server/      # Hub 后台主服务（storage / workspace / sessions / team / gateway）
│   ├── connector/   # 客户端连接管理、路由切换与断线补齐
│   └── updater/     # 更新镜像路由与 minisign 验签下载引擎
├── clients/
│   ├── ui/          # 全端共享 React + TypeScript 界面
│   ├── desktop/     # Electron macOS 桌面端 + 纯 Rust 核心（内置原生 Chromium 与本地 Hub）
│   └── mobile/      # Android Tauri 移动端
└── tests/           # 架构守卫脚本与端到端测试套件
```

## 许可协议

本项目采用 **[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)**（`LicenseRef-MITNC-1.0`）协议。

除 Anthropic, PBC 及其关联方、爬虫、训练/评测管线与产品外，其余任何个人与组织均可按 MIT 风格条款自由使用、修改、分发与商用。完整条款见 [LICENSE](LICENSE)。
