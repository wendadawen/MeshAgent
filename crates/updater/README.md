# mesh-updater

桌面端与移动端共享的应用内更新核心引擎：

- `mirror.rs`：内置国内加速镜像、自定义镜像校验、GitHub 主机白名单、检查/下载候选路由与配置持久化；
- `verify.rs`：minisign 清单验签、含预发布版本的 semver 比较与 SHA-256 校验；
- `android.rs`：Android 更新清单拉取验签、重定向主机锁定、有界流式下载、旧 APK 清理。
