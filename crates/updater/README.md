# mesh-updater

桌面端与移动端共享的应用内更新核心引擎，默认特性为空（`default = []`），按端显式开启 `desktop` 或 `android` 特性：

- `mirror.rs`（默认）：内置国内加速镜像、自定义镜像校验、GitHub 仓库白名单、逐源探测状态机（`probe_check_attempts` / `ProbeOutcome`）、检查/下载候选路由与配置持久化；
- `state.rs`（默认）：跨端共享的更新状态机容器（`UpdaterCore`）、有界操作互斥锁、桥接事件载荷与配置校验落盘；
- `util.rs`（默认）：SemVer 2.0.0 严格解析比较、进度百分比计算与原子 JSON 落盘；
- `install_record.rs`（`desktop` 特性）：桌面端安装尝试持久化、防失败循环抑制守卫与重启恢复同机 Hub 一次性标记；
- `verify.rs`（`android` 特性）：minisign 清单验签与 SHA-256 格式校验；
- `android.rs`（`android` 特性）：Android 更新清单拉取验签、重定向主机锁定、有界流式下载与旧 APK 清理。
