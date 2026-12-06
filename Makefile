# MeshAgent 常用命令
# 所有编译与打包产物统一输出到项目根目录的 target/。

# 指定执行命令所用的系统命令行程序
SHELL := /bin/sh

# 直接输入 make（不带参数）时，默认执行 help
.DEFAULT_GOAL := help

# 项目根目录：取当前 Makefile 文件所在的绝对路径
ROOT_DIR := $(abspath $(dir $(lastword $(MAKEFILE_LIST))))

# 编译产物目录：优先使用环境变量 CARGO_TARGET_DIR，未设置时用本项目下的 target/
TARGET_DIR := $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),$(ROOT_DIR)/target)

# 桌面端 Rust 工程配置文件路径
DESKTOP_CARGO := $(ROOT_DIR)/clients/desktop/src-tauri/Cargo.toml

# 后端协议导出到前端类型文件的目录
PROTOCOL_TS_DIR := $(ROOT_DIR)/clients/ui/src/protocol/generated

# 打包时把后台程序暂存到这里，由打包工具一并塞进桌面应用
BUNDLE_BIN := $(TARGET_DIR)/bundle-bin/mesh-server

# 获取本机系统与芯片架构标识（例如 aarch64-apple-darwin），打包内嵌程序时需要拼在文件名后面
HOST = $(shell rustc --print host-tuple)

# 声明以下名字都是命令目标，而不是磁盘上的同名文件
.PHONY: help install dev server ui build-server stage-server build dist fmt check ci test sync-protocol clean

# 打印常用命令菜单
help:
	@echo ""
	@echo "MeshAgent 常用命令："
	@echo ""
	@echo "  运行与打包："
	@echo "    make dev            编译后台并启动桌面端开发模式"
	@echo "    make build          打包独立桌面应用 MeshAgent.app（内嵌后台）"
	@echo "    make dist           打包完整发布产物（.app 与 .dmg，内嵌后台）"
	@echo "    make server         编译并在前台运行后台 Hub 服务"
	@echo "    make ui             用模拟数据启动网页界面"
	@echo ""
	@echo "  格式、检查与测试："
	@echo "    make fmt            格式化全部后端与前端代码"
	@echo "    make check          快速检查（目录规范、代码格式、前端类型）"
	@echo "    make test           完整测试与验收（全部检查、前后端测试与前端构建）"
	@echo ""
	@echo "  其他："
	@echo "    make install        安装前端与桌面端依赖"
	@echo "    make sync-protocol  重新生成前端协议类型文件"
	@echo "    make clean          清理编译缓存"
	@echo ""

# 安装前端与桌面端依赖包
# npm 是前端包管理工具；--prefix 指定目标目录，install 安装该目录下的依赖
install:
	npm --prefix clients/ui install
	npm --prefix clients/desktop install

# 编译后台开发版 -> target/debug/mesh-server
# cargo 是 Rust 工具；build 编译程序，-p 指定只编译 mesh-server 模块
build-server:
	cargo build -p mesh-server

# 编译并直接在前台运行后台服务（按 Ctrl+C 停止）
server:
	cargo run -p mesh-server

# 先执行 build-server 编译最新后台，再以开发模式启动桌面端（改界面会自动刷新）
dev: build-server
	npm --prefix clients/desktop run dev

# 启动带模拟数据的纯网页界面（调试界面用，不需要启动后台）
ui:
	npm --prefix clients/ui run dev:mock

# 打包前的准备步骤：编译正式版后台并按打包工具要求的命名放进 target/bundle-bin/
stage-server:
# --release 开启编译优化，生成正式版 target/release/mesh-server
	cargo build --release -p mesh-server
# 创建暂存目录（-p 表示目录已存在时不报错）
	mkdir -p "$(TARGET_DIR)/bundle-bin"
# 复制正式版后台，并按「mesh-server-芯片架构」命名供打包工具识别
	cp "$(TARGET_DIR)/release/mesh-server" "$(BUNDLE_BIN)-$(HOST)"

# 打包独立的 .app 应用（内嵌后台）-> target/release/bundle/macos/MeshAgent.app
build: stage-server
# --bundles app 只打 .app；--config 告诉打包工具把后台程序一并打进应用里
	npm --prefix clients/desktop run build -- --bundles app --config '{"bundle":{"externalBin":["$(BUNDLE_BIN)"]}}'
	@echo ""
	@echo "打包完成：$(TARGET_DIR)/release/bundle/macos/MeshAgent.app"

# 打包完整发布产物（同时生成 .app 和 .dmg，内嵌后台）-> target/release/bundle/
dist: stage-server
# 不传 --bundles，按 tauri.conf.json 生成全部格式的安装包
	npm --prefix clients/desktop run build -- --config '{"bundle":{"externalBin":["$(BUNDLE_BIN)"]}}'
	@echo ""
	@echo "发布包输出目录：$(TARGET_DIR)/release/bundle/"

# 根据后端协议重新导出前端 TypeScript 类型文件
sync-protocol:
# TS_RS_EXPORT_DIR 指定导出目录；运行 mesh-protocol 的测试时会写出全部 .ts 类型文件
	TS_RS_EXPORT_DIR="$(PROTOCOL_TS_DIR)" cargo test -p mesh-protocol

# 格式化全部后端（含桌面端）与前端代码
fmt:
# 格式化工作区内所有 Rust 代码
	cargo fmt --all
# --manifest-path 指定桌面端的配置文件，单独格式化桌面端 Rust 代码
	cargo fmt --manifest-path $(DESKTOP_CARGO)
# 用 Prettier 格式化前端代码
	npm --prefix clients/ui run fmt

# 快速检查（只查规范、格式与类型，不跑测试）
check:
# 用 node 运行架构边界检查脚本（核对目录依赖、单文件行数等）
	node tests/arch/check.mjs
# --check 只检查格式是否符合规范，不改文件，不符则报错
	cargo fmt --all -- --check
	cargo fmt --manifest-path $(DESKTOP_CARGO) -- --check
# 检查前端代码格式
	npm --prefix clients/ui run fmt:check
# 检查前端 TypeScript 类型错误
	npm --prefix clients/ui run check

# 云端 CI 使用的无界面完整检查（不依赖桌面图形环境）
ci:
# 1. 目录边界与代码规范检查
	node tests/arch/check.mjs
# 2. 后端代码格式检查
	cargo fmt --all -- --check
# 3. 导出协议类型，并用 git diff 检查仓库里的前端类型文件是否已同步
	TS_RS_EXPORT_DIR="$(PROTOCOL_TS_DIR)" cargo test -p mesh-protocol
	git diff --exit-code clients/ui/src/protocol/generated
# 4. clippy 静态代码检查；--all-targets 包含测试代码，-D warnings 将所有警告视为错误
	cargo clippy --workspace --all-targets -- -D warnings
# 5. 运行工作区全部单元测试与端到端测试
	cargo test --workspace
# 6. 检查前端格式、类型，并执行生产构建
	npm --prefix clients/ui run fmt:check
	npm --prefix clients/ui run check
	npm --prefix clients/ui run build

# 本机完整测试与验收：先跑完 ci 全部项，再编译后台并验证桌面端
test: ci build-server
# 检查桌面端代码格式
	cargo fmt --manifest-path $(DESKTOP_CARGO) -- --check
# 检查桌面端代码质量（警告视为错误）
	cargo clippy --manifest-path $(DESKTOP_CARGO) --all-targets -- -D warnings
# 运行桌面端单元测试与真实后台联动测试
	cargo test --manifest-path $(DESKTOP_CARGO)

# 清理全部编译产物与缓存
clean:
# rm -rf 递归强制删除目录
	rm -rf "$(TARGET_DIR)" "$(ROOT_DIR)/clients/ui/dist" "$(ROOT_DIR)/clients/desktop/src-tauri/target"
