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

3. Reverse-proxy your HTTPS domain to `127.0.0.1:39780` with WebSocket upgrade enabled.
4. Paste `wss://your-domain?token=your-random-token` into **Settings → Network → Remote Relay URL**.

## Environment Variables

- `RELAY_ADDR`: listen address (default `127.0.0.1:39780`; keep behind a local HTTPS reverse proxy).
- `RELAY_TOKEN`: required in production (at least 24 bytes of high-entropy random secret); only Hubs presenting the matching token may register.
- `RELAY_TRUSTED_PROXIES`: optional comma-separated list of trusted reverse-proxy IPs whose `X-Forwarded-For` / `X-Real-IP` headers are honored for rate limiting.
- `RELAY_ALLOW_ANONYMOUS`: set to `1` for local debugging only; never enable on a public host.

---

# WSS 盲转中继服务（`mesh-wss-relay`）

单文件可独立部署的远程中继程序，用于手机和电脑不在同一局域网（如外出 4G/5G）时加密连通 Hub。

- **盲转零落盘**：仅在 Hub 与 Link 之间原样转发 Noise 端到端加密帧，不存业务消息、无需数据库或账号。
- **预编译产物**：每次 GitHub Release 自动发布 `mesh-wss-relay-vX.Y.Z-linux-x86_64.tar.gz` 及 `.sha256`（其他架构可直接 `cargo build --release -p mesh-wss-relay`）。

## 部署步骤

1. 从 [GitHub Releases](https://github.com/wendadawen/MeshAgent/releases) 下载对应版本或自行编译。
2. 设置监听地址与随机口令启动（可用 `systemd` / Docker 托管）：

```bash
RELAY_ADDR=127.0.0.1:39780 RELAY_TOKEN="你的随机口令" ./mesh-wss-relay
```

3. 用 Nginx / Caddy 为域名配置 HTTPS（开启 WebSocket 升级），反代到 `127.0.0.1:39780`。
4. 将 `wss://你的域名?token=你的随机口令` 填入桌面端「设置 → 网络 → 远程中继地址」保存即可。

## 环境变量

- `RELAY_ADDR`：监听地址，默认 `127.0.0.1:39780`（建议配合本机 HTTPS 反向代理使用）。
- `RELAY_TOKEN`：生产环境必填，须为至少 24 字节的高熵随机口令；仅携带一致口令的 Hub 可注册。
- `RELAY_TRUSTED_PROXIES`：可选，逗号分隔的可信反向代理 IP 列表，用于读取 `X-Forwarded-For` / `X-Real-IP` 进行源 IP 限流。
- `RELAY_ALLOW_ANONYMOUS`：仅本地调试可设为 `1`，切勿在公网开启。
