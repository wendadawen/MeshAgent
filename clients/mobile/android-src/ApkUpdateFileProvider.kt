package dev.meshagent.mobile

import androidx.core.content.FileProvider

/** 独立的文件提供器，避免更新 APK 的 authority 与 Tauri 内置 FileProvider 冲突。 */
class ApkUpdateFileProvider : FileProvider()
