# MeshAgent 前端对齐交接记录

> 2026-12-05。记录用户在前端原型对齐中拍板的决定，交给负责协议、后端与文档的开发者落地。
>
> 原型 `docs/prototype/meshagent.html` 已按这些决定改完。本文件只记录决定和需要改的地方，**没有改动任何 Rust / UI 代码，也没有改 `docs/DESIGN.md`**。改 `crates/protocol` 或 7 个核心接口文件前，按 `AGENTS.md` §3 先在主分支冻结契约。

---

## 1. 命名

| 名称 | 指什么 |
|---|---|
| **Hub** | 运行 MeshAgent 服务、真正跑 Agent 的机器，可以有多台 |
| **Link** | 用来远程控制 Hub 的手机、平板或另一台电脑，需要配对授权 |
| **Hub 服务** | 运行在 Hub 上的后台进程（即 `crates/server`） |

- 统一范围：界面文案、CLI 输出、系统通知和 `docs/DESIGN.md`。现在混用的说法有「电脑后台」「用户端」「电脑」「主机」「设备」「本机后台」，全部换掉。
- 代码标识符（`server`、`connector`、`HostConnector`、`DeviceInfo` 等）是否跟着改名，由实现方评估，不强制。

---

## 2. 已确认的决定

### 2.1 会话与子会话

1. 任何会话都能拉起子会话，没有「团队模式」，设置里也没有「团队」页。
2. 子会话就是普通会话：界面和普通会话一样，没有「总控」之类的标记。
3. 子会话只有一层，不能再拉起子会话。
4. 侧栏保留「子会话挂在父会话下面」的层级；顶栏不显示「父会话 / 子会话」路径。
5. 独立 worktree 只给子会话用，由总控 MCP 通过 `GitOps` 触发，不做成开关。界面不展示 worktree 的 diff，合并还是丢弃完全由父会话处理。
6. 一个任务一个子会话，任务数不设上限。
7. **子会话编组**是会话属性：新建会话时可配，之后在顶栏「上下文胶囊 → 会话信息 → 编辑」里改。编组是一张表，每行一个配置：
   - **账号**（决定用哪家 Agent）、**模型**（只列该账号套餐可用的）、**推理强度**、**快速档**（模型支持时才有）、**人数**（1–8）。
   - 人数就是这一行同时最多运行的子会话数；整个会话的并发上限是各行人数之和；某一行满了，分给它的任务就排队。
   - 另有一个会话级的「无输出多久唤醒父会话」。
   - 编组为空，表示这个会话不拉起子会话。
   - 子会话卡片和侧栏都显示它来自哪个账号、哪个模型和强度。
8. 审批规则：
   - 全自动：子会话不发审批，也不经过父会话。
   - 需审批：子会话的审批先交给父会话决策；父会话判断为高风险时才上报给人。
   - 上报给人的审批进入全局「待处理」。
   - `DESIGN.md` §4.2 目前只写了「小弟业务疑问先回总控」「敏感场景可显式开审批」，没有这条规则，需要补上。
9. 归档父会话时，子会话一起归档。
10. 不提供删除会话，协议保持只有 `ArchiveSession`。

### 2.2 目录

11. 新建会话可以不选目录，这类会话在侧栏放进「无项目」分组。`CreateSession.cwd` 需要改成可选，目录规则见 4.1。

### 2.3 账号与设置

12. 设置里只管理账号本身：登录、配置目录、代理、防国内直连、额度。
13. 没有「默认账号 / 默认模型 / 默认权限」，新建会话自动沿用上一次选的 Agent、账号、模型和权限。账号本来就存在 Hub 上，建议这份记录也存在 Hub 上。
14. 「防国内直连」保留，按账号单独配置。
15. 「密钥隔离」「清理宿主机环境变量」不做开关，作为始终开启的默认行为。
16. 会话中途切换 Agent / 账号：后期一定会做，先出设计（见 4.2）。当前前端：账号在新建会话时选定，输入舱的模型菜单标题显示当前账号。
17. 额度：每个账号有多条额度条，结构随 Agent 和套餐变化（见 4.3）。

### 2.4 Hub 与 Link

18. Link 权限只有两级：**读写**、**管理**，去掉只读。
19. Hub 上的设置（Hub 服务、Link 授权、网络与代理、Agents 与账号、用量、外部 MCP）只有管理级 Link 能改。原型里读写级 Link 看不到这组设置。
20. Link 一次只显示当前 Hub 的内容：切换 Hub 后，会话列表、待处理和设置整体切换成该 Hub 的，不合并显示。
21. 手机 App 与桌面端功能一致：桌面端能做的，手机都要能做，包括终端、网页标签、文件、提交图、后台进程和 Hub 设置。

### 2.5 输入

22. 斜杠命令只保留通用的 4 个：`/compact`、`/clear`、`/model`、`/help`。各驱动现在就是这样返回的，保持即可。
23. 删除「生成本机终端续聊命令」功能（改动清单见 3.2）。
24. 附件只做图片。四家都能收图片，所以附件按钮不按 Agent 置灰；只有 Codex 能按模型报告是否支持图片，选到不支持图片的模型时置灰。依据：
    - Cursor 与 Antigravity 走 ACP，本机 `initialize` 握手都声明 `image: true`、`audio: false`。
    - Codex 0.172 `app-server` 生成的协议类型里，输入支持 `image` / `localImage`，模型列表带 `inputModalities`。
    - Claude Code 的 `stream-json` 输入格式支持图片内容块（这一家没有在本机实测）。

### 2.6 右侧栏

25. 保留右侧栏的「后台」进程页，`DESIGN.md` §4.5 需要补上。
26. 保留「网页」标签，定位是**显示该会话 Agent 通过外部浏览器 MCP 操作的浏览器**：人可以在旁边看，也可以直接操作；跟着会话走；手机 App 也要能用。浏览器控制仍然走外部 MCP，不进主程序（`AGENTS.md` 第 1 节第 6 条）。具体方案见 4.6。

### 2.7 模型选择

27. 人只选「账号 → 模型 → 推理强度（→ 快速档）」，由驱动映射成各 CLI 的真实参数。本机核实的事实：
    - Cursor：强度编码在模型 ID 里（`grok-4.7-low/medium/high/xhigh`、`gpt-5.3-codex` 与 `gpt-5.3-codex-high`、`claude-opus-5-thinking-high`），部分模型有 `-fast` 变体（来源：`agent models`）。
    - Claude Code：`--effort low|medium|high|xhigh|max`（来源：`claude --help`）。
    - Codex：每个模型声明 `supportedReasoningEfforts` 和默认值，`turn/start` 每轮可传 `effort`（来源：`codex app-server generate-ts`）。
    - Antigravity：原型按模型 ID 编码强度处理（如 `gemini-4-neon-high`），需要实现方用 ACP 会话确认。
28. 可用模型跟着账号套餐走，不同账号能选的模型不同。
29. 会话中途可以改模型、强度、快速档，运行中修改下一轮生效；空闲时修改会在消息流里留一条「模型切换为 …」。会话信息里显示驱动实际下发的参数。
30. 上下文上限按模型算，不按厂商算。

### 2.8 会话里的时间信息

31. 每个回答下面有页脚：完成于多久前（悬停看完整时间）、用时、等你处理了多久（单独列出，不计入用时）、tokens、所用模型，以及复制按钮。打断和出错各有自己的样式，出错的那一轮可以一键「重试」（按上一条用户消息重新发）。
32. 运行中的回答显示实时计时；等审批或等回答时显示「已等待」计时。
33. 用户消息悬停显示发送时间和复制按钮；相隔 30 分钟以上插入日期时间分隔。
34. 侧栏：运行中的会话显示计时，完成但没看过的会话显示蓝点（未读），父会话显示「进行中 / 总数」子会话。

### 2.9 其他交互

35. **提问**（`DESIGN.md` §4.3 的「反问」）：Agent 向人提问时显示提问卡片，可以点选项或自己输入；全局「待处理」同时包含审批和提问。子会话的提问和审批一样，先交父会话。
36. 每个会话各自保留输入草稿和待发图片；图片可以按按钮、粘贴或拖入。
37. 可拖动调整：左侧栏宽度、右侧栏宽度、文件树与文件预览的分界、输入框高度；都记在本 Link 上，双击拖动条还原。
38. 连接断开时顶部显示横幅「正在重连（第 N 次）」，重连后提示补齐了多少条事件（即 `since_seq` 续传）。
39. 本 Link 设置里有「Hub 列表」页：切换、移除、添加 Hub。
40. 用量页增加「会话花费排行」。
41. 未读、草稿、拖动尺寸都存在 Link 本地，不需要 Hub 参与。

---

## 3. 需要落地的改动

### 3.1 `docs/DESIGN.md`

- 全文按第 1 节统一命名（§3「电脑后台」「用户端」，§4.3「多台电脑切换」，§9「一键启停本机后台」「多台电脑池切换」等）。
- §4.1：删掉「生成本机终端续聊命令」。
- §4.2：补上 2.1 的第 3、6、7、8、9 条（「勾选小弟白名单」改为子会话编组）。
- §4.1「日常体验」：补上推理强度（2.7）、回合时间信息（2.8）和提问卡片（2.9 第 35 条）。
- §4.3：Link 两级权限、单 Hub 视图、手机与桌面功能一致。
- §4.4：防国内直连按账号配置；密钥隔离与清理环境变量是默认行为。
- §4.5：补「后台」进程页，以及显示外部浏览器 MCP 画面的「网页」标签。
- §4.1：「后续补齐发图片/附件」改为只做图片。
- §5 目录树：去掉 `sessions/terminal_sync.rs`。

### 3.2 删除终端续聊命令

以 `rg -n "GetResumeCommand|ResumeCommand|resume_command|terminal_sync"` 的结果为准，目前涉及：

- `crates/protocol/src/command.rs`：`Command::GetResumeCommand`、`Reply::ResumeCommand`
- `crates/providers/src/traits.rs`：`SessionDriver::resume_command`，以及 `acp`、`agy`、`cursor`、`claude`、`codex`、`mock` 里的实现和测试
- `crates/server/src/sessions/`：`terminal_sync.rs`，以及 `mod.rs`、`manager.rs`、`records.rs` 里的引用
- `crates/server/src/gateway/`：`router.rs`、`auth.rs`
- `crates/cli/src/`：`main.rs`、`present.rs`
- `clients/ui/src/`：`state/actions.ts`、`bridge/mock.ts`，`protocol/generated/` 重新生成
- `tests/e2e/tests/phase1_loop.rs`

注意只删「生成给人在终端里粘贴的命令」这条链路，不要误删服务重启后按 `external_id` 续聊的逻辑。

### 3.3 `crates/protocol`（先冻结再动）

- `DeviceLevel` 去掉 `Read`。
- `CreateSession.cwd` 改为可选。
- `Session` 增加子会话编组（每行：账号、模型、强度、快速档、人数）和无输出唤醒时间，以及修改它们的指令；子会话记录自己来自编组的哪一行。字段形态见 4.5。
- `Session` 增加 `account_id`、推理强度、快速档；`SetSessionModel` 一并携带强度和快速档。
- `ModelInfo` 增加：上下文上限、支持的强度列表与默认值、是否有快速档、是否收图片；模型列表要能按账号查询（套餐不同，可用模型不同）。
- 回合事件：开始、结束（完成 / 打断 / 出错及原因）、等待人处理的起止、tokens、所用模型。`EventEnvelope` 已有 `ts`，前端据此算「完成于」「用时」。
- 提问：Agent 提问事件与回答指令（对应 Claude Code 的 AskUserQuestion 等），和审批一样能表达「由父会话回答」。
- 审批相关事件要能表达「由父会话决定」还是「由人决定」，前端在子会话里显示「父会话已允许 / 已拒绝」。
- `AccountProfile` 增加按账号的防国内直连字段。
- `SendMessage` 增加图片附件；`ProviderInfo` / `ModelInfo` 能表达「是否支持图片输入」（Codex 按模型，ACP 按 Agent）。
- 额度类型等 4.3 出方案后再加；网页标签相关等 4.6 出方案后再加。

### 3.4 `crates/providers`

- 删除 `resume_command`（见 3.2）。
- `slash_commands` 保持 4 个通用命令。
- `EgressPolicy` 改为按账号取值。
- 图片透传：ACP 用 `image` 内容块（Cursor、Antigravity），Codex 用 `localImage`，Claude Code 用 `stream-json` 的图片内容块。
- 推理强度映射（见 2.7 第 27 条）：Cursor 把「模型族 + 强度 + 快速」拼成模型 ID；Codex 在 `turn/start` 传 `effort`；Claude Code 用 `--effort`；Antigravity 待确认。各驱动对外只暴露「模型族 + 强度列表」，不让界面拼 ID。
- 提问透传：把各 CLI 的提问工具映射成统一的提问事件。

### 3.5 `crates/server`

- `gateway/auth.rs` 的 `min_level`：原来属于 `Read` 的查询类指令降到 `Write`；以后新增的 Hub 设置类指令（账号、代理、外部 MCP、服务）一律要求 `Admin`。
- `team/`（第 4 期）：子会话里不挂载总控 MCP；审批先路由给父会话，高风险再上报给人；归档父会话时一起归档子会话。

### 3.6 `crates/cli`、`tests/e2e`

- `cli/src/args.rs` 去掉 `--level read`，`present.rs` 去掉「只读」。
- e2e 用例里的 `DeviceLevel::Read` 改为 `Write`。

### 3.7 传输与多端

- 手机端要能用终端、网页标签（浏览器画面与操作回传）、文件浏览，`transport` / `connector` 走中继时也要支撑这些流量。

### 3.8 `clients/ui`

- 按原型实现，文案按第 1 节统一。

---

## 4. 仍待设计（提示词）

下面每段都能直接交给 Agent 产出设计方案（只写设计，不改代码）。

### 4.1 会话身份与工作目录

```text
阅读 MeshAgent 仓库的 docs/DESIGN.md、AGENTS.md、docs/prototype/HANDOFF.md、crates/protocol/src/{model,command}.rs、crates/server/src/sessions/、crates/server/src/workspace/traits.rs，为「会话身份与工作目录」出一份设计方案（只写设计，不改代码）。
已确定的前提：新建会话可以不选目录；不提供删除会话；子会话只有一层，父会话有项目目录时子会话用独立 worktree（由总控 MCP 通过 GitOps 创建），合并 / 丢弃由父会话决定；终端和文件跟着会话走，同一项目下的会话不共享。
需要回答：
1. 会话 ID 体系：MeshAgent 的 session_id 与各 CLI 的 external_id（续聊 ID）是什么关系，生命周期分别怎样（创建、续聊、Hub 服务重启恢复、归档）。
2. 无目录会话：工作目录放在哪里（例如 ~/.meshagent/sessions/<id>/），怎么命名，什么时候清理；CreateSession.cwd 改成可选后服务端怎么分配。
3. 子会话目录：worktree 的路径规则、分支命名、合并与清理时机；父会话没有目录时，子会话用什么目录。
4. 会话私有数据：图片附件、终端历史、网页标签、后台进程记录存在哪里，是否都按会话 ID 隔离。
5. 对 protocol 的最小改动清单（字段、Command、Event），以及前端需要展示哪些字段。
要求遵守 AGENTS.md 的极简原则，不新增不必要的抽象，并说明各方案的取舍。
```

### 4.2 会话中途切换 Agent / 账号

现状：`Session` 上没有 `account_id`；各 CLI 的续聊 ID 绑在各自账号的配置目录下，直接切换会导致续聊中断。

```text
阅读 MeshAgent 的 docs/DESIGN.md（§4.1、§4.4）、docs/prototype/HANDOFF.md、crates/protocol/src/model.rs（Session、AccountProfile）、crates/providers/src/traits.rs，设计「同一会话内自由切换 Agent 与账号」（后期功能，先出设计）：
1. 会话与账号如何绑定：Session 是否增加 account_id，一个会话的历史里是否允许出现多个 (provider, account) 段。
2. 切换语义：同厂商换账号、跨厂商换 Agent 时，上下文怎么延续（摘要交接、完整历史重放、新开 external_id），每种做法的成本和风险。
3. 切换时机：运行中能否切；有排队消息、待审批请求时怎么处理。
4. 用量与费用怎么按段归属到各账号。
5. 前端表现：消息流里怎么标记「从这里起换成了 X 账号 / Y Agent」；输入舱的「账号 · 模型」选择器怎么分组。
6. protocol 的最小改动与分期建议（哪些现在预留，哪些后期落地）。
```

### 4.3 额度与用量模型

现状：设计文档的目录树里 `model.rs` 的注释提到了 `Usage`，但代码里还没有这个类型；`Session` 只有 `context_used / context_limit`；`server/sessions/usage.rs` 排在第 5 期。

```text
为 MeshAgent 设计「额度与用量」的数据模型与获取方式。背景：各家 Agent 的额度结构不同，同一家不同套餐也不同。例如 Cursor 有套餐内用量、Cursor 模型、其他模型、按需用量；Codex 有 5 小时窗口和每周额度；Claude Code 有 5 小时会话、每周全部模型、每周 Opus；Antigravity 按每日请求或模型配额。请输出：
1. 一个通用的额度条（QuotaBucket）结构：名称、已用 / 上限、单位（百分比 / 次数 / tokens / 金额）、重置时间、周期、状态等级；AccountUsage 如何由多个额度条组成，并能随套餐动态变化。
2. 每家 Agent 的数据来源（CLI 命令输出、官方接口、本地日志统计）、刷新频率，以及拿不到数据时怎么降级。
3. 需要支持的视角：百分比、消耗速度（预计何时用完）、速率限制、累计 tokens、费用；会话级与账号级的统计口径。
4. 告警规则：额度快用完时如何通知，是否提示切换账号（与「会话中途切换账号」联动）。
5. protocol 的类型定义草案，以及放进第几期。
```

### 4.4 账号级出口防护

现状：`AccountProfile` 已经有 `proxy_url`；`providers/src/traits.rs` 已冻结 `EgressResolver::resolve(proxy_url, EgressPolicy) -> ResolvedProxy { local_http_url, exit_country }`，`EgressPolicy` 只有 `AllowDirect / ProxyOnly`，但没有检测规则，账号上也没有对应字段。

```text
基于 MeshAgent 的 docs/DESIGN.md §4.4、docs/prototype/HANDOFF.md、crates/protocol/src/model.rs 的 AccountProfile、crates/providers/src/traits.rs 里已冻结的 AccountProvider / EgressResolver / EgressPolicy，设计「账号级出口防护」。已确定：防国内直连按账号单独开关；密钥隔离与清理宿主机环境变量是始终开启的默认行为，不做开关。
1. 「防国内直连」的准确定义：检测什么（出口 IP 归属、DNS、代理是否生效），拦在哪一层（provider 拉起子进程之前、代理桥里）。
2. 每个账号的配置项：代理、是否开启防直连、检测失败时的策略（阻止启动 / 仅告警）。
3. 代理桥与密钥隔离的整体流程：真实密钥只放在 Hub 服务里，子进程只拿本地临时凭证。
4. 前端需要展示的状态：当前出口地区、代理延迟、上次检测时间、被拦截的记录。
5. AccountProfile 的字段改动；现有 EgressResolver / EgressPolicy 是否够用，不够的话最小改动是什么。
```

### 4.5 子会话调度

```text
基于 MeshAgent 的 docs/DESIGN.md §4.2、docs/prototype/HANDOFF.md 与 server/team 规划（supervisor、mcp_server、tools），设计子会话调度。
已确定：任何会话都能拉起子会话，没有团队模式；子会话只有一层；一个任务一个子会话，任务数不限。
子会话编组是会话属性，创建时可配、之后可改：一张表，每行是「账号 + 模型 + 推理强度 + 快速档 + 人数」，人数是这一行同时运行的上限，会话总并发是人数之和，某一行满了分给它的任务就排队；另有会话级的无输出唤醒时间；编组为空表示不拉起子会话。
审批规则是全自动不发审批，需审批时先交父会话决策，父会话判断为高风险才上报给人，上报的进入全局待处理；子会话的提问同样先交父会话。归档父会话时子会话一起归档；界面不展示 worktree diff。
需要回答：
1. 父会话怎么选用编组里的哪一行（由父会话在派活时指定，还是服务按空闲度自动分配；原型里按「已分配数 / 人数」最小的一行分）。
2. 子会话的权限档位从哪里来（原型里继承父会话）。
3. 排队放行顺序；编组被修改（删行、改人数）时，运行中和排队中的子会话怎么处理；子会话失败、被打断或无输出超时后怎么处理，父会话怎么被唤醒。
4. 「高风险」的判定：由父会话自行判断后通过「问人」工具上报，还是由规则或 CLI 标记决定；父会话的决策和回答怎么写进子会话的事件流。
5. 归档父会话时，运行中和排队中的子会话怎么停，worktree 怎么处理；恢复归档时是否一起恢复。
6. 总控 MCP 工具（拉起 / 派活 / 查进展 / 打断 / worktree / 问人 / 审批决策）的输入输出草案；工具里怎么暴露编组；子会话里不挂载这套工具。
7. protocol 的最小改动：Session 上的编组字段、修改指令、子会话来自哪一行、审批与提问事件里「由谁决定」的字段。
```

### 4.6 网页标签与外部浏览器 MCP

```text
基于 MeshAgent 的 docs/DESIGN.md（§2 原则 3「重型外围能力走外部 MCP，绝不侵入主程序」、§4.2 外部 MCP、§4.5）、AGENTS.md 第 1 节第 6 条、docs/prototype/HANDOFF.md，设计「右侧栏网页标签显示 Agent 通过外部浏览器 MCP 操作的浏览器」（只写设计，不改代码）。
已确定：网页标签跟着会话走；显示的是该会话的 Agent 通过外部 MCP（如 Playwright MCP、Chrome DevTools MCP）操作的浏览器；人可以在旁边看，也可以直接操作，不额外引入"接管状态"；手机 App 也要能用；浏览器控制不进主程序。
需要回答：
1. 浏览器实例归谁管：由外部 MCP 自己拉起，还是由 Hub 服务拉起浏览器、MCP 通过 CDP 连接；一个会话一个浏览器还是共享；会话归档时怎么回收。
2. 画面怎么到 Link：CDP screencast、WebRTC 还是截图轮询；延迟、带宽，以及走 4G/5G 中继时的表现；Link 上的点击、滚动、输入怎么回传。
3. 人和 Agent 同时操作同一个页面时怎么处理冲突。
4. 怎么保持主程序纯净：哪些放在外部 MCP 或独立进程，Hub 服务里最少需要什么（例如只转发 CDP 端点）。
5. 没有挂浏览器 MCP 的会话，网页标签怎么表现（是否退化为普通页面预览，Hub 上的端口怎么转发给 Link）。
6. protocol 的最小改动与分期建议。
```
