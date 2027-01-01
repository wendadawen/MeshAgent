#!/usr/bin/env bash
# 发版原子公开与冗余排队清理脚本（单一真源）：
# 依据 Draft Release 上的 release-plan.json 校验本次发版所需产物齐全后立即原子公开，并清理内部计划文件与冗余排队。

set -euo pipefail

mode="strict"
cancel_obsolete_macos="false"
cancel_self_obsolete_macos="false"

for arg in "$@"; do
  case "$arg" in
    --strict) mode="strict" ;;
    --try) mode="try" ;;
    --cancel-obsolete-macos) cancel_obsolete_macos="true" ;;
    --cancel-self-obsolete-macos) cancel_self_obsolete_macos="true" ;;
    *)
      echo "::error::publish-release.sh 未知参数: ${arg}" >&2
      exit 2
      ;;
  esac
done

: "${GH_TOKEN:?缺少 GH_TOKEN}"
: "${REPO:?缺少 REPO}"
: "${TAG:?缺少 TAG}"
: "${VERSION:?缺少 VERSION}"

TARGET_SHA="${TARGET_SHA:-${GITHUB_SHA:-}}"
SELF_RUN_ID="${SELF_RUN_ID:-${GITHUB_RUN_ID:-}}"

release_json=$(gh release view "$TAG" --repo "$REPO" --json isDraft,assets)
assets=$(printf '%s\n' "$release_json" | jq -r '.assets[]?.name // empty')
is_draft=$(printf '%s\n' "$release_json" | jq -r '.isDraft')

has_asset() { printf '%s\n' "$assets" | grep -F -qx "$1"; }
has_asset_glob() {
  local name
  while IFS= read -r name; do
    case "$name" in
      $1) return 0 ;;
    esac
  done <<< "$assets"
  return 1
}

asset_version="${VERSION//+/.}"
asset_tag="${TAG//+/.}"
required_list=()

if has_asset "release-plan.json"; then
  plan_json=$(gh release download "$TAG" --repo "$REPO" --pattern "release-plan.json" -O - 2>/dev/null || true)
  if [ -n "$plan_json" ]; then
    while IFS= read -r item; do
      [ -n "$item" ] && required_list+=("$item")
    done < <(printf '%s\n' "$plan_json" | jq -r '.required_assets[]? // empty')
  else
    # 并发场景下前置任务刚公开并删掉了 release-plan.json，刷新一次最新状态避免拿陈旧 is_draft 误判。
    release_json=$(gh release view "$TAG" --repo "$REPO" --json isDraft,assets)
    assets=$(printf '%s\n' "$release_json" | jq -r '.assets[]?.name // empty')
    is_draft=$(printf '%s\n' "$release_json" | jq -r '.isDraft')
  fi
fi

if [ "${#required_list[@]}" -eq 0 ]; then
  if [ "$is_draft" != "true" ]; then
    # 已由前置平台任务按 release-plan.json 验齐公开并清理计划文件，复检仅核验全部端清单与签名齐全。
    required_list=(
      "latest.json"
      "latest.json.sig"
      "android-latest.json"
      "android-latest.json.sig"
      "ui-latest.json"
      "ui-latest.json.sig"
    )
  else
    required_list=(
      "MeshAgent.app.tar.gz"
      "MeshAgent.app.tar.gz.sig"
      "latest.json"
      "latest.json.sig"
      "MeshAgent_${asset_version}_?*.dmg"
      "mesh-wss-relay-v${asset_version}-linux-x86_64.tar.gz"
      "mesh-wss-relay-v${asset_version}-linux-x86_64.tar.gz.sha256"
      "MeshAgent-${asset_tag}-android-arm64.apk"
      "android-latest.json"
      "android-latest.json.sig"
      "MeshAgent-ui-v${asset_version}.tar.gz"
      "MeshAgent-ui-v${asset_version}.tar.gz.sig"
      "ui-latest.json"
      "ui-latest.json.sig"
    )
  fi
fi

missing=()
for required in "${required_list[@]}"; do
  case "$required" in
    *"*"*|*"?"*) has_asset_glob "$required" || missing+=("$required") ;;
    *) has_asset "$required" || missing+=("$required") ;;
  esac
done

if [ "${#missing[@]}" -gt 0 ]; then
  if [ "$mode" = "try" ]; then
    echo "Release ${TAG} 尚待其余平台补齐（缺少：${missing[*]}），暂不公开"
    exit 0
  fi
  echo "::error::Release ${TAG} 产物或签名不齐全，拒绝公开：${missing[*]}"
  exit 1
fi

if [ "$is_draft" = "true" ]; then
  case "${VERSION%%+*}" in
    *-*) gh release edit "$TAG" --repo "$REPO" --draft=false --prerelease --latest=false ;;
    *) gh release edit "$TAG" --repo "$REPO" --draft=false --latest ;;
  esac
  echo "已原子公开 Release ${TAG}"
else
  echo "Release ${TAG} 已处于公开状态"
fi

# 公开后清理内部发版计划文件，保持对外 Release 资产列表洁净。
if has_asset "release-plan.json"; then
  gh release delete-asset "$TAG" "release-plan.json" --repo "$REPO" --yes >/dev/null 2>&1 || true
fi

# 仅当目标 run 仅剩「打包发布 macOS」未完成时才安全取消，释放并发锁且绝不中断其他平台缓存上传。
should_cancel_run() {
  local run_id="$1"
  local jobs_json
  jobs_json=$(gh api "repos/${REPO}/actions/runs/${run_id}/jobs?per_page=50" 2>/dev/null || true)
  [ -n "$jobs_json" ] || return 1
  printf '%s\n' "$jobs_json" | jq -e '
    (.jobs // []) as $jobs
    | ($jobs | any(.name == "打包发布 macOS" and .status != "completed"))
    and ($jobs | all(
      .status == "completed"
      or .name == "打包发布 macOS"
      or .name == "正式发布 Release"
      or .name == "检查快速公开并清理冗余排队"
    ))
  ' >/dev/null 2>&1
}

if [ "$cancel_self_obsolete_macos" = "true" ] && [ -n "$SELF_RUN_ID" ]; then
  if should_cancel_run "$SELF_RUN_ID"; then
    echo "Release ${TAG} 已全量公开，取消当前 run ${SELF_RUN_ID} 中冗余的云端 macOS 排队任务"
    gh api -X POST "repos/${REPO}/actions/runs/${SELF_RUN_ID}/cancel" >/dev/null 2>&1 || true
  fi
fi

if [ "$cancel_obsolete_macos" = "true" ] && [ -n "$TARGET_SHA" ]; then
  sibling_ids=$(
    gh api "repos/${REPO}/actions/workflows/release.yml/runs?head_sha=${TARGET_SHA}&per_page=20" 2>/dev/null \
      | jq -r --arg self "$SELF_RUN_ID" '
          .workflow_runs[]?
          | select(
              ((.id | tostring) != $self)
              and (.status == "queued" or .status == "in_progress" or .status == "waiting" or .status == "pending" or .status == "requested")
            )
          | .id
        ' || true
  )
  for rid in $sibling_ids; do
    if should_cancel_run "$rid"; then
      echo "Release ${TAG} 已全量公开，取消同提交冗余云端 macOS 排队任务 run ${rid}"
      gh api -X POST "repos/${REPO}/actions/runs/${rid}/cancel" >/dev/null 2>&1 || true
    fi
  done
fi
