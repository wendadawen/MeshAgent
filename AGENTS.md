# AGENTS.md

**MeshAgent** 开源项目工程与协作规范（适用于所有人类开发者与 AI 代理）。

## 1. 核心原则

1. **第一性原理与极简克制**：每个包、模块与抽象层都必须有明确必要性；拒绝空壳目录、历史兼容补丁与过度设计。
2. **含义统一、职责单一**：命名清晰无歧义，不把不同层次的功能塞进同一个杂物目录。
3. **充分解耦、接口高度抽象**：跨层与跨模块交接**只通过 7 个核心抽象接口文件**（见 `docs/DESIGN.md`），严禁绕过接口直调内部实现。
4. **中文注释优先**：代码注释、设计文档与界面文案统一使用简体中文（简明直白，代码标识符与协议字段保持标准英文）。
5. **追根因、不敷衍**：测试或守卫变红只修根因，严禁放宽阈值、删除测试或打表面补丁。
6. **核心纯净、重外围外置**：浏览器控制等重型外围能力通过标准外部 MCP 挂载，绝不侵入主程序。

## 2. 依赖边界（由 Cargo 编译期与 `tests/arch` 共同强约束）

- **Rust Workspace 单向无环依赖**：
  - `crates/protocol`：零内部依赖，唯一数据契约源，自动导出前端 TypeScript 类型至 `clients/ui/src/protocol/generated/`。
  - `crates/transport`：仅依赖 `protocol`。
  - `crates/providers`：仅依赖 `protocol`。
  - `crates/connector`：仅依赖 `protocol`、`transport`。
  - `crates/server`：依赖 `protocol`、`transport`、`providers`。
    - 内部严格三层单向：`[storage, workspace]`（互不依赖）→ `sessions` → `[team, gateway]`（互不依赖）。
  - `clients/desktop`、`clients/mobile`：仅依赖 `protocol`、`connector`（严禁触碰 `server` 内部实现）。
- **前端 `clients/ui` 四层单向解耦**：
  - `protocol/generated` → `bridge/interface.ts` → `state` → `components` / `views`。
  - `components` 为纯展示组件（仅收 props，禁止引用 `state` 或 `bridge`）。
  - `state` 与 `views` 严禁直接引用 Tauri 或原生 WebSocket。
  - 样式仅允许 `styles/reset.css`、`styles/tokens.css` 与局部 `.module.css`，禁止硬编码颜色、任意像素与内联样式。

## 3. 并行开发契约

1. **先冻契约、再并行派工**：修改 `crates/protocol` 或 7 个核心抽象接口文件必须先在主分支落地冻结。
2. **独立 worktree 严格划界**：并行任务在各自独立 worktree 中开发指定包，严禁修改范围外的包与公共契约。
3. **先审阅再合入**：每个分支合入主分支前必须通过架构守卫、测试验证与架构一致性审阅。

## 4. 标准化三档验证流程（本机与 CI 同源，统一通过 `Makefile` 执行）

所有编译与打包产物由 `.cargo/config.toml` 统一输出至根目录 `target/`（无需手动传 `CARGO_TARGET_DIR`，多 worktree 时仍可按需覆盖）。常用运行与打包命令见 `make help` / `README.md`。

1. **开发自检（秒级）**：
   - `make check`（架构守卫 + 前端类型检查）
   - 改动包单测：`cargo test -p <crate> --lib`
2. **合入与 CI 门禁（每次 Push / PR 必跑）**：
   - CI 无界面门禁：`make ci`（架构守卫 + 协议 TS 同步校验 + Clippy 零警告 + 全量单测/E2E + 前端检查与构建）
   - 本机完整合入门禁：`make verify`（包含 `make ci` + 桌面端 Clippy 与集成测试）
   - 桌面独立打包：`make build`（`.app`，内嵌 `mesh-server`）/ `make dist`（含 `.dmg`），按需或发版时执行。
3. **真机 CLI 冒烟（按需手动运行，不进 CI）**：
   - 本地连接已认证真实 CLI 验证完整对话与续聊，避免 CI 绑定厂商账号与额度。

## 5. 防测试腐败与代码洁癖

- **单测禁起外部重进程**：单元测试仅用内存 SQLite 与本机回环；真实子进程闭环统一收敛在 `tests/e2e`（使用确定性 `mock` 驱动）。
- **禁止固定 `sleep` 同步**：一律使用显式事件/通道等待并加有界超时。
- **控制单文件体量与类型安全**：生产代码文件 Rust ≤ 400 行、TS/TSX ≤ 300 行；严禁生产代码出现 `.unwrap()` / `.expect()` / `panic!()`；严禁 TS 出现 `any` / `@ts-ignore` / `@ts-expect-error`。
- **保持仓库干净**：不提交构建产物（`target/`、`dist/`、`node_modules/`、`*.db*`）；多 worktree 并行开发建议通过 `CARGO_TARGET_DIR` 共享编译缓存。
