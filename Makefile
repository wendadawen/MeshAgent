# MeshAgent 常用命令
# 所有编译与打包产物统一输出到项目根目录的 target/。

SHELL := /bin/sh
.DEFAULT_GOAL := help

ROOT_DIR := $(abspath $(dir $(lastword $(MAKEFILE_LIST))))
TARGET_DIR := $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),$(ROOT_DIR)/target)
# 桌面端原生壳产物目录：默认与 TARGET_DIR 共用；云端 CI/Release 可传独立目录避免缓存互踩
DESKTOP_TARGET_DIR ?= $(TARGET_DIR)

DESKTOP_CARGO := $(ROOT_DIR)/clients/desktop/src-tauri/Cargo.toml
MOBILE_CARGO := $(ROOT_DIR)/clients/mobile/src-tauri/Cargo.toml
BUNDLE_BIN := $(TARGET_DIR)/bundle-bin/mesh-server

HOST = $(shell rustc --print host-tuple)
UPDATER_ARCH = $(if $(filter aarch64-apple-darwin,$(HOST)),darwin-aarch64,$(if $(filter x86_64-apple-darwin,$(HOST)),darwin-x86_64,$(HOST)))
RELEASE_BASE_URL ?= https://github.com/wendadawen/MeshAgent/releases/latest/download/
GC_DAYS ?= 7

.PHONY: help install dev build release fmt test test-ui test-hub test-sessions gc clean

help:
	@echo ""
	@echo "MeshAgent 常用命令："
	@echo ""
	@echo "  make install          首次拉代码后，安装前端与桌面端依赖"
	@echo "  make dev              编译后台并开发模式启动桌面端"
	@echo "  make build            本地打包桌面应用 MeshAgent.app（内嵌后台）"
	@echo "  make release          正式发版打包（UPLOAD=1 时本机签封直传 GitHub Releases）"
	@echo "  make fmt              格式化全部后端与前端代码"
	@echo "  make test-ui          前端格式、类型与行为测试（开发自检）"
	@echo "  make test-hub         主机流程快检（纯模拟 Agent、跨片小文件）"
	@echo "  make test-sessions    会话归属、隔离、授权和插话回归（不请求模型）"
	@echo "  make test             完整验收（提交前必跑）"
	@echo "  make gc               清理陈旧增量碎片与过期依赖缓存（保留近期热缓存）"
	@echo "  make clean            清理全部编译缓存"
	@echo ""

install:
	npm --prefix clients/ui install
	npm --prefix clients/desktop install

dev:
	cargo build -p mesh-server
	npm --prefix clients/desktop run dev

ifeq ($(shell uname -s),Darwin)
build release: export APPLE_SIGNING_IDENTITY ?= -
release: export CI ?= true
VERIFY_APP = codesign --verify --deep --strict "$(DESKTOP_TARGET_DIR)/release/bundle/macos/MeshAgent.app"
endif

# 本地打包独立的 .app 应用（并行编译后台与前端，跳过 Tauri 二次构建前端）
build:
	@set -e; \
		cargo build --release -p mesh-server & p1=$$!; \
		npm --prefix clients/ui run build & p2=$$!; \
		s=0; wait $$p1 || s=1; wait $$p2 || s=1; exit $$s
	mkdir -p "$(TARGET_DIR)/bundle-bin"
	cp "$(TARGET_DIR)/release/mesh-server" "$(BUNDLE_BIN)-$(HOST)"
	CARGO_TARGET_DIR="$(DESKTOP_TARGET_DIR)" npm --prefix clients/desktop run build -- --bundles app --config '{"build":{"beforeBuildCommand":""},"bundle":{"externalBin":["$(BUNDLE_BIN)"]}}'
	$(VERIFY_APP)
	@echo "打包完成：$(DESKTOP_TARGET_DIR)/release/bundle/macos/MeshAgent.app"

# 正式发版打包（并行编译后台与前端；UPLOAD=1 时直接上传到 GitHub Releases，云端自动跳过 Mac 排队）
release:
	@set -e; \
		if [ "$(UPLOAD)" = "1" ]; then \
			test -n "$$TAURI_SIGNING_PRIVATE_KEY" || { echo "错误：UPLOAD=1 需要设置 TAURI_SIGNING_PRIVATE_KEY" >&2; exit 1; }; \
			gh auth status >/dev/null 2>&1 || { echo "错误：请先执行 gh auth login" >&2; exit 1; }; \
		fi; \
		cargo build --release -p mesh-server & p1=$$!; \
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
			CARGO_TARGET_DIR="$(DESKTOP_TARGET_DIR)" TAURI_SIGNING_PRIVATE_KEY_PASSWORD="$${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-}" npm --prefix clients/desktop run build -- --ci --config '{"build":{"beforeBuildCommand":""},"bundle":{"createUpdaterArtifacts":true,"externalBin":["$(BUNDLE_BIN)"]}}'; \
			node "$(ROOT_DIR)/scripts/make-update-manifest.mjs" "$$base_url" "$(DESKTOP_TARGET_DIR)/release/bundle/latest.json" "$(UPDATER_ARCH)=$(DESKTOP_TARGET_DIR)/release/bundle/macos/MeshAgent.app.tar.gz"; \
		else \
			echo "提示：未设置 TAURI_SIGNING_PRIVATE_KEY，本次不生成自动更新签名"; \
			CARGO_TARGET_DIR="$(DESKTOP_TARGET_DIR)" npm --prefix clients/desktop run build -- --config '{"build":{"beforeBuildCommand":""},"bundle":{"externalBin":["$(BUNDLE_BIN)"]}}'; \
		fi; \
		$(if $(VERIFY_APP),$(VERIFY_APP);) \
		if [ "$(UPLOAD)" = "1" ]; then \
			test -x "$(DESKTOP_TARGET_DIR)/release/bundle/macos/MeshAgent.app/Contents/MacOS/mesh-server"; \
			gh release view "$$tag" --repo "$$repo" >/dev/null 2>&1 || gh release create "$$tag" --repo "$$repo" --title "MeshAgent $$tag" --generate-notes; \
			gh release upload "$$tag" --repo "$$repo" \
				"$(DESKTOP_TARGET_DIR)"/release/bundle/dmg/*.dmg \
				"$(DESKTOP_TARGET_DIR)/release/bundle/macos/MeshAgent.app.tar.gz" \
				"$(DESKTOP_TARGET_DIR)/release/bundle/macos/MeshAgent.app.tar.gz.sig" \
				"$(DESKTOP_TARGET_DIR)/release/bundle/latest.json" --clobber; \
			echo "已直传 GitHub Releases $$tag（云端发版将自动跳过 Mac 打包）"; \
		fi
	@echo "发版产物目录：$(DESKTOP_TARGET_DIR)/release/bundle/"

fmt:
	cargo fmt --all
	cargo fmt --manifest-path $(DESKTOP_CARGO)
	cargo fmt --manifest-path $(MOBILE_CARGO)
	npm --prefix clients/ui run fmt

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

# 完整验收：快速失败门禁 -> 工作区测试（含协议导出）-> 前端与双端原生壳两路并行
# 关键提速：前端构建校验输出到 target/ui-dist-check，避免刷新 clients/ui/dist 触发 tauri-build 白重编双端原生壳
test:
	node tests/arch/check.mjs
	cargo fmt --all -- --check
	cargo fmt --manifest-path $(DESKTOP_CARGO) -- --check
	cargo fmt --manifest-path $(MOBILE_CARGO) -- --check
	npm --prefix clients/ui run fmt:check
	cargo clippy --workspace --all-targets -- -D warnings
	MESH_E2E_QUICK_DOWNLOAD=0 cargo test --workspace --lib --bins --tests
	git diff --exit-code clients/ui/src/protocol/generated
	@test -z "$$(git status --porcelain clients/ui/src/protocol/generated)" || (echo "错误：clients/ui/src/protocol/generated 存在未提交的新增或未跟踪文件" && exit 1)
	@mkdir -p clients/ui/dist
	@set -e; \
		(npm --prefix clients/ui run check \
			&& npm --prefix clients/ui test \
			&& npm --prefix clients/ui run bundle -- --outDir "$(TARGET_DIR)/ui-dist-check" --emptyOutDir \
			&& node --test clients/mobile/scripts/patch-android-manifest.test.mjs) & p1=$$!; \
		(cargo build -p mesh-server \
			&& cargo clippy --manifest-path $(DESKTOP_CARGO) --all-targets -- -D warnings \
			&& cargo test --manifest-path $(DESKTOP_CARGO) --lib --bins --tests \
			&& cargo clippy --manifest-path $(MOBILE_CARGO) --all-targets -- -D warnings \
			&& cargo test --manifest-path $(MOBILE_CARGO) --lib --bins --tests) & p2=$$!; \
		s=0; wait $$p1 || s=1; wait $$p2 || s=1; exit $$s

# 清理陈旧增量碎片与过期依赖产物，防止本机 target/ 无限膨胀
gc:
	@echo "清理前缓存占用："
	@du -sh "$(TARGET_DIR)" 2>/dev/null || echo "  (无 $(TARGET_DIR))"
	@for dir in "$(TARGET_DIR)" "$(ROOT_DIR)/target-desktop" "$(ROOT_DIR)/target-mobile"; do \
		if [ -d "$$dir" ]; then \
			rm -rf "$$dir"/debug/incremental "$$dir"/release/incremental; \
			for sub in debug/deps debug/build debug/.fingerprint release/deps release/build release/.fingerprint; do \
				if [ -d "$$dir/$$sub" ]; then \
					find "$$dir/$$sub" -mindepth 1 -maxdepth 1 -mtime +$(GC_DAYS) -exec rm -rf {} +; \
				fi; \
			done; \
		fi; \
	done
	@echo "清理后缓存占用（保留 $(GC_DAYS) 天内活跃编译产物）："
	@du -sh "$(TARGET_DIR)" 2>/dev/null || echo "  (无 $(TARGET_DIR))"

clean:
	rm -rf "$(TARGET_DIR)" "$(ROOT_DIR)/target-desktop" "$(ROOT_DIR)/target-mobile" "$(ROOT_DIR)/clients/ui/dist" "$(ROOT_DIR)/clients/desktop/src-tauri/target" "$(ROOT_DIR)/clients/mobile/src-tauri/target"
