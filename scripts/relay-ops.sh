#!/usr/bin/env bash
# 云端中继统一运维脚本（本机执行，服务器地址仅通过参数或本地环境变量传入，绝不硬编码进仓库）。
# 子命令：
#   upgrade  安全热更新中继二进制（本机下载 + 双重 SHA-256 校验 + 原子替换 + 探活失败自动回滚）
#   status   一键查看中继运行状态、活跃连接、硬盘水位与近 24 小时断连原因分布
#   harden   将现有目录版中继 + Caddy 迁移至 systemd 崩溃自启，并配置 logrotate 定期清日志
#
# 用法示例：
#   bash scripts/relay-ops.sh status --host root@<server> --base /opt/mesh-relay
#   bash scripts/relay-ops.sh upgrade --host root@<server> --tag v0.7.10 --base /opt/mesh-relay --user mesh-relay
#   bash scripts/relay-ops.sh harden --host root@<server> --base /opt/mesh-relay --user mesh-relay

set -euo pipefail

CMD="${1:-}"
shift || true

SSH_HOST="${MESH_RELAY_HOST:-}"
TAG=""
REPO="${GITHUB_REPO:-wendadawen/MeshAgent}"
RELAY_BASE="${MESH_RELAY_BASE:-/opt/mesh-relay}"
RELAY_USER="${MESH_RELAY_USER:-mesh-relay}"
RELAY_PORT="${MESH_RELAY_PORT:-39780}"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --host) SSH_HOST="${2:-}"; shift 2 ;;
    --tag) TAG="${2:-}"; shift 2 ;;
    --repo) REPO="${2:-}"; shift 2 ;;
    --base) RELAY_BASE="${2:-}"; shift 2 ;;
    --user) RELAY_USER="${2:-}"; shift 2 ;;
    --port) RELAY_PORT="${2:-}"; shift 2 ;;
    -h|--help) sed -n '2,12p' "$0"; exit 0 ;;
    *) echo "未知参数: $1" >&2; exit 1 ;;
  esac
done

[ -n "$SSH_HOST" ] || { echo "错误：请传 HOST=user@host 或设置环境变量 MESH_RELAY_HOST" >&2; exit 1; }
[[ "$RELAY_PORT" =~ ^[0-9]{1,5}$ ]] || { echo "错误：非法端口 ${RELAY_PORT}" >&2; exit 1; }
[[ "$RELAY_USER" =~ ^[a-z_][a-z0-9_-]*$ ]] || { echo "错误：非法用户名 ${RELAY_USER}" >&2; exit 1; }
[[ "$RELAY_BASE" =~ ^/[A-Za-z0-9._/-]+$ && "$RELAY_BASE" != *..* ]] || { echo "错误：非法目录 ${RELAY_BASE}" >&2; exit 1; }

cmd_status() {
  ssh -o BatchMode=yes "$SSH_HOST" \
    "RELAY_BASE='$RELAY_BASE' RELAY_PORT='$RELAY_PORT' bash -s" <<'REMOTE'
set -euo pipefail
echo "=== 服务状态 ==="
if systemctl is-active --quiet mesh-wss-relay 2>/dev/null; then
  echo "mesh-wss-relay: systemd active (PID $(systemctl show -p MainPID --value mesh-wss-relay))"
else
  ps -ef | grep -E "mesh-wss-relay" | grep -v grep || echo "mesh-wss-relay: 未运行"
fi
if systemctl is-active --quiet mesh-relay-caddy 2>/dev/null; then
  echo "caddy: systemd active (PID $(systemctl show -p MainPID --value mesh-relay-caddy))"
elif systemctl is-active --quiet caddy 2>/dev/null; then
  echo "caddy: systemd active (PID $(systemctl show -p MainPID --value caddy))"
else
  ps -ef | grep -E "[/]caddy " | grep -v grep || echo "caddy: 未运行"
fi
echo -n "健康探活 /health: "
curl -fsS --max-time 2 "http://127.0.0.1:${RELAY_PORT}/health" || echo "失败"
echo ""
echo "=== 活跃 :443 连接 ==="
ss -tn "( sport = :443 )" | tail -n +2 | wc -l | awk '{print "ESTAB 数量: " $1}'
ss -tn "( sport = :443 )" | tail -n +2 | head -n 10
echo "=== 磁盘与日志占用 ==="
df -h / | tail -n 1
ls -lh "${RELAY_BASE}/logs" 2>/dev/null || true
echo "=== 最近 10 条中继关键日志 ==="
if [ -f "${RELAY_BASE}/logs/relay.log" ]; then
  tail -n 10 "${RELAY_BASE}/logs/relay.log"
else
  journalctl -u mesh-wss-relay -n 10 --no-pager 2>/dev/null || true
fi
REMOTE
}

cmd_upgrade() {
  [ -n "$TAG" ] || { echo "错误：upgrade 需要传 TAG=vX.Y.Z" >&2; exit 1; }
  [[ "$TAG" =~ ^v[0-9]+\.[0-9]+\.[0-9]+([-.][A-Za-z0-9.]+)?$ ]] || { echo "错误：非法标签 ${TAG}" >&2; exit 1; }
  command -v gh >/dev/null 2>&1 || { echo "错误：未安装 gh CLI" >&2; exit 1; }

  local tarball="mesh-wss-relay-${TAG}-linux-x86_64.tar.gz"
  local shafile="${tarball}.sha256"
  local tmp_local tmp_remote
  tmp_local="$(mktemp -d "${TMPDIR:-/tmp}/mesh-relay-up.XXXXXX")"
  tmp_remote="/tmp/mesh-relay-up-${TAG}-$$"
  trap 'rm -rf "$tmp_local"' RETURN

  echo "==> 1/3 本机下载并校验 ${TAG} 中继包"
  gh release download "$TAG" --repo "$REPO" -p "$tarball" -p "$shafile" -D "$tmp_local"
  (cd "$tmp_local" && (command -v sha256sum >/dev/null 2>&1 && sha256sum -c "$shafile" || shasum -a 256 -c "$shafile"))

  echo "==> 2/3 上传至 ${SSH_HOST} 并安全热替换"
  ssh -o BatchMode=yes "$SSH_HOST" "rm -rf '$tmp_remote' && mkdir -p '$tmp_remote'"
  scp -q "$tmp_local/$tarball" "$tmp_local/$shafile" "${SSH_HOST}:${tmp_remote}/"

  ssh -o BatchMode=yes "$SSH_HOST" \
    "TMP_REMOTE='$tmp_remote' TARBALL='$tarball' SHAFILE='$shafile' RELAY_BASE='$RELAY_BASE' RELAY_USER='$RELAY_USER' RELAY_PORT='$RELAY_PORT' bash -s" <<'REMOTE'
set -euo pipefail
trap 'rm -rf "$TMP_REMOTE"' EXIT
cd "$TMP_REMOTE"
sha256sum -c "$SHAFILE"
tar -xzf "$TARBALL"
test -f ./mesh-wss-relay

check_health() {
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    curl -fsS --max-time 2 "http://127.0.0.1:${RELAY_PORT}/health" 2>/dev/null | grep -qx "ok" && return 0
    sleep 0.3
  done
  return 1
}

if systemctl list-unit-files mesh-wss-relay.service 2>/dev/null | grep -q mesh-wss-relay.service; then
  BIN="${RELAY_BASE}/bin/mesh-wss-relay"
  [ -f "$BIN" ] || BIN="/usr/local/bin/mesh-wss-relay"
  OWNER="$(stat -c '%U:%G' "$BIN" 2>/dev/null || echo "${RELAY_USER}:${RELAY_USER}")"
  [ -f "$BIN" ] && cp -p "$BIN" "${BIN}.prev"
  install -m 0755 ./mesh-wss-relay "${BIN}.new"
  chown "$OWNER" "${BIN}.new"
  mv -f "${BIN}.new" "$BIN"
  systemctl restart mesh-wss-relay
  if ! check_health; then
    echo "探活失败，自动回滚旧版！" >&2
    [ -f "${BIN}.prev" ] && mv -f "${BIN}.prev" "$BIN" && systemctl restart mesh-wss-relay || true
    exit 1
  fi
  echo "热更新成功（systemd 模式，PID $(systemctl show -p MainPID --value mesh-wss-relay)）"
else
  BIN="${RELAY_BASE}/bin/mesh-wss-relay"
  PIDFILE="${RELAY_BASE}/run/relay.pid"
  [ -f "$BIN" ] && cp -p "$BIN" "${BIN}.prev"
  install -o "$RELAY_USER" -g "$RELAY_USER" -m 0755 ./mesh-wss-relay "${BIN}.new"
  mv -f "${BIN}.new" "$BIN"
  stop_old() {
    local pid=""
    [ -f "$PIDFILE" ] && pid="$(cat "$PIDFILE" 2>/dev/null || true)"
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
      kill "$pid"
      for _ in 1 2 3 4 5 6 7 8 9 10; do kill -0 "$pid" 2>/dev/null || break; sleep 0.2; done
    fi
    rm -f "$PIDFILE"
  }
  stop_old
  su - "$RELAY_USER" -c "${RELAY_BASE}/start.sh"
  if ! check_health; then
    echo "探活失败，自动回滚旧版！" >&2
    if [ -f "${BIN}.prev" ]; then stop_old; mv -f "${BIN}.prev" "$BIN"; su - "$RELAY_USER" -c "${RELAY_BASE}/start.sh" || true; fi
    exit 1
  fi
  echo "热更新成功（目录模式）"
fi
REMOTE
  echo "==> 3/3 完成！中继已升至 ${TAG} 且 /health 正常"
}

cmd_harden() {
  echo "==> 正在给 ${SSH_HOST} 配置 systemd 崩溃自启 + logrotate 日志轮转"
  ssh -o BatchMode=yes "$SSH_HOST" \
    "RELAY_BASE='$RELAY_BASE' RELAY_USER='$RELAY_USER' RELAY_PORT='$RELAY_PORT' bash -s" <<'REMOTE'
set -euo pipefail
test -x "${RELAY_BASE}/bin/mesh-wss-relay"
test -x "${RELAY_BASE}/bin/caddy"
test -f "${RELAY_BASE}/config/relay.env"
test -f "${RELAY_BASE}/config/Caddyfile"

cat <<EOF > /etc/systemd/system/mesh-wss-relay.service
[Unit]
Description=MeshAgent WSS Relay
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=${RELAY_USER}
Group=${RELAY_USER}
WorkingDirectory=${RELAY_BASE}
EnvironmentFile=${RELAY_BASE}/config/relay.env
ExecStart=/bin/sh -c 'exec ${RELAY_BASE}/bin/mesh-wss-relay >>${RELAY_BASE}/logs/relay.log 2>&1'
Restart=always
RestartSec=2
LimitNOFILE=65535

[Install]
WantedBy=multi-user.target
EOF

cat <<EOF > /etc/systemd/system/mesh-relay-caddy.service
[Unit]
Description=MeshAgent Relay Caddy Reverse Proxy
After=network-online.target mesh-wss-relay.service
Wants=network-online.target

[Service]
Type=simple
User=${RELAY_USER}
Group=${RELAY_USER}
WorkingDirectory=${RELAY_BASE}
Environment=XDG_DATA_HOME=${RELAY_BASE}/data/share
Environment=XDG_CONFIG_HOME=${RELAY_BASE}/data/config
Environment=HOME=${RELAY_BASE}/data
ExecStart=/bin/sh -c 'exec ${RELAY_BASE}/bin/caddy run --config ${RELAY_BASE}/config/Caddyfile >>${RELAY_BASE}/logs/caddy.log 2>&1'
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
Restart=always
RestartSec=2
LimitNOFILE=65535

[Install]
WantedBy=multi-user.target
EOF

# 配置日志按天轮转：保留 7 天、压缩旧日志、单文件超 50M 立即切分，copytruncate 不中断进程写句柄
cat <<EOF > /etc/logrotate.d/mesh-relay
${RELAY_BASE}/logs/*.log {
    su ${RELAY_USER} ${RELAY_USER}
    daily
    rotate 7
    maxsize 50M
    missingok
    notifempty
    compress
    delaycompress
    copytruncate
}
EOF

systemctl daemon-reload
# 平滑停掉旧版 nohup 进程，切换由 systemd 接管并设为开机自启
for name in relay caddy; do
  pidfile="${RELAY_BASE}/run/${name}.pid"
  if [ -f "$pidfile" ]; then
    pid="$(cat "$pidfile" 2>/dev/null || true)"
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
      kill "$pid" || true
      for _ in 1 2 3 4 5 6 7 8 9 10; do kill -0 "$pid" 2>/dev/null || break; sleep 0.2; done
    fi
    rm -f "$pidfile"
  fi
done

systemctl enable --now mesh-wss-relay.service mesh-relay-caddy.service
for _ in 1 2 3 4 5 6 7 8 9 10; do
  curl -fsS --max-time 2 "http://127.0.0.1:${RELAY_PORT}/health" 2>/dev/null | grep -qx "ok" && break
  sleep 0.3
done
curl -fsS --max-time 2 "http://127.0.0.1:${RELAY_PORT}/health" | grep -qx "ok"
logrotate -d /etc/logrotate.d/mesh-relay >/dev/null 2>&1 || true
systemctl is-active mesh-wss-relay.service mesh-relay-caddy.service
echo "已完成 systemd 崩溃自启 + 开机自启 + logrotate 日志轮转配置！"
REMOTE
}

case "$CMD" in
  status) cmd_status ;;
  upgrade) cmd_upgrade ;;
  harden) cmd_harden ;;
  *) echo "用法: $0 {status|upgrade|harden} [--host user@host] [--tag vX.Y.Z]" >&2; exit 1 ;;
esac
