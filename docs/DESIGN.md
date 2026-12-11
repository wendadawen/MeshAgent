# MeshAgent 设计文档

> 本文档记录 MeshAgent 的核心目标、统一命名、设计原则、功能边界、工程目录、核心抽象接口与分阶段路线。

---

## 1. 统一命名与核心目标

### 1.1 统一命名（全链路文档、界面、代码标识符与通知一致）

| 名称 | 含义 |
| --- | --- |
| **Hub** | 运行 MeshAgent 服务、真正执行 Agent 的机器（Mac / Windows / Linux），可有多台 |
| **Link** | 用于控制 Hub 的客户端（桌面端、手机 App、平板），需配对授权；所有 Link 完全平等 |
| **Hub 服务** | 运行在 Hub 上的常驻后台进程（`crates/server`） |

代码中同样只用这两个词：表示 Hub 一律用 `hub`（不用 host），表示客户端一律用 `link`（不用 device），「一条网络连接」用 `conn`，不借用 link。

### 1.2 核心目标

MeshAgent 只围绕两件核心需求构建：

1. **多端稳控 Hub 上的 Agent**：用任意 Link（Mac 桌面端、Android App 等，功能完全一致）稳定、低延迟地控制多台 Hub 上的编程 Agent（Cursor / Antigravity / Codex / Claude Code），解决断连、假死与漏消息问题。
2. **任意会话按编组调度子会话**：不设固定“团队模式”；任何会话只要配置了子会话编组，即可在授权范围内派发单层子会话并行工作、在独立 Git worktree 中隔离改代码并汇总结果，人随时可点开任意子会话查看、插话或接管。

---

## 2. 设计原则（底线）

1. **克制与必要**
   - 每一个模块、目录、抽象层都必须有不可替代的理由，能砍就砍。
   - 不提前写空壳代码或伪抽象；目录归属定死，具体实现按阶段落地。
2. **含义统一、职责单一**
   - 命名直白无歧义，每个目录和文件只负责一件事。
3. **充分解耦、接口清晰**
   - 跨层、跨模块交接**只通过 7 个核心强类型抽象接口**，严禁跨层直调内部实现。
   - 依赖严格单向无环，通过 Rust Workspace 在编译期约束包边界。
   - 厂商差异隔离在 `crates/providers` 内部；OS 差异隔离在原生壳内；重型外围能力（如浏览器控制）走外部 MCP，**不侵入主程序**。
4. **稳定优先**
   - 用“单条加密通道 + 递增序号 `seq` 落盘 + 断线按 `since_seq` 补齐”治断连和漏消息；
   - 工具输入/输出按原文完整落盘（仅设 64KB 防异常护栏），前端按需折叠展开，保证排障与跨 Agent 交接无信息损失；
   - 配套自动化架构守卫与真实进程 E2E 防止架构腐化。
5. **小步快跑、每期可体验**
   - 分阶段交付，每阶段真机验证过关再进入下一阶段。

---

## 3. 核心架构模型

整个系统只有 **3 个运行体**：

- **Hub 服务（`crates/server`）**：运行在 Hub 上的常驻无界面进程（Mac / Windows / Linux 通用）。直接管理各家 Agent 常驻热进程（空闲休眠时长可调、默认 15 分钟，归档立即回收），按递增序号持久化事件流，对外承接 Link 指令，对内按需向父会话提供总控 MCP。
- **Link 客户端（`clients/`）**：纯客户端。桌面端与手机 App 共享 100% React 界面与同一套 Rust 连接引擎，**桌面端与手机端功能保持一致**，后续可扩展 Windows / iOS / 网页端。
- **国内中转（`wss-relay`）**：部署在自建国内服务器的极简单文件程序，仅在外出 4G/5G 时盲转端到端加密帧，不存业务数据、不可见明文。

---

## 4. 功能范围与已确认决策

### 4.1 核心对话、模型与会话身份
- **4 家主力 Agent（全部热常驻）**：Cursor（`agent acp`）、Antigravity（`agy acp`）、Codex（`codex app-server --stdio`）、Claude Code（双向 `stream-json` + SDK 控制协议）。
- **无感续聊**：Hub 服务重启、空闲休眠或子进程异常退出后，通过落盘的 `external_id` 自动恢复续聊（不提供“复制终端续聊命令”功能）。
- **模型选择（解耦参数）**：人只选「Agent → 模型族 → 推理强度（→ 快速档 / Thinking）」，由各厂商驱动负责映射为真实 CLI 参数；上下文上限由驱动动态上报持久化。会话中途修改模型/强度/快速档在运行中于下一轮生效。
- **可选项目目录**：新建会话可不选目录（`cwd = None`，侧栏归入「无项目」，后台自动在 `~/.meshagent/sessions/<id>/workspace/` 分配沙箱目录）。不提供物理删除会话，统一使用归档。
- **权限模式与提问**：
  - 两档权限：**全自动（`auto`）** / **需审批（`ask`）**；
  - 支持 **提问卡片**（Agent 向人发起结构化选项或自由输入提问），与审批一并汇入全局「待处理」。
- **日常体验**：交错式流式时间线（思考 / 正文 / 工具卡片严格按发生顺序渲染）、60/120fps 平滑吐字、回合页脚（完成于 / 实际用时 / 单独列出的等待人处理耗时 / tokens / 所用模型 / 一键复制 / 报错一键重试）、排队与插话、原生不杀进程打断、仅图片附件（粘贴/拖拽/按钮，仅 Codex 不支持图片的模型置灰）、4 个通用斜杠命令（`/compact` `/clear` `/model` `/help`）、新建会话自动沿用上次选择。
- **会话中途切换 Agent（第 3 期）**。空闲或出错时先选择目标模型与参数，再一次提交。Hub 按会话保存各 Agent 的配置、原生线程和已接续位置。切回时恢复原线程，并转接离开期间的对话。原生线程失效时从 Hub 历史恢复。交接优先保留用户要求，超额原文保存在会话自己的 `handoff-raw.md`。
- **上下文和费用**。水位来自单次模型调用，回合用量来自整轮统计。累计费用按原生线程做差。曲线按事件时间绘制，只对驱动确认的压缩计数，线程切换处断开。

### 4.2 任意会话调度子会话（第 4 期）
- **无“团队模式”**：任何会话均可拉起单层子会话（子会话不能再拉起子会话），界面与普通会话一致，侧栏以父子缩进展示。
- **子会话编组（会话属性）**：新建时可配、之后在「上下文胶囊 → 会话信息 → 配置/编辑」修改。编组为一张表，每行含「Agent、模型、推理强度、快速档、思考模式、权限档位、人数（1–8）」；人数即该行并发上限，超槽任务自动排队；另配会话级「无输出唤醒父会话时长」。编组为空表示不拉起子会话。
- **隔离 worktree**：仅当父会话有 Git 目录且总控 MCP 显式触发时，在 `~/.meshagent/sessions/<child_id>/worktree/` 创建隔离副本（分支 `mesh/<parent>-<child>`），合并或丢弃由父会话决策，界面不展示 diff；父会话无目录时子会话共用其目录。
- **审批与提问路由**：
  - `auto`：子会话全自动，不发审批也不经过父会话；
  - `ask`：子会话的审批与提问先交父会话决策；父会话判断为高风险（或 90 秒无响应）时上报给人进入全局「待处理」，子会话明确展示决策来源（父会话 / 人）。
- **归档联动**：归档父会话时取消排队任务、优雅停掉运行中子会话并一并归档（未合并 worktree 保留分支仅清目录）。
- **外部 MCP**：作为所有会话通用配置透传；浏览器控制等重型外围只通过外部 MCP 接入。

### 4.3 Hub / Link 连接、权限与多端体验
- **Link 完全平等**：与 Hub 同机的桌面端和手机等其它 Link 没有任何区别——都凭配对换来的凭证连接，都出现在 Hub 的 Link 列表里，都可被降级与踢下线；Hub 不存在「本机管理员」之类的特殊身份。
- **Link 两级权限**：仅保留 **读写（`write`）** 与 **管理（`admin`）**（去掉只读）。Hub 级管理页面（Hub 服务、Link 授权、外部 MCP）仅 `admin` 级 Link 可见可改；网络页（含本 Link 自己的局域网/中继开关）、Agents（只读）与用量页对 `write` 级 Link 开放。最后一个管理员 Link 不能被踢下线或降级，避免 Hub 失去管理者。
- **首次配对**：Hub 还没有任何 Link 时，自动生成一次性管理员配对码，写入数据目录 `pairing.code`（仅本机用户可读）并打印到日志；同机桌面端读到后自动完成配对，配对成功即作废。这是「能接触到这台机器」带来的一次性信任起点，配对出的 Link 与其它 Link 完全相同。
- **添加 Hub**：所有 Link 统一用配对码添加 Hub（码内含 Hub 编号、名称、地址与一次性密钥），Link 在本地保存 Hub 列表与凭证；配对码由任意管理员 Link 生成。
- **Hub 启停**：任何管理员 Link 都能停止 Hub。Hub 停止后网络上无人监听，只能在 Hub 所在机器上启动（桌面端「启动」按钮、终端或系统服务）——这是机器层面的能力，不是 Link 特权；打开客户端不会自动启动 Hub。
- **Link 名称**：默认取设备名，可在 Link 设置里修改，Hub 的 Link 列表按此显示。
- **单 Hub 视图**：Link 一次只呈现当前所选 Hub 的会话、待处理与设置，切换 Hub 整体切换，不混合展示；Link 设置内可切换、新增与移除 Hub。
- **稳连与补齐**：第 1 期仅本机明文 WebSocket（Hub 默认只监听 `127.0.0.1`）；第 2 期端到端加密（Noise 协议）完成后才开放同 Wi-Fi 局域网直连，外出自动切国内自建 WSS 中继。断线时状态栏显示重连进度，重连后按 `since_seq` 自动补齐并提示补齐条数。
- **报错文案归属**：Hub 与连接层只返回错误码（必要时附参数），界面文案全部由前端编写；不认识的错误码显示通用提示并可展开原始说明；连接类错误（未连接、超时等）只体现在横幅与侧栏状态里，不弹提示。
- **Link 本地状态**：未读蓝点、各会话输入草稿/待发图片、左右栏与输入框拖动尺寸均存在 Link 本地，不占 Hub 存储。
- **多端能力一致**：手机 App 与桌面端功能完全对等，含右侧工作区（文件、Git、进程、网页、终端）与 Hub 设置。

### 4.4 官方额度与本机用量（第 3 期，账号与代理能力剥离外置）
- **职责剥离**：账号多切、API 中转与出口代理全部交由本机 CLI 及专业工具（如 ccSwitch、系统代理）管理，MeshAgent 主程序保持核心纯净，全部沿用本机 CLI 登录态（仍始终清理宿主机敏感环境变量）。
- **统一额度探测与用量页**：每家驱动在各自独立的 `quota.rs` 内实现 `SessionDriver::probe_quota()`，集中渲染在「设置 → 用量」页：
  - **Agy**：官方 `agy usage --json`（各模型组 5h / 7d 剩余 % 与重置倒计时）；
  - **Codex**：官方 `codex app-server` `account/rateLimits/read`（5h / 7d 剩余 % 与重置倒计时）；
  - **Claude**：官方 `claude auth status --json`（登录态）+ 对话流原生上报的 `rate_limits` 与 `total_cost_usd` 真实费用；
  - **Cursor**：单文件隔离模块（`cursor/quota.rs`）：先走 `agent about --format json` 拿套餐，再只读读取本机 Cursor IDE `state.vscdb` 查询账期用量，严格 fail-soft 降级，上游改接口只需单点替换。

### 4.5 会话级右侧工作区（与对话内核解耦，第 5 期）
- 按 `session_id` 隔离（同一项目的多会话互不共享工具状态）：
  - **文件**：基于 Symbols 图标库的项目目录树与搜索，支持 Markdown 预览/源码切换、语法高亮源码、JSON 格式化、图片/SVG 预览与灯箱、CSV/TSV 表格预览及行号引用插入；
  - **Git**：只读增强视图，支持本地/远程分支切换与领先/落后计数、未提交改动与 diff、提交搜索、拓扑提交图与逐文件 diff；
  - **进程**：实时扫描当前会话 Agent 与终端派生的真实操作系统进程树（PID / CPU / 内存 / 时长 / 命令），管理员可二次确认结束子进程；
  - **网页**：自动发现或按需拉起宿主机真实 Chrome（持久化登录态），通过 CDP 实况投屏与输入转发让桌面端与手机 App 均可自由浏览登录任意网址，并默认通过 `mesh-server browser-mcp` 挂载外部 `@playwright/mcp` 供 Agent 随时按需共控；
  - **终端**：远程 PTY 交互终端（含移动端快捷按键栏）。

---

## 5. 工程目录结构

```text
MeshAgent/
├── Cargo.toml                              # [1期] Rust Workspace（编译期约束包依赖）
├── crates/
│   ├── protocol/                           # [1期] 零内部依赖；唯一纯数据契约，自动导出 TS 类型
│   │   └── src/
│   │       ├── lib.rs                      # [接口 1] 统一导出全部协议类型
│   │       ├── command.rs                  # Command 与 Reply
│   │       ├── error.rs                    # ErrorCode 与 ErrorPayload（只有错误码与原始说明，文案归前端）
│   │       ├── event.rs                    # EventEnvelope { seq, ts, event }
│   │       ├── model.rs                    # 领域模型（Session/ModelInfo/ProviderInfo/ProviderQuota/Link/Question/Image）
│   │       └── pairing.rs                  # 一次性配对码编解码
│   │
│   ├── transport/                          # [1期] 仅依赖 protocol；Hub 与 Link 共用传输层
│   │   ├── src/
│   │   │   ├── traits.rs                   # [接口 2] Transport / Listener / Channel
│   │   │   ├── lan/                        # [1期] 本机 & 同 Wi-Fi 局域网直连
│   │   │   ├── crypto.rs                   # [2期] Noise 端到端加密
│   │   │   ├── wss/                        # [2期] 远程 WSS 加密中继客户端
│   │   │   └── p2p/                        # [预留] 未来 P2P 打洞扩展
│   │   └── wss-relay/                      # [2期] 自建国内盲转中继单文件服务
│   │
│   ├── providers/                          # [1期] 仅依赖 protocol；四层清晰抽象
│   │   └── src/
│   │       ├── traits.rs                   # [接口 3] SessionDriver（含 probe_quota）
│   │       ├── registry.rs                 # 并发厂商与额度探测注册表
│   │       ├── process.rs                  # OS 子进程探测、敏感环境清理与回收
│   │       ├── stdio/                      # 双向 NDJSON 与 JSON-RPC 2.0 通道
│   │       ├── acp/                        # 标准 ACP 常驻引擎（Cursor / Antigravity 共用）
│   │       ├── cursor/                     # [1期] Cursor CLI（agent acp）+ 隔离 quota.rs
│   │       ├── agy/                        # [1期] Antigravity CLI（agy acp）+ quota.rs
│   │       ├── codex/                      # [1期] Codex CLI（codex app-server --stdio）+ quota.rs
│   │       ├── claude/                     # [1期] Claude Code（双向 stream-json + SDK 控制协议）+ quota.rs
│   │       └── mock/                       # [1期] 确定性模拟驱动
│   │
│   ├── server/                             # [1期] Hub 服务（Mac / Windows / Linux 通用）
│   │   └── src/
│   │       ├── main.rs                     # 入口：参数解析、轮转日志与优雅停机
│   │       ├── lib.rs                      # 模块装配入口
│   │       ├── logging.rs                  # 4MB 轮转文件日志 + stderr 镜像
│   │       ├── storage/                    # [底座] 数据持久化
│   │       │   ├── traits.rs               # [接口 4] Store
│   │       │   └── sqlite.rs               # [1期] SQLite WAL 实现
│   │       ├── workspace/                  # [底座] 本机项目操作（与对话零耦合）
│   │       │   ├── traits.rs               # [接口 5] FileSystem / GitOps
│   │       │   ├── files.rs                # [1期选目录 · 5期浏览与多格式预览]
│   │       │   ├── git.rs                  # [4期 worktree · 5期只读 Git 视图]
│   │       │   ├── proc_tree.rs            # [5期] 会话真实进程树扫描与安全结束
│   │       │   ├── web.rs                  # [5期] 宿主机真实 Chrome 管理与 CDP 实况交互
│   │       │   └── terminal.rs             # [5期] 远程 PTY 交互终端
│   │       ├── sessions/                   # [核心] 统一会话引擎（含 15 分钟休眠与归档回收）
│   │       ├── team/                       # [上层·4期] 子会话编组调度、总控 MCP 桥接、审批路由与看门狗
│   │       └── gateway/                    # [上层·1期] 并发 RPC、配对鉴权、实时踢下线与 seq 推流
│   │
│   ├── connector/                          # [1期] 仅依赖 protocol + transport；Link 共享连接引擎
│   │   └── src/
│   │       ├── traits.rs                   # [接口 6] HubConnector / HubStore
│   │       ├── conn.rs                     # 单条 Hub 连接：局域网优先切中继、强心跳、秒级重连、since_seq 补齐
│   │       └── pool.rs                     # 多 Hub 连接池与配对
│   │
│   └── updater/                            # 零内部依赖；桌面与移动端共用的更新镜像路由、minisign 验签与安全下载引擎
│       └── src/
│           ├── lib.rs                      # 更新配置、镜像候选排序与平台客户端公共入口
│           └── android.rs                  # Android manifest 验签、版本比较与防重入安全下载
│
├── clients/
│   ├── ui/                                 # [1期] 100% 共享 React 界面（桌面与手机共用）
│   │   └── src/
│   │       ├── protocol/generated/         # [自动生成] crates/protocol 导出的 TS 类型
│   │       ├── bridge/interface.ts         # [接口 7] ClientBridge
│   │       ├── styles/                     # reset.css + 唯一 tokens.css
│   │       ├── state/                      # 状态层（含本地未读/草稿/布局偏好）
│   │       ├── components/                 # 纯展示组件（Icon / Button / Overlay / Markdown / ToolCard）
│   │       └── views/                      # 页面组装（侧栏 / 对话 / 输入舱 / 设置 / 弹窗）
│   ├── desktop/                            # [1期] Mac / Windows 原生壳（Hub 列表与凭证保存、启动同机 Hub、通知）
│   └── mobile/                             # [2期] Android / iOS 原生壳（后台保活 + 通知，与桌面全功能一致）
│
├── tests/                                  # [1期] 架构边界守卫（arch/）+ 真实进程 E2E（e2e/）
└── docs/
    ├── DESIGN.md                           # 本设计文档
    └── prototype/                          # 前端交互原型与对齐交接记录
```

---

## 6. 核心抽象接口边界（7 个交接点）

| 序号 | 接口文件 | 核心职责 | 解耦目的 |
| --- | --- | --- | --- |
| 1 | `crates/protocol/src/lib.rs` | `Command → Reply` 与带序号 `EventEnvelope` | 前后端唯一契约源，自动生成 TS 类型 |
| 2 | `crates/transport/src/traits.rs` | `Transport` / `Listener` / `Channel` | `lan` / `wss` / 未来 `p2p` 完全可插拔 |
| 3 | `crates/providers/src/traits.rs` | `SessionDriver`（含 `probe_quota`） | 厂商协议怪癖与额度探测锁死在各自目录内部 |
| 4 | `crates/server/src/storage/traits.rs` | `Store` | 业务层不直接写 SQL 或磁盘路径 |
| 5 | `crates/server/src/workspace/traits.rs` | `FileSystem` / `GitOps` | 本机项目操作与对话内核隔离 |
| 6 | `crates/connector/src/traits.rs` | `HubConnector` / `HubStore` | 连接引擎与平台安全存储解耦 |
| 7 | `clients/ui/src/bridge/interface.ts` | `ClientBridge` | 界面层零原生 API 依赖，全端 100% 共用 |

---

## 7. 前端设计规范（以 `docs/prototype/meshagent.html` 为准）

1. **极简中性风 + 跟随系统主题**：设计变量集中在 `styles/tokens.css`（支持亮/暗模式，默认跟随系统并可手动覆盖），使用局部 CSS Modules，禁止硬编码色值与内联 `style={{}}`。
2. **静谧双栏 + 单顶栏 + 悬浮输入舱**：无双顶栏堆砌；左栏支持项目分组（含「无项目」）、子会话缩进、未读蓝点与运行计时；主区居中最大宽 `780px`，48px 极简顶栏（上下文胶囊 + 溢出菜单），底部一体化悬浮输入舱集成图片附件、模型/推理强度/快速档弹层与权限切换；支持拖动调宽调高并本地记忆。
3. **响应式全端一体**：`< 960px` 列表 / 对话 / 右侧抽屉平滑滑切，`≥ 960px` 多栏自然展开；所有按钮带统一 1.5px 线性内联 SVG 图标。

---

## 8. 分阶段实施路线

- **第 1 阶段：核心底座 + 4 家常驻 Agent + 桌面端完整流程**
  - 完成 7 大冻结接口、SQLite WAL、本机直连与 `since_seq` 补齐、Link 平等配对（首次配对码与二维码）、4 家主力 Agent 常驻驱动、热进程休眠与后台进程观测启停（侧栏指示灯、会话详情 PID/内存/闲置、Hub 全局进程列表）、动态上下文窗口上限持久化、桌面端自动更新（国内镜像加速）以及 `clients/ui`（含无项目会话、模型族/推理强度/Thinking/Fast、Hub 级启用模型管理、原文工具记录、回合页脚、图片发送与提问卡片）。
- **第 2 阶段：远程加密中继 + 移动端原生壳（已完成）**
  - 完成 `Noise_XX_25519_ChaChaPoly_BLAKE2s` 端到端加密与大帧分片（`transport/crypto`）、Hub 静态公钥持久化与公钥钉扎防中间人、默认 `0.0.0.0:39771` 局域网直连与零发包路由探测（`transport/lan/addrs`）、零内部依赖单二进制 WSS 盲转中继（`transport/wss-relay`）及动态中继监听（`transport/wss` + `MeshTransport`）、`connector` 局域网优先与自动中继回退（`ConnectionVia`）及共享 `FileHubStore`、多 Hub 切换与记忆、Link 权限升降级（即时生效与最后管理员保护）、Link 通知开关与轻提示音，以及 `clients/mobile` Tauri v2 移动端原生壳与 `.github/workflows/android.yml` 云端 APK 打包流程。
- **第 3 阶段：会话中途无损换 Agent、统一官方额度与自动压缩策略（已完成）**
  - 完成会话中途切换 Agent（原生续聊、按游标转接、超长历史归档及 Hub 重启恢复）、统一 `SessionDriver::probe_quota()` 与四家独立隔离 `quota.rs`（Agy / Codex / Claude / Cursor 官方额度 + Hub 近 5h / 7d 本地统计与费用采集）、做活「设置 → 用量」主页面、Hub 权威会话统计与上下文变化曲线，以及按厂商解耦的自动压缩策略配置（代理与多账号职责明确剥离交由专业外部工具管理）。
- **第 4 阶段：任意会话按编组调度子会话与通用外部 MCP（已完成）**
  - 完成 `workspace/git` 隔离 worktree（创建、改动摘要、安全合并与归档保分支清理）、`server/team` 并发模板槽位调度（单层子会话、1–8 并发排队、`send_to_child` 原上下文续聊）、`mesh-server mcp-bridge` 全 4 家统一 stdio 总控 MCP（含 Codex 裸键与合规注解修复）、`ask` 模式先路由父会话裁决与 90 秒自动升级、事件唤醒与无输出看门狗、父会话归档级联清理，以及前端子会话编组编辑器与外部 stdio MCP 管理页。
- **第 5 阶段：工作区能力升级、四家提问卡片与部署完善（已完成）**
  - 落地会话级远端交互终端 PTY（`workspace/terminal` + `xterm.js` + 移动端快捷按键栏）、真实操作系统进程树观测与安全结束（`workspace/proc_tree`）、只读增强 Git 视图（本地/远程分支、未提交改动 diff、提交搜索与逐文件 diff，`workspace/git_graph`）、文件图标与多格式预览（Markdown / 语法高亮 / JSON / 图片灯箱 / SVG / CSV，`workspace/files`）、宿主机真实 Chrome 实况浏览与默认按需拉起外部 Playwright MCP 共控（`workspace/web` + `web_browser` + `browser_mcp`）、四家 CLI 统一可点击提问卡片、Hub 服务端日志查看与桌面打开数据目录、单文件 `mesh-wss-relay` Linux 发布与一键部署脚本，以及「设置 → 用量」会话花费与 Token 排行。
