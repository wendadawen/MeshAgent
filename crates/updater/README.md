# mesh-updater

桌面端与移动端共享的应用内更新核心引擎，默认特性为空（`default = []`），按端显式开启 `desktop` 或 `android` 特性（二者均会启用共享 `http` 特性）：

- `mirror.rs` / `mirror_url.rs`（默认）：内置国内加速镜像、自定义镜像校验与 SSRF 黑名单、GitHub 仓库白名单、逐源探测状态机（`probe_check_attempts` / `ProbeOutcome`）、检查/下载候选路由与配置持久化；
- `state.rs`（默认）：跨端共享的更新状态机容器（`UpdaterCore`）、原子条件发布（`publish_if`）、有界操作互斥锁、桥接事件载荷与配置校验落盘；
- `util.rs`（默认）：SemVer 2.0.0 严格解析比较、进度百分比计算与原子 JSON 落盘；
- `http.rs`（`http` 特性）：桌面端与移动端共享的受控 HTTPS 客户端、共享 `rustls` 配置缓存、重定向主机白名单与有界读取工具；
- `verify.rs`（`http` 特性）：minisign 清单/流式预哈希验签与（`android` 特性下的）SHA-256 文件完整性校验；
- `desktop.rs`（`desktop` 特性）：桌面端更新清单 `latest.json` 与 `latest.json.sig` 拉取验签、归档流式预哈希 minisign 下载、取消清理守卫与本地缓存复验；
- `install_record.rs`（`desktop` 特性）：桌面端安装尝试持久化、防失败循环抑制守卫与重启恢复同机 Hub 一次性标记；
- `android.rs`（`android` 特性）：Android 更新清单拉取验签、重定向主机锁定、有界流式下载与旧 APK 清理。
