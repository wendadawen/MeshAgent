#!/usr/bin/env bash
# MeshAgent WSS 盲转中继一键部署脚本（Ubuntu / Debian x86_64）
# 用法示例：
#   sudo DOMAIN=relay.example.com bash scripts/deploy-wss-relay.sh
#   sudo DOMAIN=relay.example.com RELAY_TOKEN=自定义口令 VERSION=v0.5.2 bash scripts/deploy-wss-relay.sh
# 可选参数：
#   --local-bin <path>  使用本机已编译的 mesh-wss-relay 二进制，跳过下载
#   --no-caddy          仅安装并启动 systemd 中继服务，不安装/修改 Caddy

set -euo pipefail

REPO="${GITHUB_REPO:-wendadawen/MeshAgent}"
VERSION="${VERSION:-latest}"
DOMAIN="${DOMAIN:-}"
RELAY_PORT="${RELAY_PORT:-39780}"
RELAY_TOKEN="${RELAY_TOKEN:-}"
LOCAL_BIN=""
INSTALL_CADDY="true"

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

ARCH="$(uname -m)"
if [ -z "$LOCAL_BIN" ] && [ "$ARCH" != "x86_64" ]; then
  echo "预编译包仅提供 linux x86_64（当前架构: ${ARCH}），请自行 cargo build --release -p mesh-wss-relay 后使用 --local-bin 指定" >&2
  exit 1
fi

install_binary() {
  if [ -n "$LOCAL_BIN" ]; then
    test -x "$LOCAL_BIN" || { echo "找不到可执行文件: $LOCAL_BIN" >&2; exit 1; }
    install -m 0755 "$LOCAL_BIN" /usr/local/bin/mesh-wss-relay
    return
  fi

  local tag="$VERSION"
  if [ "$tag" = "latest" ]; then
    tag="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
      | sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
    test -n "$tag" || { echo "无法解析最新 Release 版本号，请通过 VERSION=vX.Y.Z 显式指定" >&2; exit 1; }
  fi

  local tarball="mesh-wss-relay-${tag}-linux-x86_64.tar.gz"
  local base_url="https://github.com/${REPO}/releases/download/${tag}"
  local tmp_dir
  tmp_dir="$(mktemp -d)"
  trap 'rm -rf "$tmp_dir"' RETURN

  echo "正在下载 ${tarball}..."
  curl -fL --retry 3 -o "${tmp_dir}/${tarball}" "${base_url}/${tarball}"
  curl -fL --retry 3 -o "${tmp_dir}/${tarball}.sha256" "${base_url}/${tarball}.sha256"
  (cd "$tmp_dir" && sha256sum -c "${tarball}.sha256")
  tar -xzf "${tmp_dir}/${tarball}" -C "$tmp_dir"
  install -m 0755 "${tmp_dir}/mesh-wss-relay" /usr/local/bin/mesh-wss-relay
}

setup_systemd() {
  if ! id -u meshrelay >/dev/null 2>&1; then
    useradd --system --no-create-home --shell /usr/sbin/nologin meshrelay
  fi

  if [ -z "$RELAY_TOKEN" ]; then
    if [ -f /etc/mesh-wss-relay.env ]; then
      RELAY_TOKEN="$(sed -n 's/^RELAY_TOKEN=//p' /etc/mesh-wss-relay.env | head -n 1)"
    fi
    if [ -z "$RELAY_TOKEN" ]; then
      RELAY_TOKEN="$(od -An -tx1 -N24 /dev/urandom | tr -d ' \n')"
    fi
  fi

  local bind_host="127.0.0.1"
  if [ -z "$DOMAIN" ] || [ "$INSTALL_CADDY" != "true" ]; then
    bind_host="0.0.0.0"
  fi

  cat >/etc/mesh-wss-relay.env <<EOF
RELAY_ADDR=${bind_host}:${RELAY_PORT}
RELAY_TOKEN=${RELAY_TOKEN}
RUST_LOG=info
EOF
  chown root:meshrelay /etc/mesh-wss-relay.env
  chmod 0640 /etc/mesh-wss-relay.env

  cat >/etc/systemd/system/mesh-wss-relay.service <<'EOF'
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
ProtectSystem=strict
ProtectHome=true

[Install]
WantedBy=multi-user.target
EOF

  systemctl daemon-reload
  systemctl enable --now mesh-wss-relay.service
  systemctl restart mesh-wss-relay.service
}

setup_caddy() {
  if [ "$INSTALL_CADDY" != "true" ] || [ -z "$DOMAIN" ]; then
    return
  fi

  if ! command -v caddy >/dev/null 2>&1; then
    echo "正在安装 Caddy（自动申请 HTTPS 证书）..."
    apt-get update -y
    apt-get install -y debian-keyring debian-archive-keyring apt-transport-https curl gpg
    curl -1sLf 'https://dl.cloudsmith.io/public/caddy/stable/gpg.key' \
      | gpg --dearmor -o /usr/share/keyrings/caddy-stable-archive-keyring.gpg
    curl -1sLf 'https://dl.cloudsmith.io/public/caddy/stable/debian.deb.txt' \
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

  cat >/etc/caddy/conf.d/mesh-wss-relay.caddy <<EOF
${DOMAIN} {
  reverse_proxy 127.0.0.1:${RELAY_PORT}
}
EOF

  caddy validate --config /etc/caddy/Caddyfile
  systemctl enable --now caddy
  systemctl reload caddy
}

install_binary
setup_systemd
setup_caddy

echo ""
echo "MeshAgent WSS 中继部署完成！"
echo "  服务状态：systemctl status mesh-wss-relay --no-pager"
echo "  实时日志：journalctl -u mesh-wss-relay -f"
if [ -n "$DOMAIN" ] && [ "$INSTALL_CADDY" = "true" ]; then
  echo "  请在 MeshAgent「设置 → 网络 → 远程中继地址」填入："
  echo "  wss://${DOMAIN}?token=${RELAY_TOKEN}"
else
  echo "  中继已监听在 0.0.0.0:${RELAY_PORT}（请配合反向代理提供 WSS/HTTPS）："
  echo "  RELAY_TOKEN=${RELAY_TOKEN}"
fi
