# MeshAgent 常用命令
# 单一 Cargo Workspace + 单一 npm Workspace，所有编译与打包产物统一输出到根目录 target/。

SHELL := /bin/sh
.DEFAULT_GOAL := help

ROOT_DIR := $(abspath $(dir $(lastword $(MAKEFILE_LIST))))
TARGET_DIR := $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),$(ROOT_DIR)/target)
BUNDLE_BIN := $(TARGET_DIR)/bundle-bin/mesh-server

HOST = $(shell rustc --print host-tuple)
UPDATER_ARCH = $(if $(filter aarch64-apple-darwin,$(HOST)),darwin-aarch64,$(if $(filter x86_64-apple-darwin,$(HOST)),darwin-x86_64,$(HOST)))
RELEASE_BASE_URL ?= https://github.com/wendadawen/MeshAgent/releases/latest/download/
GC_DAYS ?= 7

# 本机若安装了 sccache，则在正式 Release 编译（CARGO_INCREMENTAL=0）时自动复用跨目录/跨清理缓存
SCCACHE := $(shell command -v sccache 2>/dev/null)
RELEASE_WRAPPER := $(if $(RUSTC_WRAPPER),$(RUSTC_WRAPPER),$(SCCACHE))
RELEASE_CARGO_ENV := $(if $(RELEASE_WRAPPER),RUSTC_WRAPPER="$(RELEASE_WRAPPER)",)

CORE_EXCLUDE := --exclude mesh-desktop --exclude mesh-mobile

.PHONY: help install dev build release ship release-verify relay-status relay-upgrade relay-harden fmt test test-ui test-hub test-sessions gc clean

help:
	@echo ""
	@echo "MeshAgent 常用命令："
	@echo ""
	@echo "  make install          首次拉代码后，一键安装全部前端与 Tauri 依赖"
	@echo "  make dev              编译后台并开发模式启动桌面端"
	@echo "  make build            本地打包桌面应用 MeshAgent.app（内嵌后台）"
	@echo "  make release          正式发版打包（UPLOAD=1 时本机签封直传 GitHub Releases）"
	@echo "  make ship             一键发版（验收 -> 打标推送；LOCAL_MAC=1 时本机先传 Mac 包免排队）"
	@echo "  make release-verify   发版验货（校验 Release 产物齐全、链接可达、公钥验签通过）"
	@echo "  make relay-status     一键查看云端中继健康状态、连接数与日志"
	@echo "  make relay-upgrade    安全热更新云端中继（需传 HOST=user@host TAG=vX.Y.Z）"
	@echo "  make relay-harden     给云端中继配置崩溃自启与日志自动清理（需传 HOST=user@host）"
	@echo "  make fmt              格式化全部后端与前端代码"
	@echo "  make test-ui          前端格式、类型与行为测试（开发自检）"
	@echo "  make test-hub         主机流程快检（纯模拟 Agent、跨片小文件）"
	@echo "  make test-sessions    会话归属、隔离、授权和插话回归（不请求模型）"
	@echo "  make test             完整验收（提交前必跑）"
	@echo "  make gc               清理陈旧增量碎片与过期依赖缓存（保留近期热缓存）"
	@echo "  make clean            清理全部编译缓存"
	@echo ""

install:
	npm ci

dev:
	cargo build -p mesh-server
	npm --prefix clients/desktop run dev

ifeq ($(shell uname -s),Darwin)
build release: export APPLE_SIGNING_IDENTITY ?= -
release: export CI ?= true
VERIFY_APP = codesign --verify --deep --strict "$(TARGET_DIR)/release/bundle/macos/MeshAgent.app"
endif

# 本地打包独立的 .app 应用（并行编译后台与前端，跳过 Tauri 二次构建前端）
build:
	@set -e; \
		$(RELEASE_CARGO_ENV) cargo build --release -p mesh-server & p1=$$!; \
		npm --prefix clients/ui run build & p2=$$!; \
		s=0; wait $$p1 || s=1; wait $$p2 || s=1; exit $$s
	mkdir -p "$(TARGET_DIR)/bundle-bin"
	cp "$(TARGET_DIR)/release/mesh-server" "$(BUNDLE_BIN)-$(HOST)"
	$(RELEASE_CARGO_ENV) npm --prefix clients/desktop run build -- --bundles app --config '{"build":{"beforeBuildCommand":""},"bundle":{"externalBin":["$(BUNDLE_BIN)"]}}'
	$(VERIFY_APP)
	@echo "打包完成：$(TARGET_DIR)/release/bundle/macos/MeshAgent.app"

# 正式发版打包（并行编译后台与前端；UPLOAD=1 时直传 GitHub Releases，云端自动跳过 Mac 排队）
release:
	@set -e; \
		if [ "$(UPLOAD)" = "1" ]; then \
			test -n "$$TAURI_SIGNING_PRIVATE_KEY" || { echo "错误：UPLOAD=1 需要设置 TAURI_SIGNING_PRIVATE_KEY" >&2; exit 1; }; \
			gh auth status >/dev/null 2>&1 || { echo "错误：请先执行 gh auth login" >&2; exit 1; }; \
		fi; \
		$(RELEASE_CARGO_ENV) cargo build --release -p mesh-server & p1=$$!; \
		npm --prefix clients/ui run build & p2=$$!; \
		s=0; wait $$p1 || s=1; wait $$p2 || s=1; exit $$s
	mkdir -p "$(TARGET_DIR)/bundle-bin"
	cp "$(TARGET_DIR)/release/mesh-server" "$(BUNDLE_BIN)-$(HOST)"
	@set -e; \
		base_url="$(RELEASE_BASE_URL)"; \
		ver="$$(node -p "require('./clients/desktop/src-tauri/tauri.conf.json').version")"; \
		tag="v$$ver"; \
		if [ "$(UPLOAD)" = "1" ]; then \
			repo="$${GITHUB_REPO:-$$(gh repo view --json nameWithOwner --jq '.nameWithOwner')}"; \
			base_url="https://github.com/$$repo/releases/download/$$tag/"; \
		fi; \
		if [ -n "$$TAURI_SIGNING_PRIVATE_KEY" ]; then \
			$(RELEASE_CARGO_ENV) TAURI_SIGNING_PRIVATE_KEY_PASSWORD="$${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-}" npm --prefix clients/desktop run build -- --ci --config '{"build":{"beforeBuildCommand":""},"bundle":{"createUpdaterArtifacts":true,"externalBin":["$(BUNDLE_BIN)"]}}'; \
			node "$(ROOT_DIR)/scripts/make-update-manifest.mjs" "$$base_url" "$(TARGET_DIR)/release/bundle/latest.json" "$(UPDATER_ARCH)=$(TARGET_DIR)/release/bundle/macos/MeshAgent.app.tar.gz"; \
		else \
			echo "提示：未设置 TAURI_SIGNING_PRIVATE_KEY，本次不生成自动更新签名"; \
			$(RELEASE_CARGO_ENV) npm --prefix clients/desktop run build -- --config '{"build":{"beforeBuildCommand":""},"bundle":{"externalBin":["$(BUNDLE_BIN)"]}}'; \
		fi; \
		$(if $(VERIFY_APP),$(VERIFY_APP);) \
		if [ "$(UPLOAD)" = "1" ]; then \
			test -x "$(TARGET_DIR)/release/bundle/macos/MeshAgent.app/Contents/MacOS/mesh-server"; \
			gh release view "$$tag" --repo "$$repo" >/dev/null 2>&1 || gh release create "$$tag" --repo "$$repo" --title "MeshAgent $$tag" --generate-notes; \
			gh release upload "$$tag" --repo "$$repo" \
				"$(TARGET_DIR)"/release/bundle/dmg/*.dmg \
				"$(TARGET_DIR)/release/bundle/macos/MeshAgent.app.tar.gz" \
				"$(TARGET_DIR)/release/bundle/macos/MeshAgent.app.tar.gz.sig" \
				"$(TARGET_DIR)/release/bundle/latest.json" --clobber; \
			echo "已直传 GitHub Releases $$tag（云端发版将自动跳过 Mac 打包）"; \
		fi
	@echo "发版产物目录：$(TARGET_DIR)/release/bundle/"

# 一键发版：先全量验收并校验工作区干净与版本号一致，可选本机先传 Mac 包，最后打标推送触发全平台发版
ship:
	@set -e; \
		ver="$$(node -p "require('./clients/desktop/src-tauri/tauri.conf.json').version")"; \
		tag="$${TAG:-v$$ver}"; \
		test "$$tag" = "v$$ver" || { echo "错误：TAG=$$tag 与当前版本 v$$ver 不一致" >&2; exit 1; }; \
		test -z "$$(git status --porcelain)" || { echo "错误：工作区有未提交改动，请先提交再发版" >&2; exit 1; }; \
		$(MAKE) test; \
		if [ "$(LOCAL_MAC)" = "1" ]; then UPLOAD=1 $(MAKE) release; fi; \
		git tag -f "$$tag"; \
		git push origin main "$$tag"; \
		echo "已推送 $$tag，云端正在构建并自动验货！"

# 校验指定版本的 GitHub Release 产物完整性、下载可达性与内置公钥验签
release-verify:
	@ver="$$(node -p "require('./clients/desktop/src-tauri/tauri.conf.json').version")"; \
		node "$(ROOT_DIR)/scripts/verify-release.mjs" "$${TAG:-v$$ver}"

# 云端中继统一运维入口（通过 HOST=user@host 或本地环境变量 MESH_RELAY_HOST 传入，绝不硬编码进仓库）
relay-status:
	@bash "$(ROOT_DIR)/scripts/relay-ops.sh" status $(if $(HOST),--host "$(HOST)",)

relay-upgrade:
	@ver="$$(node -p "require('./clients/desktop/src-tauri/tauri.conf.json').version")"; \
		bash "$(ROOT_DIR)/scripts/relay-ops.sh" upgrade $(if $(HOST),--host "$(HOST)",) --tag "$${TAG:-v$$ver}"

relay-harden:
	@bash "$(ROOT_DIR)/scripts/relay-ops.sh" harden $(if $(HOST),--host "$(HOST)",)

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

# 完整验收：快速失败门禁 -> 核心工作区（含协议导出）-> 前端与双端原生壳两路并行
# 前端构建校验输出到 target/ui-dist-check，避免刷新 clients/ui/dist 触发 tauri-build 重编双端原生壳
test:
	node tests/arch/check.mjs
	cargo fmt --all -- --check
	npm --prefix clients/ui run fmt:check
	cargo clippy --workspace $(CORE_EXCLUDE) --all-targets -- -D warnings
	MESH_E2E_QUICK_DOWNLOAD=0 cargo test --workspace $(CORE_EXCLUDE) --lib --bins --tests
	git diff --exit-code clients/ui/src/protocol/generated
	@test -z "$$(git status --porcelain clients/ui/src/protocol/generated)" || (echo "错误：clients/ui/src/protocol/generated 存在未提交的新增或未跟踪文件" && exit 1)
	@mkdir -p clients/ui/dist
	@set -e; \
		(npm --prefix clients/ui run check \
			&& npm --prefix clients/ui test \
			&& npm --prefix clients/ui run bundle -- --outDir "$(TARGET_DIR)/ui-dist-check" --emptyOutDir \
			&& node --test clients/mobile/scripts/patch-android-manifest.test.mjs) & p1=$$!; \
		(cargo build -p mesh-server \
			&& cargo clippy -p mesh-desktop -p mesh-mobile --all-targets -- -D warnings \
			&& cargo test -p mesh-desktop -p mesh-mobile --lib --bins --tests) & p2=$$!; \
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
