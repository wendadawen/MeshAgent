# MeshAgent 设计文档

> 本文档记录 MeshAgent 的核心目标、设计原则、功能边界、工程目录、核心抽象接口与分阶段路线。随着后续实测和体验反馈，文档允许演进，但必须守住底线原则。

---

## 1. 核心目标

MeshAgent 只围绕两件本质需求构建，避免沦为大杂烩：

1. **多端稳控本机 Agent**：用手机（优先 Android App）与电脑（优先 Mac 桌面端）稳定、低延迟地远程控制电脑上的编程 Agent（Cursor / Codex / Claude Code / Antigravity），根治断连、假死与漏消息。
2. **总控私下带队协作**：人只与一个总控 Agent 对话，总控在授权范围内私下调度其他 Agent 干活、隔离改代码并汇总结果；人随时可点开任意小弟围观或接管，彻底去掉死板流程和过多限制。

---

## 2. 设计原则（底线）

1. **第一性原理与极简克制**
   - 每一个模块、目录、抽象层都必须有不可替代的理由，能砍就砍。
   - 不为了“看起来完整”提前写空壳代码或伪抽象；目录归属提前定死，具体实现按阶段用到时再落盘。
2. **含义统一、职责单一**
   - 命名直白无歧义，每个目录和文件只负责一件事。
   - 拒绝把不同层次的能力塞进杂物桶（如重型业务与轻工具混放、传输加密与纯数据结构混放）。
3. **充分解耦、接口高度抽象**
   - 跨层、跨模块交接**只通过极窄的强类型抽象接口**，严禁跨层直调内部实现。
   - 依赖严格单向无环，利用 Rust Workspace 在编译期硬锁包边界，不靠人自觉。
   - 厂商怪癖锁死在对应 Provider 目录内；操作系统差异锁死在原生壳内；重型外围能力（如浏览器控制）走外部 MCP，**绝不侵入主程序**。
4. **治本不打补丁、稳定优先**
   - 弃用多层脆弱拼凑（如 QUIC 套 HTTP/1.1 再挂 SSE、易卡死的中间进程托管层）。
   - 用“单条加密通道 + 递增序号落盘 + 断线按序号补齐”从根上治断连和假死。
   - 核心链路坚持真实进程、真实存储验证，并配套自动化架构守卫防止腐化。
5. **小步快跑、每期可体验**
   - 分阶段交付，每完成一阶段即可真机上手验证，再进入下一阶段。

---

## 3. 核心架构模型

整个系统只有 **3 个运行体**：

- **电脑后台（`server`）**：常驻无界面进程（Mac / Windows / Linux 通用）。直接托管 CLI 子进程，按递增序号持久化事件流，对外承接客户端指令，对内为总控提供极简 MCP。
- **用户端（`clients`）**：纯客户端，Mac 桌面端与 Android App 共享 100% React 界面与同一套 Rust 连接引擎；未来无缝扩展 Windows / iOS / 网页端（Linux 仅作后台服务端，不做客户端）。
- **国内中转（`wss-relay`）**：部署在自建国内服务器的极简单文件程序，仅在外出 4G/5G 时盲转端到端加密数据包，不存任何业务数据、不可见明文。

---

## 4. 功能范围与关键决策

### 4.1 核心对话与 Agent 托管
- **目标 Agent**：Cursor（1 期用 Grok 4.7 跑通闭环）、Codex、Claude Code、Antigravity（`agy`）。
- **托管策略**：后台直接管理 CLI 子进程，重启后通过各 CLI 自带会话 ID 续聊（不做复杂中间托管层）。
- **权限模式**：两档——**默认全自动** / **按需审批**（由各 CLI 自身判断高危操作并触发，同步弹至电脑与手机确认）。
- **日常体验**：实时流式输出、打断、消息排队与中途插话、切换模型、上下文用量与压缩、斜杠命令、会话搜索/改名/归档、选项目目录、与本机终端会话互通；后续补齐发图片/附件、Token 用量与费用统计。

### 4.2 总控私下带队
- **统一会话模型**：不拆“单聊域 / 团队域”，人控与总控调度共用一套会话底层。
- **授权可控**：创建总控时由人勾选允许调用的小弟 Agent 与模型白名单。
- **不打扰原则**：小弟业务疑问先回总控；执行默认全自动 + 可选独立 Git worktree 防改冲突（由总控 MCP 触发），敏感场景可显式开审批。
- **防卡死与可控**：小弟完成、报错或超时无输出时自动唤醒总控；界面折起小弟轻状态，人随时可点开围观、插话或打断。
- **外部 MCP**：作为所有会话通用配置透传（单聊和总控均可挂载），浏览器控制等重外围走外部 MCP，不进主仓库。

### 4.3 连接、安全与系统通知
- **连接策略**：同 Wi-Fi 优先局域网直连，切 4G/5G 自动切自建国内服务器 WSS 加密中继（Noise 端到端加密）；传输层抽象隔离，预留 `p2p` 扩展口。
- **防断连与续传**：强心跳 + 服务端递增序号 `seq` 持久化 + 客户端重连携带 `since_seq` 补齐。
- **系统通知**：电脑端发桌面原生通知；无 FCM 的国产 Android 采用 App 后台轻保活连接 + 本地系统通知（不强求彻底离线推送，不接厂商 SDK）；未来按需扩展 iOS / 网页。
- **设备与待处理（自主设计）**：一次性配对码粘贴接入（**不做 App 内置相机扫码**）、已配对设备清单/分级权限/一键踢下线、全局待处理审批/反问直达；支持多台电脑切换。

### 4.4 账号、代理与 CLI 管理（1 期留接口，后续落地）
- 多账号目录隔离、清理宿主机残留环境变量、API 中转账号、独立代理桥（秘钥不泄露给子进程）、防国内直连保护。
- 套餐额度查询、CLI 状态探测与主动安装/升级/卸载（1 期预留抽象接口，按需实现）。

### 4.5 工作区辅助（与对话彻底解耦）
- 远程终端（PTY）、Git 记录（改动对比/分支/提交）、项目目录选择与文件浏览/搜索/预览。

### 4.6 多端与更新
- 1 期 Mac 桌面端、2 期 Android App；后续扩展 Windows / iPhone / 网页端；桌面与移动端支持应用内自动更新。

---

## 5. 工程目录结构

```text
MeshAgent/
├── Cargo.toml                              # [1期] Rust Workspace（编译期硬锁包依赖）
├── crates/
│   ├── protocol/                           # [1期] 零内部依赖；唯一纯数据契约，自动导出前端 TS 类型
│   │   └── src/
│   │       ├── lib.rs                      # [接口] 统一导出全部协议类型
│   │       ├── command.rs                  # 客户端指令与返回（Session/Team/Auth/Workspace/Provider）
│   │       ├── event.rs                    # 服务端推送的带序号事件（EventEnvelope { seq, event }）
│   │       ├── model.rs                    # 领域模型（Session/Provider/Account/Device/Usage/Attachment）
│   │       └── pairing.rs                  # 一次性配对码结构与编解码
│   │
│   ├── transport/                          # [1期] 仅依赖 protocol；server 与原生客户端共用的加密传输层
│   │   ├── src/
│   │   │   ├── traits.rs                   # [接口] Transport / Listener / Channel / FrameCipher
│   │   │   ├── crypto.rs                   # [2期] Noise 端到端加密握手与加解密
│   │   │   ├── lan/                        # [1期] 本机 & 同 Wi-Fi 局域网直连
│   │   │   ├── wss/                        # [2期] 远程 WSS 接入实现
│   │   │   └── p2p/                        # [预留] 未来扩展 P2P 打洞只实现 traits.rs，业务零改动
│   │   └── wss-relay/                      # [2期] WSS 专用盲转单文件包（部署在自建国内服务器）
│   │       └── src/main.rs
│   │
│   ├── providers/                          # [1期] 仅依赖 protocol；隔离各家 Agent 怪癖
│   │   └── src/
│   │       ├── traits.rs                   # [接口] SessionDriver / AccountProvider / CliInstaller / EgressResolver
│   │       ├── registry.rs                 # 按厂商 ID 注册与获取 Provider
│   │       ├── egress/                     # [1期留口·3期实现] 独立代理桥 + 防国内直连保护
│   │       ├── cursor/                     # [1期] Cursor CLI（首期 Grok 4.7 验证）
│   │       ├── mock/                       # [1期] 确定性模拟进程驱动（真实进程测试用）
│   │       ├── codex/                      # [3期] Codex CLI
│   │       ├── claude/                     # [3期] Claude Code CLI
│   │       └── agy/                        # [3期] Antigravity CLI
│   │
│   ├── server/                             # [1期] 电脑端后台主服务（Mac/Win/Linux 通用）
│   │   └── src/
│   │       ├── main.rs                     # 唯一装配根（向抽象接口注入具体实现）
│   │       ├── storage/                    # [底座] 数据持久化
│   │       │   ├── traits.rs               # [接口] Store + BlobStore
│   │       │   ├── sqlite.rs               # [1期] SQLite 实现与迁移
│   │       │   └── blobs.rs                # [5期] 附件文件存储
│   │       ├── workspace/                  # [底座] 本机项目操作（与对话零耦合）
│   │       │   ├── traits.rs               # [接口] FileSystem / GitOps / TerminalHost
│   │       │   ├── files.rs                # [1期选目录·5期浏览/搜索/预览]
│   │       │   ├── git.rs                  # [4期 worktree·5期 Git 记录]
│   │       │   └── terminal.rs             # [5期] 远程终端 PTY
│   │       ├── sessions/                   # [核心] 单会话引擎（仅依赖 storage + providers 接口）
│   │       │   ├── manager.rs              # [1期] 生命周期、排队插话、审批、打断、切模型、压缩、搜索归档
│   │       │   ├── terminal_sync.rs        # [1期] 导入本机终端会话 / 导出续聊命令
│   │       │   ├── mcp_mount.rs            # [1期留口·4期] 任意会话透传外部 MCP 配置
│   │       │   └── usage.rs                # [5期] 用量与费用汇总
│   │       ├── team/                       # [上层·4期] 总控带小弟（单向调 sessions + workspace::GitOps）
│   │       │   ├── supervisor.rs           # 父子关系、小弟白名单、完成/报错/卡死超时自动唤醒总控
│   │       │   ├── mcp_server.rs           # 内置总控 MCP 协议入口
│   │       │   └── tools.rs                # 极简总控工具（拉起/派活/查进展/打断/worktree/问人）
│   │       └── gateway/                    # [上层·1期] 客户端网络入口
│   │           ├── auth.rs                 # 自主配对码、已配对设备清单、权限与踢下线
│   │           ├── router.rs               # 鉴权后分发 Command
│   │           └── stream.rs               # 基于 seq 的实时事件推送与断线补齐
│   │
│   ├── connector/                          # [1期] 仅依赖 protocol + transport；原生客户端共享连接引擎
│   │   └── src/
│   │       ├── traits.rs                   # [接口] HostConnector / CredentialStore / Notifier
│   │       ├── link.rs                     # 局域网优先切中继、强心跳、秒级重连、since_seq 续传
│   │       └── pool.rs                     # 多机连接池与状态管理
│   │
│   └── cli/                                # [1期] 仅依赖 protocol + connector；命令行工具
│       └── src/main.rs                     # 启停本机 server、生成配对码、终端调试对话
│
├── clients/
│   ├── ui/                                 # [1期] 100% 共享 React 界面（直接 build 即网页版）
│   │   └── src/
│   │       ├── protocol/generated/         # [自动生成] crates/protocol 导出的 TS 类型
│   │       ├── bridge/
│   │       │   ├── interface.ts            # [接口] ClientBridge（界面层唯一通信契约）
│   │       │   ├── tauri.ts                # [1期] 桌面/手机共用适配（Tauri IPC → connector）
│   │       │   └── web.ts                  # [5期] 网页版适配（浏览器 WebSocket）
│   │       ├── state/                      # 状态层（仅依赖 bridge/interface.ts：hosts/sessions/inbox）
│   │       └── views/                      # 界面层（chat/team/inbox/hosts/workspace/settings）
│   │
│   ├── desktop/                            # [1期] Mac / Windows 原生壳（启停本机 server + 桌面通知 + 更新）
│   └── mobile/                             # [2期] Android / iOS 原生壳（后台轻保活 + 手机通知 + 更新，无扫码）
│
├── tests/                                  # [1期] 架构边界守卫（arch/）+ 真实进程/真实存储端到端测试（e2e/）
└── docs/
    └── DESIGN.md                           # 本设计文档
```

---

## 6. 核心抽象接口边界（7 个唯一交接点）

| 序号 | 接口文件 | 核心职责 | 解耦目的 |
| --- | --- | --- | --- |
| 1 | `crates/protocol/src/lib.rs` | `Command → Reply` 与带序号 `EventEnvelope { seq, ts, event }` | 前后端唯一契约源，自动生成 TS 类型 |
| 2 | `crates/transport/src/traits.rs` | `Transport` / `Listener` / `Channel` / `FrameCipher` | `lan` / `wss` / 未来 `p2p` 完全可插拔 |
| 3 | `crates/providers/src/traits.rs` | `SessionDriver` / `AccountProvider` / `CliInstaller` / `EgressResolver` | 增删厂商只改对应目录，不触碰主干 |
| 4 | `crates/server/src/storage/traits.rs` | `Store` / `BlobStore` | 业务层不直接写 SQL 或磁盘路径 |
| 5 | `crates/server/src/workspace/traits.rs` | `FileSystem` / `GitOps` / `TerminalHost` | 本机项目操作与对话内核彻底隔离 |
| 6 | `crates/connector/src/traits.rs` | `HostConnector` / `CredentialStore` / `Notifier` | 统一连接引擎与平台安全存储/通知解耦 |
| 7 | `clients/ui/src/bridge/interface.ts` | `ClientBridge`（连接、发指令、订事件、平台能力） | 前端界面零原生 API 依赖，5 端 100% 共用 |

### 依赖铁律（严格单向无环）
- **包级依赖**：
  - `protocol`（零内部依赖）
  - `transport` ← `protocol`
  - `providers` ← `protocol`
  - `connector` ← `protocol` + `transport`
  - `server` ← `protocol` + `transport` + `providers`
  - `cli` / `clients/desktop` / `clients/mobile` ← `protocol` + `connector`
- **`server` 内部**：底座（`storage` / `workspace` 互不依赖）→ 核心（`sessions`）→ 上层（`team` 与 `gateway` 互不调用，仅向下调用）。
- **`clients/ui` 内部**：`protocol/generated` → `bridge/interface.ts` → `state` → `views`（单向不可逆）。

---

## 7. 前端设计规范（从第 1 天防返工）

1. **唯一设计变量 + 100% 局部样式**
   - 风格克制、清晰、高可读（对标 Apple / Cursor），原生支持亮色与暗色主题。
   - 所有颜色、字号、间距、圆角、弹层层级集中定义在 `clients/ui/src/styles/tokens.css`。
   - 除 `reset.css` 与 `tokens.css` 外，其余 100% 使用局部 CSS Modules（`.module.css`）；禁止写死颜色、任意像素与内联样式。
2. **窄屏优先、宽屏自然展开（一套响应式骨架覆盖全端）**
   - `< 960px`（手机/窄窗）：单屏聚焦（列表 ↔ 对话切换），输入区严格适配安全区与虚拟键盘，代码块局部横向滚动不撑破版面。
   - `≥ 960px`（桌面宽屏）：左栏主机与会话列表（可折叠）+ 中间主对话流 + 右侧按需抽屉（小弟状态 / 后续工作区工具，默认收起）。
   - 所有菜单、弹窗与确认框走统一 `Overlay` 基座，避免遮罩错乱与穿透。
3. **前端严格 4 层单向解耦**
   - `protocol/generated` → `bridge/interface.ts` → `state` → `components`（纯展示，仅收 props）/ `views`（页面组装）。
   - `clients/ui` 内置极薄内存模拟 `bridge`，支持纯浏览器 `npm run dev` 秒级热开发，不被 Rust 编译拖慢。

---

## 8. 规范化开发与测试流程

详见仓库根目录 `AGENTS.md`，核心落地为 3 条机制：

1. **先冻契约、再分包并行**：公共协议与 7 个接口文件先合入 `main` 冻结，随后多个子代理在独立 worktree 中按包并行实现，合入前统一审阅架构一致性。
2. **本机与 CI 同源 3 档验证**：
   - **开发自检（秒级）**：架构守卫 `tests/arch/check.mjs` + 改动包的单测。
   - **合入 / CI 门禁（< 30 秒）**：架构守卫 + Clippy 零警告 + 全量单测 + 精简真实进程 E2E（`tests/e2e`，真实 `server` + 真实 SQLite + `mock` 驱动）+ 前端类型检查与构建。多端重打包仅在打版本标签（`v*`）或手动触发时运行。
   - **真机 CLI 冒烟（按需手动跑，不进 CI）**：本机连真实认证 CLI（如 Cursor + Grok 4.7）验收完整对话。
3. **防测试腐败红线**：单测禁起外部重进程、严禁固定 `sleep` 等状态、严控 E2E 数量与单文件体量、禁止通过删测试或放宽阈值过关。

---

## 9. 分阶段实施路线（每阶段可真实体验）

- **第 1 阶段：极简底座 + Mac 桌面端 + Cursor（Grok 4.7）完整闭环**
  - 搭建 Workspace、7 个核心抽象接口、`tests/arch` 边界守卫与真实进程测试框架。
  - 落地 `protocol`、`transport(lan)`、`providers(cursor + mock)`、`server(storage/sqlite + workspace/files + sessions + gateway)`、`connector`、`cli`、`clients/ui`、`clients/desktop`。
  - **验收体验**：Mac 桌面端一键启停本机后台，选项目目录新建 Cursor（Grok 4.7）会话，顺畅体验流式输出、排队插话、打断、两档权限/审批、切模型、压缩、搜索归档、重启续聊。

- **第 2 阶段：Android App 稳连 Mac + 系统通知**
  - 落地 `transport(crypto + wss + wss-relay)`、自主配对与设备权限管理、待处理汇总、`clients/mobile`（Android 后台轻保活 + 本地系统通知，无扫码）。
  - **验收体验**：国内服务器部署 `wss-relay`，Android 粘贴配对码接入，在家局域网直连、切 4G/5G 秒切中继、息屏切后台回来毫秒补齐消息并收系统通知。

- **第 3 阶段：补齐主力 Agent + 账号与防风控**
  - 落地 `providers(codex + claude + agy + egress)`，实现多账号目录隔离、API 中转、独立代理桥、防国内直连与 CLI 可用性探测。
  - **验收体验**：Mac 与 Android 自由切换使用 4 个 Agent，账号与代理隔离生效。

- **第 4 阶段：总控私下带队**
  - 落地 `server/workspace/git(worktree)`、`server/team`（白名单校验、极简总控 MCP、卡死超时唤醒）、外部 MCP 透传与折叠式小弟状态界面。
  - **验收体验**：勾选可用小弟后只跟总控对话，看总控私下调多 Agent 隔离干活并汇总，随时点开接管或打断。

- **第 5 阶段：多机管理、工作区辅助与全端扩展**
  - 多台电脑池切换、远程终端 PTY、Git 记录、文件浏览搜索预览、图片附件、用量统计、应用内自动更新、CLI 装卸与额度查看、按需扩展 Windows / iPhone / 网页端及未来 P2P。
