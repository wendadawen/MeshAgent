# 移动端构建脚本

存放 Android 原生工程初始化后的自动化补丁脚本与单元测试：

- `patch-android-manifest.mjs`：注入相机/通知/安装权限、全面屏安全区与键盘适配、返回键拦截、APK 更新器与 FileProvider
- `patch-android-manifest.test.mjs`：验证注入逻辑的完整性与幂等性
