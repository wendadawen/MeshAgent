#!/usr/bin/env bash
# MeshAgent WSS 盲转中继一键部署脚本（Linux x86_64 静态二进制，兼容 CentOS 7 / Ubuntu / Debian）
# 用法示例：
#   sudo DOMAIN=relay.example.com bash scripts/deploy-wss-relay.sh
#   sudo bash scripts/deploy-wss-relay.sh --no-caddy   # 仅部署中继（适合已有 Nginx/Caddy 的服务器）
# 可选参数：
#   --local-bin <path>  使用本机已编译的 mesh-wss-relay 二进制，跳过下载
#   --no-caddy          仅安装并启动 systemd 中继服务（默认仅监听 127.0.0.1），不安装/修改 Caddy

set -euo pipefail

REPO="${GITHUB_REPO:-wendadawen/MeshAgent}"
VERSION="${VERSION:-latest}"
DOMAIN="${DOMAIN:-}"
RELAY_PORT="${RELAY_PORT:-39780}"
RELAY_BIND="${RELAY_BIND:-127.0.0.1}"
RELAY_TOKEN="${RELAY_TOKEN:-}"
RELAY_TRUSTED_PROXIES="${RELAY_TRUSTED_PROXIES:-}"
LOCAL_BIN=""
INSTALL_CADDY="true"
TMP_DIR=""

cleanup() {
  if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
    rm -rf "$TMP_DIR"
  fi
}
trap cleanup EXIT

while [ "$#" -gt 0 ]; do
  case "$1" in
    --local-bin)
      LOCAL_BIN="${2:-}"
      shift 2
      ;;
    --no-caddy)
      INSTALL_CADDY="false"
      shift
      ;;
    -h|--help)
      sed -n '2,9p' "$0"
      exit 0
      ;;
    *)
      echo "未知参数: $1" >&2
      exit 1
      ;;
  esac
done

if [ "$(id -u)" -ne 0 ]; then
  echo "请使用 root 或 sudo 运行本脚本" >&2
  exit 1
fi

reject_multiline() {
  case "$2" in
    *$'\n'*|*$'\r'*)
      echo "${1} 不允许包含换行符" >&2
      exit 1
      ;;
  esac
}

reject_multiline "GITHUB_REPO" "$REPO"
if [[ ! "$REPO" =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ ]] || [[ "$REPO" == *..* ]]; then
  echo "GITHUB_REPO 非法: ${REPO}" >&2
  exit 1
fi

reject_multiline "VERSION" "$VERSION"
if [[ ! "$VERSION" =~ ^(latest|v[0-9]+\.[0-9]+\.[0-9]+([-.][A-Za-z0-9.]+)?)$ ]]; then
  echo "VERSION 非法: ${VERSION}" >&2
  exit 1
fi

reject_multiline "RELAY_BIND" "$RELAY_BIND"
if [[ ! "$RELAY_BIND" =~ ^[A-Za-z0-9.:-]+$ ]]; then
  echo "RELAY_BIND 包含非法字符: ${RELAY_BIND}" >&2
  exit 1
fi

reject_multiline "RELAY_PORT" "$RELAY_PORT"
if [[ ! "$RELAY_PORT" =~ ^[0-9]{1,5}$ ]] || [ "$RELAY_PORT" -lt 1 ] || [ "$RELAY_PORT" -gt 65535 ]; then
  echo "RELAY_PORT 非法: ${RELAY_PORT}" >&2
  exit 1
fi

reject_multiline "RELAY_TRUSTED_PROXIES" "$RELAY_TRUSTED_PROXIES"
if [ -n "$RELAY_TRUSTED_PROXIES" ] && [[ ! "$RELAY_TRUSTED_PROXIES" =~ ^[0-9a-fA-F.:,\ ]+$ ]]; then
  echo "RELAY_TRUSTED_PROXIES 包含非法字符: ${RELAY_TRUSTED_PROXIES}" >&2
  exit 1
fi

reject_multiline "DOMAIN" "$DOMAIN"
if [ -n "$DOMAIN" ] && [[ ! "$DOMAIN" =~ ^[A-Za-z0-9.-]+$ ]]; then
  echo "DOMAIN 包含非法字符: ${DOMAIN}" >&2
  exit 1
fi

format_host_port() {
  local host="$1"
  local port="$2"
  case "$host" in
    *:*) printf '[%s]:%s' "${host#\[}" "$port" | sed 's/\]\]:/]:/' ;;
    *) printf '%s:%s' "$host" "$port" ;;
  esac
}

ARCH="$(uname -m)"
if [ -z "$LOCAL_BIN" ] && [ "$ARCH" != "x86_64" ]; then
  echo "预编译包仅提供 linux x86_64（当前架构: ${ARCH}），请自行 cargo build --release -p mesh-wss-relay 后使用 --local-bin 指定" >&2
  exit 1
fi

install_binary() {
  if [ -n "$LOCAL_BIN" ]; then
    test -x "$LOCAL_BIN" || { echo "找不到可执行文件: $LOCAL_BIN" >&2; exit 1; }
    [ -f /usr/local/bin/mesh-wss-relay ] && cp -p /usr/local/bin/mesh-wss-relay /usr/local/bin/mesh-wss-relay.prev
    install -m 0755 "$LOCAL_BIN" /usr/local/bin/mesh-wss-relay.new
    mv -f /usr/local/bin/mesh-wss-relay.new /usr/local/bin/mesh-wss-relay
    return
  fi

  local tag="$VERSION"
  if [ "$tag" = "latest" ]; then
    tag="$(curl --proto '=https' --tlsv1.2 -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
      | sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
    test -n "$tag" || { echo "无法解析最新 Release 版本号，请通过 VERSION=vX.Y.Z 显式指定" >&2; exit 1; }
  fi
  reject_multiline "tag" "$tag"
  if [[ ! "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+([-.][A-Za-z0-9.]+)?$ ]]; then
    echo "解析到的 Release 版本号非法: ${tag}" >&2
    exit 1
  fi

  local tarball="mesh-wss-relay-${tag}-linux-x86_64.tar.gz"
  local base_url="https://github.com/${REPO}/releases/download/${tag}"
  TMP_DIR="$(mktemp -d)"

  echo "正在下载 ${tarball}..."
  curl --proto '=https' --tlsv1.2 -fL --retry 3 -o "${TMP_DIR}/${tarball}" "${base_url}/${tarball}"
  curl --proto '=https' --tlsv1.2 -fL --retry 3 -o "${TMP_DIR}/${tarball}.sha256" "${base_url}/${tarball}.sha256"

  local expected_sha
  expected_sha="$(awk -v target="$tarball" 'NR==1 && NF==2 && length($1)==64 && $1 ~ /^[0-9a-fA-F]+$/ && $2 == target {print $1}' "${TMP_DIR}/${tarball}.sha256")"
  if [ -z "$expected_sha" ]; then
    echo "SHA-256 校验文件格式与目标包不匹配" >&2
    exit 1
  fi
  (cd "$TMP_DIR" && printf '%s  %s\n' "$expected_sha" "$tarball" | sha256sum -c -)
  tar --no-same-owner -xzf "${TMP_DIR}/${tarball}" -C "$TMP_DIR" mesh-wss-relay
  [ -f /usr/local/bin/mesh-wss-relay ] && cp -p /usr/local/bin/mesh-wss-relay /usr/local/bin/mesh-wss-relay.prev
  install -m 0755 "${TMP_DIR}/mesh-wss-relay" /usr/local/bin/mesh-wss-relay.new
  mv -f /usr/local/bin/mesh-wss-relay.new /usr/local/bin/mesh-wss-relay
}

setup_systemd() {
  if ! id -u meshrelay >/dev/null 2>&1; then
    useradd --system --no-create-home --shell /usr/sbin/nologin meshrelay
  fi

  if [ -z "$RELAY_TOKEN" ]; then
    if [ -f /etc/mesh-wss-relay.env ]; then
      RELAY_TOKEN="$(sed -n 's/^RELAY_TOKEN=//p' /etc/mesh-wss-relay.env | head -n 1 | tr -d "\"'")"
    fi
    if [ -z "$RELAY_TOKEN" ]; then
      RELAY_TOKEN="$(od -An -tx1 -N24 /dev/urandom | tr -d ' \n')"
    fi
  fi
  reject_multiline "RELAY_TOKEN" "$RELAY_TOKEN"
  if [ "${#RELAY_TOKEN}" -lt 24 ] || [[ ! "$RELAY_TOKEN" =~ ^[A-Za-z0-9._~-]+$ ]]; then
    echo "RELAY_TOKEN 必须至少 24 字节且仅包含字母、数字与 . _ ~ - 字符" >&2
    exit 1
  fi

  if [ -z "$RELAY_TRUSTED_PROXIES" ] && [ -f /etc/mesh-wss-relay.env ]; then
    RELAY_TRUSTED_PROXIES="$(sed -n 's/^RELAY_TRUSTED_PROXIES=//p' /etc/mesh-wss-relay.env | head -n 1 | tr -d "\"'")"
  fi
  reject_multiline "RELAY_TRUSTED_PROXIES" "$RELAY_TRUSTED_PROXIES"
  if [ -n "$RELAY_TRUSTED_PROXIES" ] && [[ ! "$RELAY_TRUSTED_PROXIES" =~ ^[0-9a-fA-F.:,\ ]+$ ]]; then
    echo "RELAY_TRUSTED_PROXIES 包含非法字符" >&2
    exit 1
  fi

  local bind_addr
  bind_addr="$(format_host_port "$RELAY_BIND" "$RELAY_PORT")"

  # 先以 0640 root:meshrelay 创建空文件再写入口令，消除 0644 短暂泄露窗口
  (
    umask 0077
    install -m 0640 -o root -g meshrelay /dev/null /etc/mesh-wss-relay.env
  )
  cat >/etc/mesh-wss-relay.env <<EOF
RELAY_ADDR=${bind_addr}
RELAY_TOKEN=${RELAY_TOKEN}
RELAY_TRUSTED_PROXIES=${RELAY_TRUSTED_PROXIES}
RUST_LOG=info
EOF

  # 兼容 CentOS 7（systemd 219）与现代 Ubuntu/Debian（systemd >= 233）的沙箱与内存限制指令
  local sd_ver
  sd_ver="$(systemctl --version | awk 'NR==1 {split($2, a, "."); gsub(/[^0-9]/, "", a[1]); print a[1]}')"
  sd_ver="${sd_ver:-219}"

  local extra_hardening
  if [ "$sd_ver" -ge 233 ]; then
    extra_hardening="$(cat <<'HD'
MemoryMax=512M
ProtectSystem=strict
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
RestrictNamespaces=true
LockPersonality=true
MemoryDenyWriteExecute=true
HD
)"
  else
    extra_hardening="$(cat <<'HD'
MemoryLimit=512M
ProtectSystem=full
HD
)"
  fi

  cat >/etc/systemd/system/mesh-wss-relay.service <<EOF
[Unit]
Description=MeshAgent WSS Blind Relay
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=meshrelay
Group=meshrelay
EnvironmentFile=/etc/mesh-wss-relay.env
ExecStart=/usr/local/bin/mesh-wss-relay
Restart=always
RestartSec=2
LimitNOFILE=65536
NoNewPrivileges=true
PrivateTmp=true
PrivateDevices=true
ProtectHome=true
CapabilityBoundingSet=
RestrictAddressFamilies=AF_INET AF_INET6
${extra_hardening}

[Install]
WantedBy=multi-user.target
EOF

  systemctl daemon-reload
  systemctl enable mesh-wss-relay.service
  systemctl restart mesh-wss-relay.service

  local ok="false"
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    if curl -fsS --max-time 2 "http://127.0.0.1:${RELAY_PORT}/health" 2>/dev/null | grep -qx "ok"; then
      ok="true"
      break
    fi
    sleep 0.3
  done
  if [ "$ok" != "true" ]; then
    echo "错误：新版本中继健康检查失败，自动回滚至上一版本！" >&2
    if [ -f /usr/local/bin/mesh-wss-relay.prev ]; then
      mv -f /usr/local/bin/mesh-wss-relay.prev /usr/local/bin/mesh-wss-relay
      systemctl restart mesh-wss-relay.service || true
    fi
    exit 1
  fi
}

setup_caddy() {
  if [ "$INSTALL_CADDY" != "true" ] || [ -z "$DOMAIN" ]; then
    return
  fi

  if ! command -v caddy >/dev/null 2>&1; then
    if ss -ltnH 2>/dev/null | grep -Eq ':(80|443)[[:space:]]' || netstat -ltn 2>/dev/null | grep -Eq ':(80|443)[[:space:]]'; then
      echo "检测到本机 80/443 端口已被其他服务（如 Nginx）占用，已跳过自动安装 Caddy；请直接配置现有反代转发至 $(format_host_port "$RELAY_BIND" "$RELAY_PORT")" >&2
      INSTALL_CADDY="false"
      return
    fi
    if ! command -v apt-get >/dev/null 2>&1; then
      echo "当前系统无 apt-get（如 CentOS 7），已跳过自动安装 Caddy；请使用现有 Nginx 反向代理到 $(format_host_port "$RELAY_BIND" "$RELAY_PORT")" >&2
      INSTALL_CADDY="false"
      return
    fi
    echo "正在安装 Caddy（自动申请 HTTPS 证书）..."
    apt-get update -y
    apt-get install -y debian-keyring debian-archive-keyring apt-transport-https curl gpg
    curl --proto '=https' --tlsv1.2 -1sLf 'https://dl.cloudsmith.io/public/caddy/stable/gpg.key' \
      | gpg --dearmor -o /usr/share/keyrings/caddy-stable-archive-keyring.gpg
    curl --proto '=https' --tlsv1.2 -1sLf 'https://dl.cloudsmith.io/public/caddy/stable/debian.deb.txt' \
      >/etc/apt/sources.list.d/caddy-stable.list
    apt-get update -y
    apt-get install -y caddy
  fi

  mkdir -p /etc/caddy/conf.d
  if [ -f /etc/caddy/Caddyfile ]; then
    if ! grep -q 'import /etc/caddy/conf.d/\*\.caddy' /etc/caddy/Caddyfile; then
      printf '\nimport /etc/caddy/conf.d/*.caddy\n' >>/etc/caddy/Caddyfile
    fi
  else
    printf 'import /etc/caddy/conf.d/*.caddy\n' >/etc/caddy/Caddyfile
  fi

  local upstream
  upstream="$(format_host_port "$RELAY_BIND" "$RELAY_PORT")"
  cat >/etc/caddy/conf.d/mesh-wss-relay.caddy <<EOF
${DOMAIN} {
  reverse_proxy ${upstream}
}
EOF

  caddy validate --config /etc/caddy/Caddyfile
  systemctl enable caddy
  systemctl reload-or-restart caddy
}

install_binary
setup_systemd
setup_caddy

echo ""
echo "MeshAgent WSS 中继部署完成！"
echo "  服务状态：systemctl status mesh-wss-relay --no-pager"
echo "  实时日志：journalctl -u mesh-wss-relay -f"
if [ -n "$DOMAIN" ] && [ "$INSTALL_CADDY" = "true" ]; then
  echo "  请在 MeshAgent「设置 → 网络 → 中继地址」填入："
  echo "  wss://${DOMAIN}?token=${RELAY_TOKEN}"
else
  echo "  中继已监听在 $(format_host_port "$RELAY_BIND" "$RELAY_PORT")（请通过 Nginx / Caddy HTTPS 反向代理对外提供 wss://）："
  echo "  RELAY_TOKEN=${RELAY_TOKEN}"
fi
