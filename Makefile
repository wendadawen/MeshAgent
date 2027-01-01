# MeshAgent 常用命令
# 单一 Cargo Workspace + 单一 npm Workspace，所有编译与打包产物统一输出到根目录 target/。

SHELL := /bin/sh
.DEFAULT_GOAL := help

_SQ := '
_HASH := \#
ROOT_DIR := $(shell ml=$(_SQ)$(subst $(_SQ),$(_SQ)\$(_SQ)$(_SQ),$(value MAKEFILE_LIST))$(_SQ); if [ "$$(printf '%s' "$$ml" | wc -l | tr -d ' ')" != "0" ]; then printf '__MESH_NL_ERR__'; exit 0; fi; if [ ! -e "$$ml" ]; then ml=$$(printf "%s" "$$ml" | sed "s/^ //"); fi; d=$$(dirname -- "$$ml"); cd -- "$$d" && pwd -P)
_TARGET_ASSIGN = $(if $(filter environment%,$(origin CARGO_TARGET_DIR)),t="$$CARGO_TARGET_DIR",t=$(_SQ)$(subst $(_SQ),$(_SQ)\$(_SQ)$(_SQ),$(value CARGO_TARGET_DIR))$(_SQ))
TARGET_DIR := $(shell $(_TARGET_ASSIGN); r=$(_SQ)$(subst $(_SQ),$(_SQ)\$(_SQ)$(_SQ),$(value ROOT_DIR))$(_SQ); if [ "$$(printf '%s' "$$t" | wc -l | tr -d ' ')" != "0" ]; then printf '__MESH_NL_ERR__'; exit 0; fi; if [ -z "$$t" ]; then printf "%s/target" "$$r"; else cur="$$t"; suffix=""; while [ ! -d "$$cur" ]; do b=$$(basename -- "$$cur"); p=$$(dirname -- "$$cur"); if [ "$$p" = "$$cur" ]; then break; fi; suffix="/$$b$$suffix"; cur="$$p"; done; if [ -d "$$cur" ] && base=$$(cd -- "$$cur" 2>/dev/null && pwd -P); then if [ "$$base" = "/" ]; then printf "%s" "$$suffix"; else printf "%s%s" "$$base" "$$suffix"; fi; else printf "%s" "$$t"; fi; fi)
export ROOT_DIR TARGET_DIR

UNAME_S := $(shell uname -s)
HOST = $(shell rustc --print host-tuple)
VERSION = $(shell awk 'BEGIN{r=1} /^[[:space:]]*\[workspace\.metadata\.meshagent\][[:space:]]*($(_HASH).*)?$$/{r=0;s=1;next} /^[[:space:]]*\[/{r=0;s=0;next} (s && /^[[:space:]]*version[[:space:]]*=/) || (r && /^[[:space:]]*workspace\.metadata\.meshagent\.version[[:space:]]*=/){v=$$0;sub(/\r$$/,"",v);sub(/^[^=]*=[[:space:]]*/,"",v); if(v ~ /^"[^"]*"([[:space:]]*($(_HASH).*)?)?$$/){sub(/^"/,"",v);sub(/".*$$/,"",v);print v;exit} if(v ~ /^\047[^\047]*\047([[:space:]]*($(_HASH).*)?)?$$/){sub(/^\047/,"",v);sub(/\047.*$$/,"",v);print v;exit}}' $(_SQ)$(subst $(_SQ),$(_SQ)\$(_SQ)$(_SQ),$(value ROOT_DIR))$(_SQ)/Cargo.toml)

# 本机若安装了 sccache，则在正式 Release 编译（CARGO_INCREMENTAL=0）时自动复用跨目录/跨清理缓存
SCCACHE := $(shell command -v sccache 2>/dev/null)
RELEASE_WRAPPER := $(if $(strip $(RUSTC_WRAPPER)),$(RUSTC_WRAPPER),$(SCCACHE))
ifneq ($(RELEASE_WRAPPER),)
build release: export RUSTC_WRAPPER := $(RELEASE_WRAPPER)
endif
RELEASE_CARGO_FLAGS ?= --locked
# 本地构建默认走完整 `build`（含 tsc）；CI 发版前已跑过全量类型检查，可传 `UI_BUILD_SCRIPT=bundle` 跳过重复检查
UI_BUILD_SCRIPT ?= build

.PHONY: help install dev build release release-mac-upload setup-mac-cert fmt check-fast check-rust test test-ui test-browser clean

help:
	@echo ""
	@echo "MeshAgent 常用命令："
	@echo ""
	@echo "  make install            首次拉代码后，一键安装全部前端与桌面/移动端依赖"
	@echo "  make dev                编译后台并开发模式启动桌面端"
	@echo "  make build              本地打包 macOS 桌面应用 MeshAgent.app（内嵌后台）"
	@echo "  make release            正式发版打包 macOS 安装包与自动更新签名"
	@echo "  make release-mac-upload 按变更决定是否本机打包上传 Mac 包并触发云端秒签（纯前端改版自动跳过）"
	@echo "  make setup-mac-cert     在本机钥匙串创建固定代码签名证书（使升级后权限与白名单保持稳定）"
	@echo "  make fmt                格式化全部后端与前端代码"
	@echo "  make check-fast         本机变更范围快检（~20s，仅回归受影响的包与端）"
	@echo "  make test-ui            前端格式、类型与行为测试（开发自检）"
	@echo "  make test-browser       真实浏览器端到端测试（需安装 Chrome）"
	@echo "  make test               完整验收（提交前必跑）"
	@echo "  make clean              清理全部编译缓存"
	@echo ""

install:
	npm --prefix clients ci

dev: export VERSION := $(VERSION)
dev:
	cargo build -p mesh-server -p mesh-desktop-core
	MESHAGENT_APP_VERSION="$$VERSION" npm --prefix clients/desktop run dev

REQUIRE_DARWIN = @test "$(UNAME_S)" = "Darwin" || { echo "错误：make $@ 仅支持 macOS（当前系统：$(UNAME_S)）；Linux 可用 cargo build --release -p mesh-server 或 -p mesh-wss-relay" >&2; exit 1; }

ifeq ($(UNAME_S),Darwin)
# 与 Tauri 默认 macOS 最低系统版本保持一致，避免 sidecar 与桌面壳因部署目标不同把 ring 等底层依赖重复编译两遍
build release: export MACOSX_DEPLOYMENT_TARGET ?= 10.13
release: export CI ?= true
endif

build release: export VERSION := $(VERSION)
build release: export HOST := $(HOST)

# 本地打包独立的 macOS .app 应用（并行编译后台、纯 Rust 桌面核心与前端，再用 Electron 封装）
build:
	$(REQUIRE_DARWIN)
	@test -n "$$ROOT_DIR" && test "$$ROOT_DIR" != "__MESH_NL_ERR__" && test -n "$$TARGET_DIR" && test "$$TARGET_DIR" != "__MESH_NL_ERR__" && test "$$TARGET_DIR" != "/" || { echo "错误：路径解析失败" >&2; exit 1; }
	@set -e; \
		cargo build --release -p mesh-server -p mesh-desktop-core & p1=$$!; \
		npm --prefix clients/ui run $(UI_BUILD_SCRIPT) & p2=$$!; \
		s=0; wait $$p1 || s=1; wait $$p2 || s=1; exit $$s
	VERSION="$$VERSION" TARGET_DIR="$$TARGET_DIR" npm --prefix clients/desktop run pack:mac
	@echo "打包完成：$$TARGET_DIR/release/bundle/macos/MeshAgent.app"

# 正式发版打包 macOS 安装包（并行编译后台、纯 Rust 桌面核心与前端；设置 TAURI_SIGNING_PRIVATE_KEY 时生成自动更新签名）
release:
	$(REQUIRE_DARWIN)
	@test -n "$$ROOT_DIR" && test "$$ROOT_DIR" != "__MESH_NL_ERR__" && test -n "$$TARGET_DIR" && test "$$TARGET_DIR" != "__MESH_NL_ERR__" && test "$$TARGET_DIR" != "/" || { echo "错误：路径解析失败" >&2; exit 1; }
	rm -rf "$$TARGET_DIR/release/bundle"
	@set -e; \
		cargo build --release $(RELEASE_CARGO_FLAGS) -p mesh-server -p mesh-desktop-core & p1=$$!; \
		npm --prefix clients/ui run $(UI_BUILD_SCRIPT) & p2=$$!; \
		s=0; wait $$p1 || s=1; wait $$p2 || s=1; exit $$s
	VERSION="$$VERSION" TARGET_DIR="$$TARGET_DIR" npm --prefix clients/desktop run pack:mac -- --release
	@echo "发版产物目录：$$TARGET_DIR/release/bundle/"

# 本机 Mac 按需打包并并行上传未签名安装包至 Draft Release，由云端 Linux 秒签补齐 .sig/latest.json；
# 纯前端热更发版（Mac 原生代码未变动且未设 FORCE_MAC=1）直接跳过，推送 main 后约 30 秒由云端自动公开。
release-mac-upload: UI_BUILD_SCRIPT = bundle
release-mac-upload: export VERSION := $(VERSION)
release-mac-upload:
	@set -e; \
		plan=$$(FORCE_MAC="$${FORCE_MAC:-0}" node .github/scripts/plan-release.mjs --local-check-mac); \
		need_mac=$$(printf '%s\n' "$$plan" | node -e 'const d = JSON.parse(require("fs").readFileSync(0,"utf8")); process.stdout.write(String(Boolean(d.need_mac)));'); \
		if [ "$$need_mac" != "true" ]; then \
			echo "本次 v$$VERSION 仅涉及前端热更，无需打包上传 311MB Mac 整包；推送 main 后约 30 秒自动全端生效（如需强制重打请传 FORCE_MAC=1）"; \
			exit 0; \
		fi; \
		$(MAKE) release UI_BUILD_SCRIPT=$(UI_BUILD_SCRIPT); \
		tag="v$$VERSION"; \
		dmg=$$(ls "$$TARGET_DIR/release/bundle/dmg"/MeshAgent_*.dmg 2>/dev/null | head -n 1); \
		tarball="$$TARGET_DIR/release/bundle/macos/MeshAgent.app.tar.gz"; \
		test -s "$$dmg" && test -s "$$tarball" || { echo "错误：未找到本机打包生成的 DMG 或 MeshAgent.app.tar.gz" >&2; exit 1; }; \
		if ! gh release view "$$tag" >/dev/null 2>&1; then \
			gh release create "$$tag" --draft --target "$$(git rev-parse HEAD)" --title "MeshAgent $$tag" --generate-notes \
				|| gh release view "$$tag" >/dev/null 2>&1; \
		elif [ "$$(gh release view "$$tag" --json isDraft --jq .isDraft 2>/dev/null || echo true)" = "false" ]; then \
			echo "Release $$tag 已正式公开，跳过本机覆盖上传以防破坏云端签名"; \
			exit 0; \
		fi; \
		gh release upload "$$tag" "$$tarball" --clobber & p1=$$!; \
		gh release upload "$$tag" "$$dmg" --clobber & p2=$$!; \
		s=0; wait $$p1 || s=1; wait $$p2 || s=1; [ "$$s" -eq 0 ] || exit "$$s"; \
		if [ "$${TRIGGER_RELEASE:-1}" = "1" ]; then \
			gh workflow run release.yml -f mac_mode=sign_only -f force_mac=true; \
		fi; \
		echo "已并行上传本机 Mac 发版包至 v$$VERSION，云端补签流程已接管"

# 在本机 macOS 登录钥匙串中创建并信任固定代码签名证书（仅信任 codeSign 策略）
setup-mac-cert:
	$(REQUIRE_DARWIN)
	node clients/desktop/scripts/setup-mac-cert.mjs

fmt:
	cargo fmt --all
	npm --prefix clients/ui run fmt

check-fast:
	node scripts/check-fast.mjs

test-ui:
	npm --prefix clients/ui run fmt:check
	npm --prefix clients/ui run check
	npm --prefix clients/ui test

# 浏览器验收和完整验收共用构建物，避免触发 tauri-build。
BROWSER_UI = VITE_MESH_BRIDGE= npm --prefix clients/ui run bundle -- --outDir "$$TARGET_DIR/ui-dist-check" --emptyOutDir
BROWSER_BINS = --example browser_hub --bin mesh-desktop-core
BROWSER_TEST = node tests/browser/scenarios.mjs

.PHONY: browser-ui browser-bin
browser-ui:
	$(BROWSER_UI)

browser-bin:
	cargo build --locked -p mesh-e2e -p mesh-desktop-core $(BROWSER_BINS)

test-browser: browser-bin browser-ui
	$(BROWSER_TEST)

RUST_EXCLUDE ?=
# Rust 后端与原生核心统一验收门禁（本地全量包含 mesh-mobile；Linux CI 传 RUST_EXCLUDE="--exclude mesh-mobile" 跳过 Android 壳）
check-rust:
	cargo fmt --all -- --check
	cargo clippy --locked --workspace $(RUST_EXCLUDE) --all-targets -- -D warnings
	cargo check --locked -p mesh-updater --no-default-features
	cargo clippy --locked -p mesh-updater --features android --all-targets -- -D warnings
	cargo build --locked --bin mesh-server
	MESH_E2E_QUICK_DOWNLOAD=0 cargo test --locked --workspace $(RUST_EXCLUDE) --lib --bins --tests
	cargo test --locked -p mesh-updater --features android --lib
	git diff --exit-code clients/ui/src/protocol/generated
	@test -z "$$(git status --porcelain clients/ui/src/protocol/generated)" || (echo "错误：clients/ui/src/protocol/generated 存在未提交的新增或未跟踪文件" && exit 1)

# 完整验收：快速失败门禁 -> 协议导出校验 -> 前端与全工作区后端两路并行（统一特性集合，避免缓存互相覆盖）
# 前端构建校验输出到 target/ui-dist-check，避免刷新 clients/ui/dist 触发 tauri-build 重编双端原生壳
test:
	node --test tests/arch/*.test.mjs
	node tests/arch/check.mjs
	node --test .github/scripts/*.test.mjs
	node --test clients/mobile/scripts/*.test.mjs
	node --test clients/desktop/scripts/*.test.mjs
	cargo fmt --all -- --check
	npm --prefix clients/ui run fmt:check
	@mkdir -p clients/ui/dist
	cargo test --locked -p mesh-protocol --lib
	git diff --exit-code clients/ui/src/protocol/generated
	@test -z "$$(git status --porcelain clients/ui/src/protocol/generated)" || (echo "错误：clients/ui/src/protocol/generated 存在未提交的新增或未跟踪文件" && exit 1)
	@set -e; \
		(npm --prefix clients/desktop run check \
			&& npm --prefix clients/desktop run test:electron \
			&& npm --prefix clients/ui run check \
			&& npm --prefix clients/ui test \
			&& $(BROWSER_UI)) & p1=$$!; \
		(cargo clippy --locked --workspace --all-targets -- -D warnings \
			&& cargo check --locked -p mesh-updater --no-default-features \
			&& cargo clippy --locked -p mesh-updater --features android --all-targets -- -D warnings \
			&& cargo build --locked --workspace --bin mesh-server $(BROWSER_BINS) \
			&& MESH_E2E_QUICK_DOWNLOAD=0 cargo test --locked --workspace --exclude mesh-protocol --lib --bins --tests \
			&& cargo test --locked -p mesh-updater --features android --lib) & p2=$$!; \
		s=0; wait $$p1 || s=1; wait $$p2 || s=1; exit $$s
	$(BROWSER_TEST)

clean:
	@test -n "$$ROOT_DIR" && test "$$ROOT_DIR" != "__MESH_NL_ERR__" && test -n "$$TARGET_DIR" && test "$$TARGET_DIR" != "__MESH_NL_ERR__" && test "$$TARGET_DIR" != "/" || { echo "错误：路径解析失败" >&2; exit 1; }
	rm -rf "$$TARGET_DIR" "$$ROOT_DIR/clients/ui/dist"
