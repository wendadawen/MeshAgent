# MeshAgent 常用命令
# 编译和打包产物统一输出到项目根目录的 target/。

SHELL := /bin/sh
.DEFAULT_GOAL := help

# 项目根目录（按当前 Makefile 文件本身的位置计算）
ROOT_DIR := $(abspath $(dir $(lastword $(MAKEFILE_LIST))))

# 产物输出根目录；如设置了环境变量 CARGO_TARGET_DIR 则以环境变量为准
TARGET_DIR := $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),$(ROOT_DIR)/target)

# 桌面端工程配置文件路径
DESKTOP_CARGO := $(ROOT_DIR)/clients/desktop/src-tauri/Cargo.toml

# 后端协议导出到前端类型文件的目录
PROTOCOL_TS_DIR := $(ROOT_DIR)/clients/ui/src/protocol/generated

# 打包时把后台程序按芯片架构命名后暂存到 target/bundle-bin/，供打包工具一并打进应用
HOST_TRIPLE = $(shell rustc -vV | awk '/^host:/ {print $$2}')
BUNDLE_BIN_DIR := $(TARGET_DIR)/bundle-bin
BUNDLE_SERVER_BASE := $(BUNDLE_BIN_DIR)/mesh-server
BUNDLE_CONFIG := {"bundle":{"externalBin":["$(BUNDLE_SERVER_BASE)"]}}

.PHONY: help install dev server ui build-server stage-server build dist fmt check ci test sync-protocol clean

# 打印日常命令列表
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

# 安装前端界面与桌面端依赖（npm 是前端包管理工具）
install:
	npm --prefix clients/ui install
	npm --prefix clients/desktop install

# 编译后台开发版 -> target/debug/mesh-server
build-server:
	cargo build -p mesh-server

# 编译并前台运行后台服务
server:
	cargo run -p mesh-server

# 编译最新后台后启动桌面端开发模式
dev: build-server
	npm --prefix clients/desktop run dev

# 启动带模拟数据的纯网页界面
ui:
	npm --prefix clients/ui run dev:mock

# 编译正式版后台，并复制到打包工具要求的架构后缀路径
stage-server:
	cargo build --release -p mesh-server
	mkdir -p "$(BUNDLE_BIN_DIR)"
	cp "$(TARGET_DIR)/release/mesh-server" "$(BUNDLE_SERVER_BASE)-$(HOST_TRIPLE)"

# 打包独立的 .app 应用（内嵌后台）-> target/release/bundle/macos/MeshAgent.app
build: stage-server
	npm --prefix clients/desktop run build -- --bundles app --config '$(BUNDLE_CONFIG)'
	@echo ""
	@echo "打包完成：$(TARGET_DIR)/release/bundle/macos/MeshAgent.app"

# 打包 .app 与 .dmg 安装镜像（内嵌后台）-> target/release/bundle/
dist: stage-server
	npm --prefix clients/desktop run build -- --config '$(BUNDLE_CONFIG)'
	@echo ""
	@echo "发布包输出目录：$(TARGET_DIR)/release/bundle/"

# 导出后端协议对应的前端 TypeScript 类型
sync-protocol:
	TS_RS_EXPORT_DIR="$(PROTOCOL_TS_DIR)" cargo test -p mesh-protocol

# 格式化全部后端（含桌面端）与前端代码
fmt:
	cargo fmt --all
	cargo fmt --manifest-path $(DESKTOP_CARGO)
	npm --prefix clients/ui run fmt

# 快速检查：目录边界规则、前后端代码格式、前端类型检查
check:
	node tests/arch/check.mjs
	cargo fmt --all -- --check
	cargo fmt --manifest-path $(DESKTOP_CARGO) -- --check
	npm --prefix clients/ui run fmt:check
	npm --prefix clients/ui run check

# 云端 CI 使用的无界面完整检查（不依赖桌面图形库）
ci:
	node tests/arch/check.mjs
	cargo fmt --all -- --check
	TS_RS_EXPORT_DIR="$(PROTOCOL_TS_DIR)" cargo test -p mesh-protocol
	git diff --exit-code clients/ui/src/protocol/generated
	cargo clippy --workspace --all-targets -- -D warnings
	cargo test --workspace
	npm --prefix clients/ui run fmt:check
	npm --prefix clients/ui run check
	npm --prefix clients/ui run build

# 本机完整测试与验收：云端检查项 + 桌面端格式检查、Clippy 与集成测试
test: ci build-server
	cargo fmt --manifest-path $(DESKTOP_CARGO) -- --check
	cargo clippy --manifest-path $(DESKTOP_CARGO) --all-targets -- -D warnings
	cargo test --manifest-path $(DESKTOP_CARGO)

# 清理编译产物与前端打包目录
clean:
	rm -rf "$(TARGET_DIR)" "$(ROOT_DIR)/clients/ui/dist" "$(ROOT_DIR)/clients/desktop/src-tauri/target"
