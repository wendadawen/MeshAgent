# ==============================================================================
# MeshAgent 一键命令清单（直接输入 make 就能看所有命令说明）
# ==============================================================================
#
# 小白速读：下面命令里出现的 4 个工具分别是干嘛的？
#   - make  ：命令管家，把复杂的命令包装成简短的「make 动词」
#   - cargo ：Rust 语言工具，用来编译、检查、测试「后台」和「桌面端底层」
#   - npm   ：前端工具，用来安装前端依赖包、检查界面代码、启动/打包桌面窗口
#   - node  ：JavaScript 运行工具，用来跑项目里的架构规范检查脚本
#
# 所有编译和打包产物，统一放在本项目根目录的 target/ 文件夹下（见 .cargo/config.toml）。
# ==============================================================================

# 使用系统自带的命令行解释器执行下面的命令
SHELL := /bin/sh

# 直接敲 make（不加参数）时，默认显示帮助菜单
.DEFAULT_GOAL := help

# ------------------------------------------------------------------------------
# 路径设置（平时不需要改）
# ------------------------------------------------------------------------------
# 编译产物根目录：默认就是「本项目/target」（若手动设了 CARGO_TARGET_DIR 则按手动的来）
TARGET_DIR := $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),$(CURDIR)/target)

# 桌面端 Rust 工程的配置文件路径
DESKTOP_CARGO := clients/desktop/src-tauri/Cargo.toml

# 后端协议自动导出到前端类型文件的目标文件夹
PROTOCOL_TS_DIR := $(CURDIR)/clients/ui/src/protocol/generated

# 打包 Mac 应用时，用来临时存放「带系统架构后缀的后台程序」的目录（在 target/ 里）
# 打包工具要求把要内嵌的程序命名成 mesh-server-<芯片架构>（例如 mesh-server-aarch64-apple-darwin）
HOST_TRIPLE = $(shell rustc -vV | awk '/^host:/ {print $$2}')
BUNDLE_BIN_DIR := $(TARGET_DIR)/bundle-bin
BUNDLE_SERVER_BASE := $(BUNDLE_BIN_DIR)/mesh-server
BUNDLE_CONFIG := {"bundle":{"externalBin":["$(BUNDLE_SERVER_BASE)"]}}

# 声明下面这些名字都是「命令名」，而不是磁盘上的文件名
.PHONY: help install dev server ui build-server stage-server build dist check test ci verify sync-protocol clean

# ------------------------------------------------------------------------------
# 1. 帮助与初始化
# ------------------------------------------------------------------------------

help:
	@echo ""
	@echo "MeshAgent 常用命令（所有编译产物统一在 target/ 目录下）："
	@echo ""
	@echo "  日常运行："
	@echo "    make dev            编译最新后台，并启动桌面客户端（开发模式，改界面会自动刷新）"
	@echo "    make build          打包独立的 Mac 应用 MeshAgent.app（已内嵌后台，双击就能用）"
	@echo "    make dist           打包完整发布版（同时生成 .app 和 .dmg 安装镜像，已内嵌后台）"
	@echo "    make server         单独编译并启动后台 Hub 服务（日志直接打印在当前终端）"
	@echo "    make ui             用假数据在浏览器打开界面（纯调界面用，不需要后台）"
	@echo ""
	@echo "  检查与测试："
	@echo "    make check          快速自检（几秒钟：检查代码边界规范 + 检查界面代码有没有写错）"
	@echo "    make test           运行全部自动化测试（后台测试 + 桌面端联动测试）"
	@echo "    make verify         提交前完整验收（包含线上 CI 的全部检查 + 桌面端检查）"
	@echo ""
	@echo "  工具命令："
	@echo "    make install        首次拉下代码后，安装前端和桌面端需要的 npm 依赖包"
	@echo "    make sync-protocol  改完后端协议后，重新生成前端用的类型文件"
	@echo "    make clean          清空所有编译缓存（删掉 target/ 和前端打包产物）"
	@echo ""

# 安装网页界面（clients/ui）和桌面壳子（clients/desktop）需要的第三方依赖包
# --prefix 文件夹：告诉 npm 去指定文件夹里执行，不用先手动 cd 进去
install:
	npm --prefix clients/ui install
	npm --prefix clients/desktop install

# ------------------------------------------------------------------------------
# 2. 日常运行与打包
# ------------------------------------------------------------------------------

# 只编译后台开发版，生成的文件在：target/debug/mesh-server
build-server:
	cargo build -p mesh-server

# 编译并直接在前台运行后台服务（按 Ctrl+C 停止）
server:
	cargo run -p mesh-server

# 先确保后台是最新编译的，再用开发模式打开桌面客户端窗口
# 打开后点界面里的「启动」，桌面端会自动找到同目录下的 target/debug/mesh-server 并拉起
dev: build-server
	npm --prefix clients/desktop run dev

# 启动一个带模拟数据的本地网页，专门用来在浏览器里调界面样式
ui:
	npm --prefix clients/ui run dev:mock

# 内部步骤：编译正式版后台（开启性能优化），并按打包工具的要求放进 target/bundle-bin/
stage-server:
	cargo build --release -p mesh-server
	mkdir -p "$(BUNDLE_BIN_DIR)"
	cp "$(TARGET_DIR)/release/mesh-server" "$(BUNDLE_SERVER_BASE)-$(HOST_TRIPLE)"

# 打包独立的 Mac 应用（只打 .app，速度较快；后台已一起打进包里）
# 产物路径：target/release/bundle/macos/MeshAgent.app
build: stage-server
	npm --prefix clients/desktop run build -- --bundles app --config '$(BUNDLE_CONFIG)'
	@echo ""
	@echo "打包完成：$(TARGET_DIR)/release/bundle/macos/MeshAgent.app"

# 打包完整发布产物（包含 .app 和 .dmg 安装镜像，后台已一起打进包里）
# 产物目录：target/release/bundle/
dist: stage-server
	npm --prefix clients/desktop run build -- --config '$(BUNDLE_CONFIG)'
	@echo ""
	@echo "发布包输出目录：$(TARGET_DIR)/release/bundle/"

# ------------------------------------------------------------------------------
# 3. 检查、测试与协议同步
# ------------------------------------------------------------------------------

# 改完 crates/protocol 里的 Rust 数据结构后运行，自动同步生成前端的 TypeScript 类型文件
sync-protocol:
	TS_RS_EXPORT_DIR="$(PROTOCOL_TS_DIR)" cargo test -p mesh-protocol

# 秒级快速检查：
#   1. node tests/arch/check.mjs ：检查目录结构、文件行数、跨层依赖有没有违规
#   2. npm ... run check         ：检查前端 TypeScript 代码有没有类型错误
check:
	node tests/arch/check.mjs
	npm --prefix clients/ui run check

# 跑全部自动化测试：后台全部模块测试 + 模拟完整对话测试 + 桌面端启停后台集成测试
test: build-server
	cargo test --workspace
	cargo test --manifest-path $(DESKTOP_CARGO)

# GitHub 线上自动化检查（CI）跑的就是这一套无界面检查：
#   1. 架构规范守卫
#   2. 校验前后端协议类型有没有漏同步
#   3. clippy：Rust 的严格代码体检，任何警告都当错误处理
#   4. 全部 Rust 单元测试与模拟端到端测试
#   5. 前端类型检查与正式打包构建
ci:
	node tests/arch/check.mjs
	TS_RS_EXPORT_DIR="$(PROTOCOL_TS_DIR)" cargo test -p mesh-protocol
	git diff --exit-code clients/ui/src/protocol/generated
	cargo clippy --workspace --all-targets -- -D warnings
	cargo test --workspace
	npm --prefix clients/ui run check
	npm --prefix clients/ui run build

# 本机提交前完整验收：先把线上 CI 的全部检查跑通，再把桌面端的体检和联动测试也跑一遍
verify: ci build-server
	cargo clippy --manifest-path $(DESKTOP_CARGO) --all-targets -- -D warnings
	cargo test --manifest-path $(DESKTOP_CARGO)

# ------------------------------------------------------------------------------
# 4. 清理缓存
# ------------------------------------------------------------------------------

# 删掉所有编译产物和缓存，想「从零重新编一次」时执行
clean:
	rm -rf "$(TARGET_DIR)" clients/ui/dist clients/desktop/src-tauri/target
