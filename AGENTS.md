# AGENTS.md

**MeshAgent** 工程与代码规范（适用于人类开发者与 AI 编程助手）。

## 1. 核心原则

1. **克制与做减法**：每个包、模块、抽象与字段都必须有不可替代的理由；能省就省、能删就删，拒绝空壳目录与过度设计。
2. **不留历史兼容**：不保留旧版兼容壳、过渡分支、废弃字段或兜底补丁；删改一步到位、连根清净，宁可同步重构也不在旧包袱上叠补丁。
3. **单一真源**：协议、版本、配置、错误码、样式令牌等同一份事实只维护一处，避免改一处要手动同步多处。
4. **职责单一、单向解耦**：模块与层级各司其职，跨层只通过显式公共接口与 `crates/protocol` 契约交互，严禁循环依赖与越界直调；核心保持纯净，重外围能力通过外部 MCP 外置。
5. **全局统一**：术语全链路统一（`hub` 后台主机、`link` 控制端、`conn` 单条连接）；桌面端与移动端共用同一套前端、视觉与组件体系；注释与界面文案统一用简洁直白的简体中文（标识符与协议字段保持标准英文）。
6. **真能力优先**：依托底层真实能力，不用提示词或假 UI 掩盖缺失；界面与表达保持克制，零冗余废话。
7. **追根因、先合并再修**：失败只修根因，不放宽断言、不打表面补丁；同一问题出现在多处，先合并成一份实现再修一次。行为没了，对应测试一起删；同一行为只留一处测试。
8. **只防真实威胁**：要防的是未配对的人、中继服务器、被篡改的更新包、网页内容越界到主界面、会话之间串网页；已配对设备、本机用户与本机 Agent 可信。写不出产品里真实走到它的路径，就不加防御、兜底或守卫。
9. **小步收敛与仓库洁癖**：一次 commit 只做好一个独立小功能；不提交构建产物、垃圾文档或任何个人路径/密钥/隐私信息。
10. **面向开源**：按公开开源项目标准打磨代码、文档、构建与默认行为——不夹带未公开/内部代号、作者个人环境假设或未经明确配置的第三方外联，让陌生开发者开箱能看懂、能编译、能信任、能参与。

## 2. 依赖边界

以下边界由 `node tests/arch/check.mjs` 自动校验：

- **Rust Workspace 单向无环依赖**：
  - `crates/protocol`：零内部依赖，唯一数据契约源，自动导出前端 TypeScript 类型至 `clients/ui/src/protocol/generated/`。
  - `crates/transport`：零内部依赖；子包 `crates/transport/wss-relay` 仅依赖 `transport`。
  - `crates/execution`：零内部依赖，负责 PATH 补全与子进程树回收。
  - `crates/providers`：仅依赖 `protocol`、`execution`。
  - `crates/connector`：仅依赖 `protocol`、`transport`。
  - `crates/updater`：零内部依赖，桌面端与移动端共用的更新镜像路由、minisign 验签与安全下载引擎。
  - `crates/server`：依赖 `protocol`、`transport`、`providers`、`execution`。
    - 内部严格三层单向：`[storage, workspace]`（互不依赖）→ `sessions` → `[team, gateway]`（互不依赖）。
  - `clients/desktop`、`clients/mobile`：仅依赖 `protocol`、`connector`、`updater`（严禁触碰 `transport` 或 `server` 内部实现）。
- **前端 `clients/ui` 分层单向解耦**：
  - `protocol`（经 `protocol/index.ts` 统一导出 `generated/`）→ `lib`（零状态纯工具）→ `bridge/interface.ts` → `state`（内部无环）→ `components`（纯展示，禁引 `state`/`bridge`/`views`）/ `views`（禁运行时直引 `bridge` 或底层 `invoke`）。
  - 除 `bridge/` 外严禁直接引用 Electron/Tauri、原生 WebSocket 或原生全局钩子。
  - 样式仅允许 `styles/reset.css`、`styles/tokens.css` 与局部 `.module.css`，禁止硬编码颜色、字号 px 与内联样式，`:hover` 与自定义滚动条必须包在 `@media (hover: hover)` 内。

## 3. 验证流程

所有编译与打包产物由根工作区统一输出至根目录 `target/`，常用命令见 `make help`。

1. **开发自检**：
   - `make fmt`：格式化全部前后端代码
   - `cargo test -p <crate> --lib` / `make test-ui`：按包或前端定向回归
2. **提交前与 CI 检查**：
   - `make test`：完整验收（架构守卫、格式、协议同步、Clippy、全量单测与 E2E、前端构建、桌面端与移动端检查）
   - `make build` / `make release`：本地打包 `.app` / 正式发版打包（含 `.dmg`）

## 4. 测试与代码规范

- **按职责分文件**：一件事尽量在一个文件里看完，不为行数硬拆，也不设行数上限。
- **单测禁起外部重进程**：单元测试仅用内存 SQLite 与本机回环；真实子进程测试集中在 `tests/e2e`（使用 `mock` 驱动）。
- **禁止固定 `sleep` 同步**：一律使用显式事件/通道等待并加有界超时。
- **类型安全**：严禁生产 Rust 代码出现 `.unwrap()` / `.expect()` / `panic!()` / `todo!()` / `unimplemented!()` / `unsafe` / `#[allow(warnings | clippy::...)]`；严禁 TS 出现 `any` / `@ts-ignore` / `@ts-expect-error` / `@ts-nocheck`。
- **保持仓库干净与小步提交**：一次 commit 聚焦一个独立小功能；不提交构建产物（`target/`、`dist/`、`node_modules/`、`*.db*`）、过程垃圾文档或个人隐私；不同分支的 worktree 使用独立 `target/`。
