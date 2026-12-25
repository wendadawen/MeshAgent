# WSS Blind Relay (`mesh-wss-relay`)

Standalone single-binary WebSocket relay for connecting MeshAgent clients to your Hub across networks (e.g. mobile 4G/5G) without exposing the Hub directly.

- **Zero-knowledge forwarding**: relays opaque Noise end-to-end encrypted frames only; stores no messages, needs no database or accounts.
- **Prebuilt binaries**: every GitHub Release publishes `mesh-wss-relay-vX.Y.Z-linux-x86_64.tar.gz` + `.sha256` (for other architectures, run `cargo build --release -p mesh-wss-relay`).

## Deployment

1. Download the release binary (or build from source) on a host with HTTPS reverse proxy (Nginx / Caddy with WebSocket upgrade).
2. Start the relay with a shared registration token:

```bash
RELAY_ADDR=127.0.0.1:39780 RELAY_TOKEN="your-random-token" ./mesh-wss-relay
```

3. Reverse-proxy your HTTPS domain to `127.0.0.1:39780` with WebSocket upgrade and safe `X-Forwarded-For` handling (see templates below).
4. Paste `wss://your-domain?token=your-random-token` into **Settings → Network → Relay URL**.

## Reverse Proxy Security Templates (`X-Forwarded-For`)

`mesh-wss-relay` defaults to `RELAY_CLIENT_IP_HEADER=peer` (ignoring forwarding headers conservatively) so a reverse proxy that only sets `X-Real-IP` can never be bypassed by a spoofed `X-Forwarded-For`. To enable per-client IP rate limiting behind your edge proxy, explicitly set `RELAY_CLIENT_IP_HEADER=x-real-ip` or `RELAY_CLIENT_IP_HEADER=x-forwarded-for`. Forwarding headers are only honored from loopback (`127.0.0.1` / `::1`) and `RELAY_TRUSTED_PROXIES`, and your edge proxy **must overwrite** the chosen header rather than blindly appending to it:

### Nginx (edge TLS terminator)

```nginx
location / {
    proxy_pass http://127.0.0.1:39780;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header Host $host;
    # Overwrite (do NOT use $proxy_add_x_forwarded_for on an internet-facing edge proxy)
    proxy_set_header X-Forwarded-For $remote_addr;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_read_timeout 120s;
    proxy_send_timeout 120s;
    proxy_buffering off;
}
```

> If Nginx sits behind an upstream CDN/LB, configure Nginx `set_real_ip_from` / `real_ip_header` to strip trusted upstream hops first, or add the upstream proxy IPs to `RELAY_TRUSTED_PROXIES`.

### Caddy (edge TLS terminator)

```caddyfile
relay.example.com {
    reverse_proxy 127.0.0.1:39780 {
        header_up X-Forwarded-For {remote_host}
        header_up X-Real-IP {remote_host}
    }
}
```

## Environment Variables

- `RELAY_ADDR`: listen address (default `127.0.0.1:39780`; keep behind a local HTTPS reverse proxy).
- `RELAY_TOKEN`: required in production (at least 24 bytes of high-entropy random secret); only Hubs presenting the matching token may register.
- `RELAY_TRUSTED_PROXIES`: optional comma-separated list of non-loopback trusted reverse-proxy IPs whose configured forwarding header is honored for rate limiting (invalid entries cause startup to fail fast).
- `RELAY_CLIENT_IP_HEADER`: optional client IP header mode (`peer` default, `x-real-ip`, or `x-forwarded-for`); explicitly select the header your reverse proxy overwrites so spoofed headers cannot bypass rate limits.
- `RELAY_ALLOW_ANONYMOUS`: set to `1` for local debugging only; never enable on a public host.

---

# WSS 盲转中继服务（`mesh-wss-relay`）

单文件可独立部署的远程中继程序，用于手机和电脑不在同一局域网（如外出 4G/5G）时加密连通 Hub。

- **盲转零落盘**：仅在 Hub 与 Link 之间原样转发 Noise 端到端加密帧，不存业务消息、无需数据库或账号。
- **预编译产物**：每次 GitHub Release 自动发布 `mesh-wss-relay-vX.Y.Z-linux-x86_64.tar.gz` 及 `.sha256`（其他架构可直接 `cargo build --release -p mesh-wss-relay`）。

## 部署步骤

1. 从 [GitHub Releases](https://github.com/wendadawen/MeshAgent/releases) 下载对应版本或自行编译。
2. 设置监听地址与随机口令启动（可用 `systemd` / Docker 托管，支持 `SIGTERM`/`SIGINT` 优雅退出）：

```bash
RELAY_ADDR=127.0.0.1:39780 RELAY_TOKEN="你的随机口令" ./mesh-wss-relay
```

3. 用 Nginx / Caddy 为域名配置 HTTPS（开启 WebSocket 升级并按下方模板覆写转发头），反代到 `127.0.0.1:39780`。
4. 将 `wss://你的域名?token=你的随机口令` 填入桌面端「设置 → 网络 → 中继地址」保存即可。

## 反向代理 `X-Forwarded-For` 安全配置模板

`mesh-wss-relay` 默认采用 `RELAY_CLIENT_IP_HEADER=peer`（保守忽略转发头），避免反代仅设置 `X-Real-IP` 时被客户端伪造 `X-Forwarded-For` 绕过限频。若需按真实客户端 IP 限频，请显式设置 `RELAY_CLIENT_IP_HEADER=x-real-ip` 或 `RELAY_CLIENT_IP_HEADER=x-forwarded-for`；转发头仅在来路为本机回环（`127.0.0.1` / `::1`）或 `RELAY_TRUSTED_PROXIES` 时生效，且边缘反代必须**覆写**对应请求头，切勿透传或盲目拼接：

### Nginx（边缘 HTTPS 终结）

```nginx
location / {
    proxy_pass http://127.0.0.1:39780;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header Host $host;
    # 边缘反代请直接覆写为 $remote_addr（勿使用 $proxy_add_x_forwarded_for）
    proxy_set_header X-Forwarded-For $remote_addr;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_read_timeout 120s;
    proxy_send_timeout 120s;
    proxy_buffering off;
}
```

> 若 Nginx 前方还有 CDN / 负载均衡，请先在 Nginx 配置 `set_real_ip_from` / `real_ip_header` 剥离可信上游，或将非回环反代 IP 填入 `RELAY_TRUSTED_PROXIES`。

### Caddy（边缘 HTTPS 终结）

```caddyfile
relay.example.com {
    reverse_proxy 127.0.0.1:39780 {
        header_up X-Forwarded-For {remote_host}
        header_up X-Real-IP {remote_host}
    }
}
```

## 环境变量

- `RELAY_ADDR`：监听地址，默认 `127.0.0.1:39780`（建议配合本机 HTTPS 反向代理使用）。
- `RELAY_TOKEN`：生产环境必填，须为至少 24 字节的高熵随机口令；仅携带一致口令的 Hub 可注册。
- `RELAY_TRUSTED_PROXIES`：可选，逗号分隔的非回环可信反向代理 IP 列表，用于读取已声明的转发头进行源 IP 限流（含非法项时启动即报错退出）。
- `RELAY_CLIENT_IP_HEADER`：可选，可信客户端 IP 头模式（默认 `peer`，可选 `x-real-ip` / `x-forwarded-for`），与反代覆写的头保持一致即可杜绝伪造绕过。
- `RELAY_ALLOW_ANONYMOUS`：仅本地调试可设为 `1`，切勿在公网开启。
