# WSS 盲转中继服务（`mesh-wss-relay`）

单文件可独立部署的远程中继程序，用于手机和电脑不在同一局域网（例如外出 4G/5G）时加密连通 Hub。

## 工作方式

- 只在 Hub 与 Link 之间原样转发 Noise 端到端加密帧，不保存任何业务消息，也看不到明文内容。
- 零数据库、零账号体系，资源占用极低，任意国内入门云服务器 + 域名 HTTPS 即可运行。
- 每个正式 Release 均自动发布预编译 `mesh-wss-relay-vX.Y.Z-linux-x86_64.tar.gz` 及 `.sha256` 校验文件。

## 部署方式

1. 从 [GitHub Releases](https://github.com/wendadawen/MeshAgent/releases) 下载对应版本的 `mesh-wss-relay-vX.Y.Z-linux-x86_64.tar.gz` 并解压（其他架构可直接 `cargo build --release -p mesh-wss-relay` 编译）。
2. 设置监听地址与随机口令启动程序（可按服务器习惯用 `systemd`、Docker 等托管）：

```bash
RELAY_ADDR=127.0.0.1:39780 RELAY_TOKEN="你的随机口令" ./mesh-wss-relay
```

3. 用你自己的 Nginx / Caddy 为域名配置 HTTPS（支持 WebSocket 升级），反代到 `127.0.0.1:39780`。
4. 将 `wss://你的域名?token=你的随机口令` 填入桌面端「设置 → 网络 → 远程中继地址」保存即可。

## 环境变量

- `RELAY_ADDR`：监听地址，默认 `0.0.0.0:39780`（配合本机反向代理推荐 `127.0.0.1:39780`）。
- `RELAY_TOKEN`：注册口令（公网部署必填）；只有携带相同口令的 Hub 才能注册到本中继。
- `RELAY_ALLOW_ANONYMOUS`：仅限本地匿名调试设为 `1`，切勿在公网开启。
