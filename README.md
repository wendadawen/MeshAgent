# MeshAgent

在一个统一、极简的界面里，从电脑与手机稳定控制多台机器上的编程助手（**Cursor**、**Antigravity**、**Codex**、**Claude Code**）。

- **Hub**：运行后台服务、托管常驻 Agent CLI 与项目工作区的电脑（目前提供 macOS 安装包，服务端支持源码编译运行于 macOS / Linux / Windows）。
- **Link**：连接并控制 Hub 的客户端（macOS 桌面端、Android 手机 App，共用 React 界面，系统能力按实际平台提供），所有 Link 通过一次性配对码平等接入。
- **WSS 中继（`mesh-wss-relay`）**：可选自建单文件盲转中继，在启用中继的路由下转发端到端加密帧，服务器不可见明文。

---

## 核心特性

> 开发分支使用协议 v4。升级时需同时更新 Hub 与客户端。本分支的自动化测试不代表已通过发布真机验收。

- **原生对话**：复用本机已登录的 Cursor、Antigravity、Codex 和 Claude Code。直接输入，发送第一条消息时才建会话；支持原生插话时默认插话，其他情况排队。可以单独启动、休眠和切换 Agent。
- **对话内协作**：在「设置 → Hub 服务 → 协作允许模型」授权，默认不允许派工。可调度的模型与个人选模列表分开配置。在主对话中展开协作、回看各轮结果，也可选「单独继续」。停止只打断当前对话；「停止全部」才包括仍归它负责的协作，不会取消独立命令和定时器。
- **手机和 Mac 接续**：Hub 同步会话、已读状态和已提交的模型偏好；草稿、权限偏好和设备布局留在本机。需要做决定时可处理提问与工具审批。查阅其他独立会话的历史须由本人指定来源并授权一次，全自动模式也不能代替这一步。
- **额度与性能**：查看厂商提供的额度、重置时间及每轮令牌与延迟。只对存在原生起止记录的推理展示逐次统计，不用工具间隔推测请求次数。
- **工作区**：
  - **文件**：搜索、预览、下载或交由外部编辑器打开；画布保留本地交互，不把操作回传给 Agent。
  - **Git**：只读查看分支、提交图、未提交改动和差异；Hub 不自动创建、合并或删除工作树。
  - **任务**：查看当前会话和直属协作的后台命令、日志与定时器。重启后到期提醒只补一次，不重跑旧命令。
  - **网页**：观察或接管 Agent 打开的 Chrome 页面，按会话归属管理标签；独立对话不能接管对方的页面。
- **配对与保护**：直连和中继均用 Noise 加密并校验 Hub 公钥。新配对的 Link 权限平等，可以逐台撤销；旧版读写 Link 仍受限，须明确升级或撤销重配。当前仅在 macOS 验证了 CLI 的会话文件限制，不能把共享工作目录当作历史隔离边界。

---

## 安装与使用

### 1. 下载客户端

前往 [GitHub Releases](https://github.com/wendadawen/MeshAgent/releases) 下载对应安装包：

- **macOS 桌面端**：下载 `.dmg` 拖入「应用程序」即可，首次启动后可一键拉起本机 Hub 服务并自动完成配对，支持应用内自动更新。
- **Android 手机端**：下载 `.apk` 安装，打开后扫描桌面端「设置 → Link → 生成配对码」生成的配对二维码即可接入同一 Hub，同样支持应用内验签更新。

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

**从 v3 切换到 v4 时，请先停止旧 Hub 并关闭旧版自启。** v4 从空白开始，不导入旧会话、配置和设备配对。更新两端后启动 Hub，使用新配对码重新连接；需要自启时重新开启。旧目录不会被自动清空。

v4 的 Hub 数据默认保存在 `~/.meshagent/v4/`（在「设置 → Hub 服务」查看路径与日志）。自定义 `--data-dir` 或 `MESHAGENT_HOME` 请直接指向一个新目录；下次启动继续使用同一目录。

## 目录与文档

- [crates/](crates/)：协议契约（`protocol`）、加密与中继传输（`transport`）、会话执行隔离（`execution`）、四家 CLI 驱动（`providers`）、Hub 主服务（`server`）、客户端连接引擎（`connector`）、共享更新引擎（`updater`）
- [clients/](clients/)：全端共享界面（`ui`）、macOS 桌面端（`desktop`）、Android 移动端（`mobile`）
- [scripts/deploy-wss-relay.sh](scripts/deploy-wss-relay.sh)：Linux 一键部署 WSS 中继（systemd + Caddy 自动 HTTPS）
- [docs/DESIGN.md](docs/DESIGN.md)：架构设计、7 大抽象边界与分阶段路线
- [AGENTS.md](AGENTS.md)：工程与协作规范
- [tests/](tests/)：架构守卫（`arch/`）与真实进程 E2E 测试（`e2e/`）

## 开源协议

[Apache-2.0](https://www.apache.org/licenses/LICENSE-2.0)
