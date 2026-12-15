# scripts

部署、发版验货与中继运维辅助脚本：

- `deploy-wss-relay.sh`：全新 Linux 服务器首次一键部署 `mesh-wss-relay` 与 Caddy 自动 HTTPS。
- `relay-ops.sh`：通用中继运维脚本（状态查看 / 安全热更新 / 配置崩溃自启与日志轮转）。
- `make-update-manifest.mjs`：根据打包产物与签名生成自动更新清单 `latest.json`。
- `verify-release.mjs`：云端发版后自动校验产物齐全、下载链接可达与内置公钥验签。
