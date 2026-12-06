# MeshAgent

用统一、稳定的客户端（Link）控制多台机器（Hub）上的编程助手（Cursor / Antigravity / Codex / Claude Code），并支持在任意会话中按编组调度子会话并行协作。

- 架构与分阶段规划：[docs/DESIGN.md](docs/DESIGN.md)
- 工程协作与代码规范：[AGENTS.md](AGENTS.md)

---

## 新手速懂：项目里用到的工具

平时你**只需要在项目根目录敲 `make xxx`**，不用记后面一长串原始命令。如果你想看懂 [Makefile](Makefile) 里的内容，只需要知道这 4 个词：

- **`make`**：命令管家，把下面复杂的命令封装成简短的中文口令（直接敲 `make` 就能看菜单）。
- **`cargo`**：Rust 语言自带的编译和测试工具，负责把「后台服务」和「桌面端底层」编成可运行程序，以及跑测试。
- **`npm`**：前端包管理工具，负责下载界面依赖、检查界面代码、启动和打包桌面窗口。
- **`node`**：运行项目里小脚本的工具（比如用来检查代码目录和依赖规范有没有乱套）。

---

## 常用命令速查

第一次把代码拉到电脑上时，先执行一次 `make install` 安装前端和桌面端依赖。

### 日常运行与打包

| 命令 | 是干嘛的 |
| --- | --- |
| `make` | 打印完整中文命令菜单 |
| `make dev` | **开发模式**：先编译最新后台，再打开桌面窗口（改完界面会自动刷新） |
| `make build` | **打包 Mac 应用**：编好正式版后台并一起塞进 `MeshAgent.app`，双击就能独立用和启停后台 |
| `make dist` | **打完整发布包**：同时生成 `.app` 和 `.dmg` 安装镜像（同样已内嵌后台） |
| `make server` | 只在终端前台运行后台 Hub 服务（方便直接看实时日志） |
| `make ui` | 用模拟假数据在浏览器打开界面（纯调界面样式用，不用起后台） |

### 检查与测试

| 命令 | 是干嘛的 |
| --- | --- |
| `make check` | **几秒快速检查**：检查架构规范 + 检查前端代码有没有报错 |
| `make test` | **跑全部测试**：后台测试 + 模拟完整对话测试 + 桌面端联动测试 |
| `make verify` | **提交前完整验收**：跑完所有代码体检、协议校验、全部测试与前端构建（与线上 CI 同源） |
| `make sync-protocol` | 改完后端协议后，自动同步更新前端要用的类型文件 |
| `make clean` | 清空全部编译缓存（删掉 `target/` 等产物） |

---

## 文件都放在哪里？

所有编译和打包出来的文件，都由 [.cargo/config.toml](.cargo/config.toml) 统一放在本项目根目录的 **`target/`** 下（不再使用 `/tmp`）：

- **后台程序（开发版）**：`target/debug/mesh-server`
- **后台程序（正式版）**：`target/release/mesh-server`
- **打包好的 Mac 应用**：`target/release/bundle/macos/MeshAgent.app`（`make dist` 还会在 `target/release/bundle/dmg/` 生成 `.dmg`）
- **平时运行产生的数据和日志**（聊天记录、配对信息、运行日志）：`~/.meshagent/`（可用环境变量 `MESHAGENT_HOME` 改到别处）
