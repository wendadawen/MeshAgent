# MeshAgent 常用命令
# 单一 Cargo Workspace + 单一 npm Workspace，所有编译与打包产物统一输出到根目录 target/。

SHELL := /bin/sh
.DEFAULT_GOAL := help

_SQ := '
_HASH := \#
ROOT_DIR := $(shell ml=$(_SQ)$(subst $(_SQ),$(_SQ)\$(_SQ)$(_SQ),$(value MAKEFILE_LIST))$(_SQ); if [ "$$(printf '%s' "$$ml" | wc -l | tr -d ' ')" != "0" ]; then printf '__MESH_NL_ERR__'; exit 0; fi; if [ ! -e "$$ml" ]; then ml=$$(printf "%s" "$$ml" | sed "s/^ //"); fi; d=$$(dirname -- "$$ml"); cd -- "$$d" && pwd -P)
_TARGET_ASSIGN = $(if $(filter environment%,$(origin CARGO_TARGET_DIR)),t="$$CARGO_TARGET_DIR",t=$(_SQ)$(subst $(_SQ),$(_SQ)\$(_SQ)$(_SQ),$(value CARGO_TARGET_DIR))$(_SQ))
TARGET_DIR := $(shell $(_TARGET_ASSIGN); r=$(_SQ)$(subst $(_SQ),$(_SQ)\$(_SQ)$(_SQ),$(value ROOT_DIR))$(_SQ); if [ "$$(printf '%s' "$$t" | wc -l | tr -d ' ')" != "0" ]; then printf '__MESH_NL_ERR__'; exit 0; fi; if [ -z "$$t" ]; then printf "%s/target" "$$r"; else cur="$$t"; suffix=""; while [ ! -d "$$cur" ]; do b=$$(basename -- "$$cur"); p=$$(dirname -- "$$cur"); if [ "$$p" = "$$cur" ]; then break; fi; suffix="/$$b$$suffix"; cur="$$p"; done; if [ -d "$$cur" ] && base=$$(cd -- "$$cur" 2>/dev/null && pwd -P); then if [ "$$base" = "/" ]; then printf "%s" "$$suffix"; else printf "%s%s" "$$base" "$$suffix"; fi; else printf "%s" "$$t"; fi; fi)
BUNDLE_BIN := $(TARGET_DIR)/bundle-bin/mesh-server

export ROOT_DIR TARGET_DIR BUNDLE_BIN

UNAME_S := $(shell uname -s)
HOST = $(shell rustc --print host-tuple)
VERSION = $(shell awk '/^[[:space:]]*\[workspace\.metadata\.meshagent\][[:space:]]*($(_HASH).*)?$$/{s=1;next} /^[[:space:]]*\[/{s=0;next} (s && /^[[:space:]]*version[[:space:]]*=/) || /^[[:space:]]*workspace\.metadata\.meshagent\.version[[:space:]]*=/{v=$$0;sub(/^[^=]*=[[:space:]]*/,"",v); if(v ~ /^"[^"]*"([[:space:]]*($(_HASH).*)?)?$$/){sub(/^"/,"",v);sub(/".*$$/,"",v);print v;exit} if(v ~ /^\047[^\047]*\047([[:space:]]*($(_HASH).*)?)?$$/){sub(/^\047/,"",v);sub(/\047.*$$/,"",v);print v;exit}}' $(_SQ)$(subst $(_SQ),$(_SQ)\$(_SQ)$(_SQ),$(value ROOT_DIR))$(_SQ)/Cargo.toml)

# 本机若安装了 sccache，则在正式 Release 编译（CARGO_INCREMENTAL=0）时自动复用跨目录/跨清理缓存
SCCACHE := $(shell command -v sccache 2>/dev/null)
RELEASE_WRAPPER := $(if $(strip $(RUSTC_WRAPPER)),$(RUSTC_WRAPPER),$(SCCACHE))
ifneq ($(RELEASE_WRAPPER),)
build release: export RUSTC_WRAPPER := $(RELEASE_WRAPPER)
endif
RELEASE_CARGO_FLAGS ?= --locked
# 本地构建默认走完整 `build`（含 tsc）；CI 发版前已跑过全量类型检查，可传 `UI_BUILD_SCRIPT=bundle` 跳过重复检查
UI_BUILD_SCRIPT ?= build

.PHONY: help install dev build release fmt test test-ui clean

help:
	@echo ""
	@echo "MeshAgent 常用命令："
	@echo ""
	@echo "  make install          首次拉代码后，一键安装全部前端与 Tauri 依赖"
	@echo "  make dev              编译后台并开发模式启动桌面端"
	@echo "  make build            本地打包 macOS 桌面应用 MeshAgent.app（内嵌后台）"
	@echo "  make release          正式发版打包 macOS 安装包与自动更新签名"
	@echo "  make fmt              格式化全部后端与前端代码"
	@echo "  make test-ui          前端格式、类型与行为测试（开发自检）"
	@echo "  make test             完整验收（提交前必跑）"
	@echo "  make clean            清理全部编译缓存"
	@echo ""

install:
	npm --prefix clients ci

dev: export VERSION := $(VERSION)
dev:
	cargo build -p mesh-server
	@set -e; \
		cfg=$$(node -e 'process.stdout.write(JSON.stringify({version: process.env.VERSION}))'); \
		MESHAGENT_APP_VERSION="$$VERSION" npm --prefix clients/desktop run dev -- --config "$$cfg"

REQUIRE_DARWIN = @test "$(UNAME_S)" = "Darwin" || { echo "错误：make $@ 仅支持 macOS（当前系统：$(UNAME_S)）；Linux 可用 cargo build --release -p mesh-server 或 -p mesh-wss-relay" >&2; exit 1; }

ifeq ($(UNAME_S),Darwin)
build release: export APPLE_SIGNING_IDENTITY ?= -
# 与 Tauri 默认 macOS 最低系统版本保持一致，避免 sidecar 与桌面壳因部署目标不同把 ring 等底层依赖重复编译两遍
build release: export MACOSX_DEPLOYMENT_TARGET ?= 10.13
release: export CI ?= true
VERIFY_APP = codesign --verify --deep --strict "$$TARGET_DIR/release/bundle/macos/MeshAgent.app"
endif

build release: export VERSION := $(VERSION)
build release: export HOST := $(HOST)

# 本地打包独立的 macOS .app 应用（并行编译后台与前端，跳过 Tauri 二次构建前端）
build:
	$(REQUIRE_DARWIN)
	@test -n "$$ROOT_DIR" && test "$$ROOT_DIR" != "__MESH_NL_ERR__" && test -n "$$TARGET_DIR" && test "$$TARGET_DIR" != "__MESH_NL_ERR__" && test "$$TARGET_DIR" != "/" || { echo "错误：路径解析失败" >&2; exit 1; }
	@set -e; \
		cargo build --release -p mesh-server & p1=$$!; \
		npm --prefix clients/ui run $(UI_BUILD_SCRIPT) & p2=$$!; \
		s=0; wait $$p1 || s=1; wait $$p2 || s=1; exit $$s
	mkdir -p "$$TARGET_DIR/bundle-bin"
	cp "$$TARGET_DIR/release/mesh-server" "$$BUNDLE_BIN-$$HOST"
	@set -e; \
		cfg=$$(node -e 'process.stdout.write(JSON.stringify({version: process.env.VERSION, build: {beforeBuildCommand: ""}, bundle: {externalBin: [process.env.BUNDLE_BIN]}}))'); \
		npm --prefix clients/desktop run build -- --bundles app --config "$$cfg"
	$(VERIFY_APP)
	@echo "打包完成：$$TARGET_DIR/release/bundle/macos/MeshAgent.app"

# 正式发版打包 macOS 安装包（并行编译后台与前端；设置 TAURI_SIGNING_PRIVATE_KEY 时生成自动更新包与签名）
release:
	$(REQUIRE_DARWIN)
	@test -n "$$ROOT_DIR" && test "$$ROOT_DIR" != "__MESH_NL_ERR__" && test -n "$$TARGET_DIR" && test "$$TARGET_DIR" != "__MESH_NL_ERR__" && test "$$TARGET_DIR" != "/" || { echo "错误：路径解析失败" >&2; exit 1; }
	rm -rf "$$TARGET_DIR/release/bundle"
	@set -e; \
		cargo build --release $(RELEASE_CARGO_FLAGS) -p mesh-server & p1=$$!; \
		npm --prefix clients/ui run $(UI_BUILD_SCRIPT) & p2=$$!; \
		s=0; wait $$p1 || s=1; wait $$p2 || s=1; exit $$s
	mkdir -p "$$TARGET_DIR/bundle-bin"
	cp "$$TARGET_DIR/release/mesh-server" "$$BUNDLE_BIN-$$HOST"
	@set -e; if [ -n "$$TAURI_SIGNING_PRIVATE_KEY" ]; then \
		cfg=$$(node -e 'process.stdout.write(JSON.stringify({version: process.env.VERSION, build: {beforeBuildCommand: ""}, bundle: {createUpdaterArtifacts: true, externalBin: [process.env.BUNDLE_BIN]}}))'); \
		TAURI_SIGNING_PRIVATE_KEY_PASSWORD="$${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-}" npm --prefix clients/desktop run build -- --ci --config "$$cfg" $(if $(RELEASE_CARGO_FLAGS),-- $(RELEASE_CARGO_FLAGS),); \
	else \
		echo "提示：未设置 TAURI_SIGNING_PRIVATE_KEY，本次不生成自动更新签名"; \
		cfg=$$(node -e 'process.stdout.write(JSON.stringify({version: process.env.VERSION, build: {beforeBuildCommand: ""}, bundle: {externalBin: [process.env.BUNDLE_BIN]}}))'); \
		npm --prefix clients/desktop run build -- --config "$$cfg" $(if $(RELEASE_CARGO_FLAGS),-- $(RELEASE_CARGO_FLAGS),); \
	fi
	$(VERIFY_APP)
	@echo "发版产物目录：$$TARGET_DIR/release/bundle/"

fmt:
	cargo fmt --all
	npm --prefix clients/ui run fmt

test-ui:
	npm --prefix clients/ui run fmt:check
	npm --prefix clients/ui run check
	npm --prefix clients/ui test

# 完整验收：快速失败门禁 -> 协议导出校验 -> 前端与全工作区后端两路并行（统一特性集合，避免缓存互相覆盖）
# 前端构建校验输出到 target/ui-dist-check，避免刷新 clients/ui/dist 触发 tauri-build 重编双端原生壳
test:
	node --test tests/arch/*.test.mjs
	node tests/arch/check.mjs
	node --test clients/mobile/scripts/*.test.mjs
	cargo fmt --all -- --check
	npm --prefix clients/ui run fmt:check
	@mkdir -p clients/ui/dist
	cargo test -p mesh-protocol --lib
	git diff --exit-code clients/ui/src/protocol/generated
	@test -z "$$(git status --porcelain clients/ui/src/protocol/generated)" || (echo "错误：clients/ui/src/protocol/generated 存在未提交的新增或未跟踪文件" && exit 1)
	@set -e; \
		(npm --prefix clients/ui run check \
			&& npm --prefix clients/ui test \
			&& npm --prefix clients/ui run bundle -- --outDir "$$TARGET_DIR/ui-dist-check" --emptyOutDir) & p1=$$!; \
		(cargo clippy --workspace --all-targets -- -D warnings \
			&& cargo check --locked -p mesh-wss-relay --all-targets \
			&& cargo check --locked -p mesh-updater --no-default-features \
			&& cargo build --workspace --bin mesh-server \
			&& MESH_E2E_QUICK_DOWNLOAD=0 cargo test --workspace --exclude mesh-protocol --lib --bins --tests) & p2=$$!; \
		s=0; wait $$p1 || s=1; wait $$p2 || s=1; exit $$s

clean:
	@test -n "$$ROOT_DIR" && test "$$ROOT_DIR" != "__MESH_NL_ERR__" && test -n "$$TARGET_DIR" && test "$$TARGET_DIR" != "__MESH_NL_ERR__" && test "$$TARGET_DIR" != "/" || { echo "错误：路径解析失败" >&2; exit 1; }
	rm -rf "$$TARGET_DIR" "$$ROOT_DIR/clients/ui/dist" "$$ROOT_DIR/clients/ui/target"
