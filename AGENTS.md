# AGENTS.md

**MeshAgent** 开源项目工程与协作规范（适用于所有人类开发者与 AI 代理）。

## 1. 核心原则

1. **克制与必要**：每个包、模块与抽象层都必须有明确必要性；拒绝空壳目录、历史兼容补丁与过度设计。
2. **含义统一、职责单一**：命名清晰无歧义，不把不同层次的功能塞进同一个杂物目录。
3. **充分解耦、接口高度抽象**：跨层与跨模块交接**只通过已冻结的显式契约**（见 `docs/DESIGN.md`），严禁绕过接口直调内部实现。
4. **中文注释优先**：代码注释、设计文档与界面文案统一使用简体中文（简明直白，代码标识符与协议字段保持标准英文）。
5. **追根因、不敷衍**：测试或守卫变红只修根因，严禁放宽阈值、删除测试或打表面补丁。
6. **核心纯净、重外围外置**：浏览器控制等重型外围能力通过标准外部 MCP 挂载，绝不侵入主程序。

## 2. 依赖边界

- **Rust Workspace 单向无环依赖**：
  - `crates/protocol`：零内部依赖，唯一数据契约源，自动导出前端 TypeScript 类型至 `clients/ui/src/protocol/generated/`。
  - `crates/transport`：仅依赖 `protocol`。
  - `crates/execution`：仅依赖 `protocol`，统一约束会话 CLI 与托管命令的进程边界。
  - `crates/providers`：仅依赖 `protocol`、`execution`。
  - `crates/connector`：仅依赖 `protocol`、`transport`。
  - `crates/updater`：零内部依赖，桌面端与移动端共用的更新镜像路由、minisign 验签与安全下载引擎。
  - `crates/server`：依赖 `protocol`、`transport`、`providers`、`execution`。
    - 内部严格三层单向：`[storage, workspace]`（互不依赖）→ `sessions` → `[team, gateway]`（互不依赖）。
  - `clients/desktop`、`clients/mobile`：仅依赖 `protocol`、`connector`、`updater`（严禁触碰 `transport` 或 `server` 内部实现）。
- **前端 `clients/ui` 四层单向解耦**：
  - `protocol/generated` → `bridge/interface.ts` → `state` → `components` / `views`。
  - `components` 为纯展示组件（仅收 props，禁止引用 `state` 或 `bridge`）。
  - `state` 与 `views` 严禁直接引用 Tauri 或原生 WebSocket。
  - 样式仅允许 `styles/reset.css`、`styles/tokens.css` 与局部 `.module.css`，禁止硬编码颜色、任意像素与内联样式。

## 3. 并行开发契约

新会话或恢复工作时，先看[任务与验证索引](docs/README.md)和 `node scripts/task.mjs` 列出的剩余工作。以已提交的 `docs/DESIGN.md` 为准，不凭聊天记忆、旧原型或分支名推断产品决策。

1. **先冻契约、再并行派工**：产品决策、`crates/protocol` 或跨模块抽象接口的变化必须先提交到主分支，再从该提交派工。只使用用户授权的协作方式，不自行转派。
2. **独立 worktree 严格划界**：子会话运行 `node scripts/task.mjs <代号>`，核对派工基线、可写范围和验收条件。只改指定范围，缺公共接口或要求冲突时先报告，不自行改契约或扩大范围。
3. **先审阅再合入**：负责合入的会话独立核对实际差异，按派工时的提交号复跑范围、架构和相关行为检查。审查是否符合产品决策、是否引入多余复杂度、是否削弱测试；不以子会话自报通过代替审查。

## 4. 验证流程

所有编译与打包产物由 `.cargo/config.toml` 输出至根目录 `target/`，常用命令见 `make help`。

1. **开发自检**：
   - `make fmt`：格式化全部前后端代码
   - `cargo test -p <crate> --lib`：改动包单测
2. **提交前与 CI 检查**：
   - `make test`：完整验收（规范、格式、协议同步、Clippy、全量单测与 E2E、前端构建、桌面端检查与集成测试；云端 CI 在 Linux 上安装图形依赖后同样直接运行此命令）
   - `make build` / `make release`：本地打包 `.app` / 正式发版打包（含 `.dmg`），按需执行；多平台正式发版打包由推送 `v*` 标签触发
3. **真机冒烟**：
   - 本地连接已认证真实 CLI 验证对话与续聊，不进 CI。

## 5. 测试与代码规范

- **单测禁起外部重进程**：单元测试仅用内存 SQLite 与本机回环；真实子进程测试集中在 `tests/e2e`（使用 `mock` 驱动）。
- **禁止固定 `sleep` 同步**：一律使用显式事件/通道等待并加有界超时。
- **控制单文件体量与类型安全**：格式化后任意代码文件（含测试与样式）总行数 ≤ 600 行；严禁生产代码出现 `.unwrap()` / `.expect()` / `panic!()`；严禁 TS 出现 `any` / `@ts-ignore` / `@ts-expect-error`。
- **保持仓库干净**：不提交构建产物（`target/`、`dist/`、`node_modules/`、`*.db*`）；不同源码或协议版本的 worktree 必须使用独立的 `target/`，避免同名包误复用另一分支的编译结果。
