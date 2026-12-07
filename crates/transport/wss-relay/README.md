# WSS 盲转中继服务（`mesh-wss-relay`）

单文件可独立部署的远程中继程序，用于手机和电脑不在同一局域网（例如外出 4G/5G）时加密连通 Hub。

## 工作方式

- 只在 Hub 与 Link 之间原样转发 Noise 端到端加密帧，不保存任何业务消息，也看不到明文内容。
- 零数据库、零账号体系，资源占用极低，任意国内入门云服务器 + 域名 HTTPS 即可运行。
- 每个正式 Release 均自动发布预编译 `mesh-wss-relay-vX.Y.Z-linux-x86_64.tar.gz` 及 `.sha256` 校验文件。

## 一键部署（Ubuntu / Debian + Caddy 自动 HTTPS）

先将域名 A 记录解析到云服务器公网 IP，并放行防火墙 `80` / `443` 端口，再在服务器上执行：

```bash
curl -fsSL https://raw.githubusercontent.com/wendadawen/MeshAgent/main/scripts/deploy-wss-relay.sh -o deploy-wss-relay.sh
sudo DOMAIN=relay.example.com bash deploy-wss-relay.sh
```

脚本会自动完成：
1. 从 GitHub Releases 下载最新 `mesh-wss-relay` 并校验 SHA-256；
2. 生成随机 `RELAY_TOKEN`（也可通过环境变量自指定）并配置为 `systemd` 常驻服务（仅监听 `127.0.0.1:39780`）；
3. 安装并配置 Caddy 自动申请 HTTPS 证书并反代至本机中继端口；
4. 输出可直接粘贴到 MeshAgent「设置 → 网络 → 远程中继地址」的完整地址 `wss://relay.example.com?token=...`。

如需仅部署中继（自行使用 Nginx / 负载均衡做 HTTPS 反代），可加 `--no-caddy` 参数；如在 ARM64 等其它架构上部署，可先 `cargo build --release -p mesh-wss-relay` 再通过 `--local-bin` 传入二进制路径。

## 环境变量

- `RELAY_ADDR`：监听地址，默认 `0.0.0.0:39780`（配合本机反向代理推荐 `127.0.0.1:39780`）。
- `RELAY_TOKEN`：注册口令（公网部署必填）；只有携带相同口令的 Hub 才能注册到本中继。
- `RELAY_ALLOW_ANONYMOUS`：仅限本地匿名调试设为 `1`，切勿在公网开启。
