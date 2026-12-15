# scripts

部署、发版验货与中继运维脚本（均由根目录 `Makefile` 统一收纳调用）：

- `deploy-wss-relay.sh`：全新 Linux 服务器首次一键部署 `mesh-wss-relay` 与 Caddy 自动 HTTPS。
- `relay-ops.sh`：云端中继日常运维（`make relay-status` / `make relay-upgrade` / `make relay-harden`）。
- `make-update-manifest.mjs`：根据打包产物与签名生成自动更新清单 `latest.json`。
- `verify-release.mjs`：发版后自动校验全部产物齐全、下载链接可达与内置公钥真实验签（`make release-verify`）。
