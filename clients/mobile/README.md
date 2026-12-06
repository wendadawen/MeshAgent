# 移动端客户端

手机端（Android / iOS）原生外壳，与电脑端 100% 共用 `clients/ui` 界面与 `crates/connector` 连接引擎。

- 通过局域网直连或 WSS 加密中继控制电脑上的 Hub，不在手机本机运行 Hub 后台。
- 安装包通过 `.github/workflows/android.yml` 在云端自动打包 Android APK。
