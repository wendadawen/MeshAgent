# Android 原生扩展代码

在执行 `tauri android init` 生成 Android 工程后，由 `clients/mobile/scripts/patch-android-manifest.mjs` 自动注入到原生项目中：

- `ApkUpdater.kt`：Android 应用内更新器（国内镜像加速、SHA-256 校验、调起系统安装器覆盖升级、启动自动清理旧安装包）
- `ApkUpdateFileProvider.kt` / `apk_update_paths.xml`：独立 FileProvider，避免与 Tauri 内置路径冲突
- `AndroidHostBridge.kt`：相机、Android 13+ 通知权限与前台保活控制桥接
- `KeepAliveService.kt` / `ic_stat_meshagent.xml`：前台保活服务与通知状态栏图标，切后台/息屏时维持 Hub 长连接
