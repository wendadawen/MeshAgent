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

# 桌面端与移动端 Rust 工程配置文件路径
DESKTOP_CARGO := $(ROOT_DIR)/clients/desktop/src-tauri/Cargo.toml
MOBILE_CARGO := $(ROOT_DIR)/clients/mobile/src-tauri/Cargo.toml

# 打包时把后台程序暂存到这里，由打包工具一并塞进桌面应用
BUNDLE_BIN := $(TARGET_DIR)/bundle-bin/mesh-server

# 获取本机系统与芯片架构标识（例如 aarch64-apple-darwin），打包内嵌程序时需要拼在文件名后面
HOST = $(shell rustc --print host-tuple)
UPDATER_ARCH = $(if $(filter aarch64-apple-darwin,$(HOST)),darwin-aarch64,$(if $(filter x86_64-apple-darwin,$(HOST)),darwin-x86_64,$(HOST)))

# 正式发版的更新包下载目录前缀（用于生成 latest.json，可通过环境变量覆盖）
RELEASE_BASE_URL ?= https://github.com/wendadawen/MeshAgent/releases/latest/download/

# 声明以下名字都是命令目标，而不是磁盘上的同名文件
.PHONY: help install dev build release fmt test test-ui test-hub test-sessions clean

# 打印常用命令菜单
help:
	@echo ""
	@echo "MeshAgent 常用命令："
	@echo ""
	@echo "  make install   首次拉代码后，安装前端与桌面端依赖"
	@echo "  make dev       编译后台并开发模式启动桌面端"
	@echo "  make build     本地打包桌面应用 MeshAgent.app（内嵌后台）"
	@echo "  make release   正式发版打包（同时生成 .app 和 .dmg，内嵌后台）"
	@echo "  make fmt       格式化全部后端与前端代码"
	@echo "  make test-ui        前端格式、类型与行为测试（开发自检）"
	@echo "  make test-hub       主机流程快检（纯模拟 Agent、跨片小文件）"
	@echo "  make test-sessions  会话归属、隔离、授权和插话回归（不请求模型）"
	@echo "  make test           完整验收（提交前与 CI 必跑）"
	@echo "  make clean     清理全部编译缓存"
	@echo ""

# 安装前端与桌面端依赖包
# npm 是前端包管理工具；--prefix 指定目标目录，install 安装该目录下的依赖
install:
	npm --prefix clients/ui install
	npm --prefix clients/desktop install

# 先编译最新后台，再以开发模式启动桌面端（改界面会自动刷新）
dev:
# cargo 是 Rust 工具；build 编译开发版，-p 指定只编译 mesh-server 模块
	cargo build -p mesh-server
# 启动桌面端开发窗口
	npm --prefix clients/desktop run dev

# 没有配置开发者证书时也签封整个应用包；临时签名只保证包内完整性，不代表 Apple 公证。
ifeq ($(shell uname -s),Darwin)
build release: export APPLE_SIGNING_IDENTITY ?= -
# 无人值守打包不让 Finder 排列图标，避免等待桌面 AppleEvent 超时。
release: export CI ?= true
VERIFY_APP = codesign --verify --deep --strict "$(TARGET_DIR)/release/bundle/macos/MeshAgent.app"
endif

# 本地打包独立的 .app 应用（内嵌后台）-> target/release/bundle/macos/MeshAgent.app
build:
# --release 开启编译优化，生成正式版 target/release/mesh-server
	cargo build --release -p mesh-server
# 创建暂存目录（-p 表示目录已存在时不报错）
	mkdir -p "$(TARGET_DIR)/bundle-bin"
# 复制正式版后台，并按「mesh-server-芯片架构」命名供打包工具识别
	cp "$(TARGET_DIR)/release/mesh-server" "$(BUNDLE_BIN)-$(HOST)"
# --bundles app 只打 .app；--config 把后台程序一并打进应用里
	npm --prefix clients/desktop run build -- --bundles app --config '{"bundle":{"externalBin":["$(BUNDLE_BIN)"]}}'
	$(VERIFY_APP)
	@echo ""
	@echo "打包完成：$(TARGET_DIR)/release/bundle/macos/MeshAgent.app"

# 正式发版打包（同时生成 .app、.dmg；设置了 TAURI_SIGNING_PRIVATE_KEY 时自动签名并生成 latest.json）
release:
# 编译正式版后台并按架构命名暂存
	cargo build --release -p mesh-server
	mkdir -p "$(TARGET_DIR)/bundle-bin"
	cp "$(TARGET_DIR)/release/mesh-server" "$(BUNDLE_BIN)-$(HOST)"
# 仅认 Tauri 标准环境变量 TAURI_SIGNING_PRIVATE_KEY（可填密钥内容或文件路径）
	@set -e; if [ -n "$$TAURI_SIGNING_PRIVATE_KEY" ]; then \
		TAURI_SIGNING_PRIVATE_KEY_PASSWORD="$${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-}" npm --prefix clients/desktop run build -- --ci --config '{"bundle":{"createUpdaterArtifacts":true,"externalBin":["$(BUNDLE_BIN)"]}}'; \
		node "$(ROOT_DIR)/scripts/make-update-manifest.mjs" "$(RELEASE_BASE_URL)" "$(TARGET_DIR)/release/bundle/latest.json" "$(UPDATER_ARCH)=$(TARGET_DIR)/release/bundle/macos/MeshAgent.app.tar.gz"; \
	else \
		echo "提示：未设置 TAURI_SIGNING_PRIVATE_KEY，本次不生成自动更新签名"; \
		npm --prefix clients/desktop run build -- --config '{"bundle":{"externalBin":["$(BUNDLE_BIN)"]}}'; \
	fi
	$(VERIFY_APP)
	@echo ""
	@echo "发版产物目录：$(TARGET_DIR)/release/bundle/"

# 格式化全部后端（含桌面端与移动端）与前端代码
fmt:
# 格式化工作区内所有 Rust 代码
	cargo fmt --all
# --manifest-path 指定桌面端与移动端的配置文件，单独格式化客户端原生壳代码
	cargo fmt --manifest-path $(DESKTOP_CARGO)
	cargo fmt --manifest-path $(MOBILE_CARGO)
# 用 Prettier 格式化前端代码
	npm --prefix clients/ui run fmt

# 日常改动快速验证，不替代提交前的完整验收。
test-ui:
	npm --prefix clients/ui run fmt:check
	npm --prefix clients/ui run check
	npm --prefix clients/ui test

test-hub:
	MESH_E2E_QUICK_DOWNLOAD=1 cargo test --workspace --test hub

test-sessions:
	node tests/arch/check.mjs
	cargo test -p mesh-execution -p mesh-providers --lib
	cargo test -p mesh-server --lib history
	cargo test --workspace --test sessions

# 运行全部检查、测试与前端构建（本机提交前与云端 CI 都跑这一条）
test:
# 1. 用 node 运行架构边界检查脚本（核对目录依赖、单文件行数等）
	node tests/arch/check.mjs
# 2. --check 只检查后端代码格式是否符合规范，不改文件，不符则报错
	cargo fmt --all -- --check
# 3. 所有测试目标也要通过静态检查。
	cargo clippy --workspace --all-targets -- -D warnings
# 4. 全量测试已包含协议导出，不另外编译和运行一遍协议包。
	MESH_E2E_QUICK_DOWNLOAD=0 cargo test --workspace
# 5. 导出完成后检查类型文件，包含新增、未跟踪和暂存的改动。
	git diff --exit-code clients/ui/src/protocol/generated
	@test -z "$$(git status --porcelain clients/ui/src/protocol/generated)" || (echo "错误：clients/ui/src/protocol/generated 存在未提交的新增或未跟踪文件" && exit 1)
# 6. 检查前端格式、TypeScript 类型、运行时渲染测试，并执行生产构建（桌面端打包检查依赖此构建产物）
	$(MAKE) test-ui
# test-ui 已完成与 build 相同的 tsc --noEmit，不重复执行；独立 npm run build 仍含类型检查。
	npm --prefix clients/ui run bundle
# 7. 编译后台开发版，供桌面端集成测试拉起真实进程
	cargo build -p mesh-server
# 8. 检查桌面端与移动端代码格式与代码质量，并运行桌面端单元测试与真实后台联动测试
	cargo fmt --manifest-path $(DESKTOP_CARGO) -- --check
	cargo clippy --manifest-path $(DESKTOP_CARGO) --all-targets -- -D warnings
	cargo test --manifest-path $(DESKTOP_CARGO)
	cargo fmt --manifest-path $(MOBILE_CARGO) -- --check
	cargo clippy --manifest-path $(MOBILE_CARGO) --all-targets -- -D warnings
	cargo test --manifest-path $(MOBILE_CARGO)
# 9. 运行移动端清单注入脚本单元测试
	node --test clients/mobile/scripts/patch-android-manifest.test.mjs

# 清理全部编译产物与缓存
clean:
# rm -rf 递归强制删除目录
	rm -rf "$(TARGET_DIR)" "$(ROOT_DIR)/clients/ui/dist" "$(ROOT_DIR)/clients/desktop/src-tauri/target" "$(ROOT_DIR)/clients/mobile/src-tauri/target"
