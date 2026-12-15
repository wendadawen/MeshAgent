# scripts

部署与发版辅助脚本：

- `deploy-wss-relay.sh`：Linux 服务器一键部署与安全热更新 `mesh-wss-relay`（含 SHA-256 校验、原子替换、探活失败自动回滚与可选 Caddy 自动 HTTPS）。
- `make-update-manifest.mjs`：根据打包产物与签名生成应用内自动更新清单 `latest.json`。
- `verify-release.mjs`：云端发版后自动校验全部产物齐全、下载链接可达与内置公钥验签。
