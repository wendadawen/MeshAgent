# MeshAgent 常用命令
# 单一 Cargo Workspace + 单一 npm Workspace，所有编译与打包产物统一输出到根目录 target/。

SHELL := /bin/sh
.DEFAULT_GOAL := help

ROOT_DIR := $(abspath $(dir $(lastword $(MAKEFILE_LIST))))
TARGET_DIR := $(if $(CARGO_TARGET_DIR),$(abspath $(CARGO_TARGET_DIR)),$(ROOT_DIR)/target)
BUNDLE_BIN := $(TARGET_DIR)/bundle-bin/mesh-server

UNAME_S := $(shell uname -s)
HOST = $(shell rustc --print host-tuple)
VERSION = $(shell sed -n '/^\[workspace\.metadata\.meshagent\]/,/^\[/{s/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p;}' "$(ROOT_DIR)/Cargo.toml" | head -n 1)
GC_DAYS ?= 7

# 本机若安装了 sccache，则在正式 Release 编译（CARGO_INCREMENTAL=0）时自动复用跨目录/跨清理缓存
SCCACHE := $(shell command -v sccache 2>/dev/null)
RELEASE_WRAPPER := $(if $(RUSTC_WRAPPER),$(RUSTC_WRAPPER),$(SCCACHE))
RELEASE_CARGO_ENV := $(if $(RELEASE_WRAPPER),RUSTC_WRAPPER="$(RELEASE_WRAPPER)",)

.PHONY: help version install dev build release ship fmt test test-ui test-hub test-sessions gc clean

help:
	@echo ""
	@echo "MeshAgent 常用命令："
	@echo ""
	@echo "  make install          首次拉代码后，一键安装全部前端与 Tauri 依赖"
	@echo "  make dev              编译后台并开发模式启动桌面端"
	@echo "  make build            本地打包 macOS 桌面应用 MeshAgent.app（内嵌后台）"
	@echo "  make release          正式发版打包 macOS 安装包与自动更新签名"
	@echo "  make ship             一键发版（全量验收 -> 推 main 触发 release.yml 云端自动打标发版）"
	@echo "  make fmt              格式化全部后端与前端代码"
	@echo "  make test-ui          前端格式、类型与行为测试（开发自检）"
	@echo "  make test-hub         主机流程快检（纯模拟 Agent、跨片小文件）"
	@echo "  make test-sessions    会话归属、隔离、授权和插话回归（不请求模型）"
	@echo "  make test             完整验收（提交前必跑）"
	@echo "  make gc               清理陈旧编译缓存（防止 target/ 膨胀）"
	@echo "  make clean            清理全部编译缓存"
	@echo ""

# 单一版本号读取入口（供本地脚本与 release.yml 复用）
version:
	@printf '%s\n' "$(VERSION)"

install:
	npm --prefix clients ci

dev:
	cargo build -p mesh-server
	MESHAGENT_APP_VERSION="$(VERSION)" npm --prefix clients/desktop run dev -- --config '{"version":"$(VERSION)"}'

REQUIRE_DARWIN = @test "$(UNAME_S)" = "Darwin" || { echo "错误：make $@ 仅支持 macOS（当前系统：$(UNAME_S)）；Linux 可用 cargo build --release -p mesh-server 或 -p mesh-wss-relay" >&2; exit 1; }

ifeq ($(UNAME_S),Darwin)
build release: export APPLE_SIGNING_IDENTITY ?= -
# 与 Tauri 默认 macOS 最低系统版本保持一致，避免 sidecar 与桌面壳因部署目标不同把 ring 等底层依赖重复编译两遍
build release: export MACOSX_DEPLOYMENT_TARGET ?= 10.13
release: export CI ?= true
VERIFY_APP = codesign --verify --deep --strict "$(TARGET_DIR)/release/bundle/macos/MeshAgent.app"
endif

# 本地打包独立的 macOS .app 应用（并行编译后台与前端，跳过 Tauri 二次构建前端）
build:
	$(REQUIRE_DARWIN)
	@set -e; \
		$(RELEASE_CARGO_ENV) cargo build --release -p mesh-server & p1=$$!; \
		npm --prefix clients/ui run build & p2=$$!; \
		s=0; wait $$p1 || s=1; wait $$p2 || s=1; exit $$s
	mkdir -p "$(TARGET_DIR)/bundle-bin"
	cp "$(TARGET_DIR)/release/mesh-server" "$(BUNDLE_BIN)-$(HOST)"
	$(RELEASE_CARGO_ENV) npm --prefix clients/desktop run build -- --bundles app --config '{"version":"$(VERSION)","build":{"beforeBuildCommand":""},"bundle":{"externalBin":["$(BUNDLE_BIN)"]}}'
	$(VERIFY_APP)
	@echo "打包完成：$(TARGET_DIR)/release/bundle/macos/MeshAgent.app"

# 正式发版打包 macOS 安装包（并行编译后台与前端；设置 TAURI_SIGNING_PRIVATE_KEY 时生成自动更新包与签名）
release:
	$(REQUIRE_DARWIN)
	@set -e; \
		$(RELEASE_CARGO_ENV) cargo build --release -p mesh-server & p1=$$!; \
		npm --prefix clients/ui run build & p2=$$!; \
		s=0; wait $$p1 || s=1; wait $$p2 || s=1; exit $$s
	mkdir -p "$(TARGET_DIR)/bundle-bin"
	cp "$(TARGET_DIR)/release/mesh-server" "$(BUNDLE_BIN)-$(HOST)"
	@set -e; if [ -n "$$TAURI_SIGNING_PRIVATE_KEY" ]; then \
		$(RELEASE_CARGO_ENV) TAURI_SIGNING_PRIVATE_KEY_PASSWORD="$${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-}" npm --prefix clients/desktop run build -- --ci --config '{"version":"$(VERSION)","build":{"beforeBuildCommand":""},"bundle":{"createUpdaterArtifacts":true,"externalBin":["$(BUNDLE_BIN)"]}}'; \
	else \
		echo "提示：未设置 TAURI_SIGNING_PRIVATE_KEY，本次不生成自动更新签名"; \
		$(RELEASE_CARGO_ENV) npm --prefix clients/desktop run build -- --config '{"version":"$(VERSION)","build":{"beforeBuildCommand":""},"bundle":{"externalBin":["$(BUNDLE_BIN)"]}}'; \
	fi
	$(VERIFY_APP)
	@echo "发版产物目录：$(TARGET_DIR)/release/bundle/"

# 一键发版：校验 main 分支与工作区干净 -> 全量验收 -> 推 main 并触发 release.yml 云端自动打标发版
ship:
	@set -e; \
		branch="$$(git symbolic-ref --short -q HEAD || true)"; \
		test "$$branch" = "main" || { echo "错误：仅允许在 main 分支执行发版（当前分支：$${branch:-detached HEAD}）" >&2; exit 1; }; \
		test -z "$$(git status --porcelain)" || { echo "错误：工作区有未提交改动，请先提交再发版" >&2; exit 1; }; \
		ver="$(VERSION)"; \
		test -n "$$ver" || { echo "错误：无法从根 Cargo.toml 读取版本号" >&2; exit 1; }; \
		tag="$${TAG:-v$$ver}"; \
		test "$$tag" = "v$$ver" || { echo "错误：TAG=$$tag 与当前版本 v$$ver 不一致" >&2; exit 1; }; \
		command -v gh >/dev/null 2>&1 || { echo "错误：未安装 gh CLI，无法在 main 上下文触发带缓存的云端发版" >&2; exit 1; }; \
		$(MAKE) test; \
		git push origin main; \
		gh workflow run release.yml --ref main; \
		echo "已推送 main 并触发 release.yml（ref=main），云端将自动为 $$tag 打标、打包并发布！"

fmt:
	cargo fmt --all
	npm --prefix clients/ui run fmt

test-ui:
	npm --prefix clients/ui run fmt:check
	npm --prefix clients/ui run check
	npm --prefix clients/ui test

test-hub:
	MESH_E2E_QUICK_DOWNLOAD=1 cargo test -p mesh-e2e --test hub

test-sessions:
	node tests/arch/check.mjs
	cargo test -p mesh-execution -p mesh-providers --lib
	cargo test -p mesh-server --lib history
	cargo test -p mesh-e2e --test sessions

# 完整验收：快速失败门禁 -> 协议导出校验 -> 前端与全工作区后端两路并行（统一特性集合，避免缓存互相覆盖）
# 前端构建校验输出到 target/ui-dist-check，避免刷新 clients/ui/dist 触发 tauri-build 重编双端原生壳
test:
	node tests/arch/check.mjs
	node --test tests/arch/uiImports.test.mjs clients/mobile/scripts/patch-android-manifest.test.mjs
	cargo fmt --all -- --check
	npm --prefix clients/ui run fmt:check
	@mkdir -p clients/ui/dist
	cargo test -p mesh-protocol --lib
	git diff --exit-code clients/ui/src/protocol/generated
	@test -z "$$(git status --porcelain clients/ui/src/protocol/generated)" || (echo "错误：clients/ui/src/protocol/generated 存在未提交的新增或未跟踪文件" && exit 1)
	@set -e; \
		(npm --prefix clients/ui run check \
			&& npm --prefix clients/ui test \
			&& npm --prefix clients/ui run bundle -- --outDir "$(TARGET_DIR)/ui-dist-check" --emptyOutDir) & p1=$$!; \
		(cargo clippy --workspace --all-targets -- -D warnings \
			&& cargo build --workspace --bin mesh-server \
			&& MESH_E2E_QUICK_DOWNLOAD=0 cargo test --workspace --exclude mesh-protocol --lib --bins --tests) & p2=$$!; \
		s=0; wait $$p1 || s=1; wait $$p2 || s=1; exit $$s

# 清理陈旧增量碎片与过期依赖产物，防止本机 target/ 无限膨胀
gc:
	@echo "清理前缓存占用："
	@du -sh "$(TARGET_DIR)" 2>/dev/null || echo "  (无 $(TARGET_DIR))"
	@if [ -d "$(TARGET_DIR)" ]; then \
		rm -rf "$(TARGET_DIR)"/debug/incremental "$(TARGET_DIR)"/release/incremental; \
		for sub in debug/deps debug/build debug/.fingerprint release/deps release/build release/.fingerprint; do \
			if [ -d "$(TARGET_DIR)/$$sub" ]; then \
				find "$(TARGET_DIR)/$$sub" -mindepth 1 -maxdepth 1 -mtime +$(GC_DAYS) -exec rm -rf {} +; \
			fi; \
		done; \
	fi
	@echo "清理后缓存占用（保留 $(GC_DAYS) 天内活跃编译产物）："
	@du -sh "$(TARGET_DIR)" 2>/dev/null || echo "  (无 $(TARGET_DIR))"

clean:
	rm -rf "$(TARGET_DIR)" "$(ROOT_DIR)/clients/ui/dist"
