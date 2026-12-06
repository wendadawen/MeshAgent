#!/usr/bin/env bash
# 快速开发用：在本机 Mac 签名打包后，直接上传到 GitHub Releases，跳过云端 Mac 排队。
# 正常发版只需推送 v* 标签即可走全自动云端流程，无需使用本脚本。
#
# 用法：TAURI_SIGNING_PRIVATE_KEY=/path/to/updater.key ./scripts/publish-mac.sh

set -euo pipefail

if [ -z "${TAURI_SIGNING_PRIVATE_KEY:-}" ]; then
  echo "请先通过环境变量提供更新私钥，例如："
  echo "  TAURI_SIGNING_PRIVATE_KEY=/path/to/updater.key ./scripts/publish-mac.sh"
  exit 1
fi

# 切换到项目根目录
ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT_DIR"

# 从桌面端配置读取当前版本号，拼出 vX.Y.Z 标签名
VERSION="$(node -p "require('./clients/desktop/src-tauri/tauri.conf.json').version")"
TAG="v${VERSION}"
REPO="${GITHUB_REPO:-wendadawen/MeshAgent}"

echo "==> 开始本机签名打包 MeshAgent ${TAG}..."
RELEASE_BASE_URL="https://github.com/${REPO}/releases/download/${TAG}/" make release

# 收集要上传的产物：安装包 .dmg、自动更新包 .app.tar.gz、签名 .sig、版本清单 latest.json
shopt -s nullglob
FILES=(
  target/release/bundle/dmg/*.dmg
  target/release/bundle/macos/*.app.tar.gz
  target/release/bundle/macos/*.app.tar.gz.sig
  target/release/bundle/latest.json
)

echo "==> 上传到 GitHub Release ${TAG}..."
if gh release view "$TAG" --repo "$REPO" >/dev/null 2>&1; then
  gh release upload "$TAG" "${FILES[@]}" --repo "$REPO" --clobber
else
  gh release create "$TAG" "${FILES[@]}" --repo "$REPO" --title "MeshAgent ${TAG}" --generate-notes
fi

echo "==> 发布完成：https://github.com/${REPO}/releases/tag/${TAG}"
