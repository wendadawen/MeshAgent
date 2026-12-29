package dev.meshagent.mobile

import android.app.Activity
import android.content.ContentUris
import android.content.ContentValues
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.MediaStore
import android.util.Base64
import android.webkit.MimeTypeMap
import java.io.File
import java.io.FileOutputStream
import java.io.OutputStream
import java.util.Locale
import java.util.UUID
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Android 分片文件下载保存器：
 * Android 10+ 写入 MediaStore `IS_PENDING` 并在完成后原子发布；旧版写应用下载目录 `.part` 并无覆盖重命名。
 */
internal class AndroidFileSaver(
    private val activity: Activity,
) {
    companion object {
        private const val MAX_SAVE_CHUNK_CHARS = 512 * 1024
        private const val MAX_PENDING_SAVES = 8
        private const val MAX_NAME_BYTES = 240
        private const val MAX_FILE_NAME_BYTES = 255
        private const val MAX_EXT_BYTES = 32
        private const val STALE_PENDING_AGE_SECS = 3600L
        private val COMPOUND_EXTS = listOf(
            ".tar.gz",
            ".tar.bz2",
            ".tar.xz",
            ".tar.zst",
            ".tar.lz",
            ".tar.lzma",
            ".tar.sz",
            ".tar.z",
        )
        private val staleCleanedOnce = AtomicBoolean(false)
        private val saveCleanup = Executors.newSingleThreadExecutor { runnable ->
            Thread(runnable, "mesh-save-cleanup").apply { isDaemon = true }
        }
        private val SAFE_MIME_REGEX = Regex("^[a-z0-9.+-]+/[a-z0-9.+-]+$")
    }

    init {
        cleanupStalePendingAsync()
    }

    private class PendingSave(
        val displayName: String,
        val stream: OutputStream,
        val uri: Uri?,
        val file: File?,
        val ioLock: Any = Any(),
        var closed: Boolean = false,
    )

    // 锁序约定：savesLock 仅短暂保护 map 与世代号，严禁在持有 entry.ioLock 时反取 savesLock。
    private val savesLock = Any()
    private val publishLock = Any()
    private var savesGeneration = 0L
    private var destroyed = false
    private val pendingSaves = mutableMapOf<String, PendingSave>()

    fun currentGeneration(): Long = synchronized(savesLock) { savesGeneration }

    fun beginSave(rawName: String?, rawMime: String?, expectedEpoch: Long): String {
        val epoch = synchronized(savesLock) {
            if (destroyed) return "err:页面已关闭"
            if (savesGeneration != expectedEpoch) {
                return "err:页面已重载，下载任务已取消"
            }
            if (pendingSaves.size >= MAX_PENDING_SAVES) {
                return "err:同时进行的下载任务过多，请稍后重试"
            }
            savesGeneration
        }
        val safeName = sanitizeFileName(rawName)
        // Android 10+ MediaStore 拒绝带 `;charset=...` 参数的 MIME 类型，剥离参数并严格校验主/子类型。
        val baseMime = rawMime?.substringBefore(';')?.trim()?.lowercase(Locale.ROOT).orEmpty()
        val safeMime = baseMime
            .takeIf { it != "application/octet-stream" && SAFE_MIME_REGEX.matches(it) }
            ?: MimeTypeMap.getSingleton()
                .getMimeTypeFromExtension(safeName.substringAfterLast('.', "").lowercase(Locale.ROOT))
            ?: "application/octet-stream"
        return try {
            val token = UUID.randomUUID().toString()
            val entry = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                val resolver = activity.contentResolver
                val values = ContentValues().apply {
                    put(MediaStore.Downloads.DISPLAY_NAME, safeName)
                    put(MediaStore.Downloads.MIME_TYPE, safeMime)
                    put(MediaStore.Downloads.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS)
                    put(MediaStore.Downloads.IS_PENDING, 1)
                }
                val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
                    ?: return "err:无法在系统下载目录创建文件"
                val stream = try {
                    resolver.openOutputStream(uri)
                } catch (e: Exception) {
                    resolver.delete(uri, null, null)
                    return "err:打开输出流失败：${e.message ?: "未知错误"}"
                }
                if (stream == null) {
                    resolver.delete(uri, null, null)
                    return "err:无法写入目标文件"
                }
                PendingSave(safeName, stream, uri, null)
            } else {
                val dir = activity.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS)
                    ?: activity.filesDir
                if (!dir.exists()) dir.mkdirs()
                val part = File.createTempFile(".meshagent-download-", ".part", dir)
                val stream = try {
                    FileOutputStream(part)
                } catch (e: Exception) {
                    part.delete()
                    throw e
                }
                PendingSave(safeName, stream, null, part)
            }
            val rejectReason = synchronized(savesLock) {
                when {
                    destroyed -> "err:页面已关闭"
                    savesGeneration != epoch -> "err:页面已重载，下载任务已取消"
                    pendingSaves.size >= MAX_PENDING_SAVES -> "err:同时进行的下载任务过多，请稍后重试"
                    else -> {
                        pendingSaves[token] = entry
                        null
                    }
                }
            }
            if (rejectReason != null) {
                cleanupPendingSave(entry)
                return rejectReason
            }
            "ok:$token"
        } catch (e: Exception) {
            "err:创建下载文件失败：${e.message ?: "未知错误"}"
        }
    }

    fun writeChunk(token: String?, base64Chunk: String?): String {
        val key = token?.trim().orEmpty()
        val entry = synchronized(savesLock) { pendingSaves[key] } ?: return "下载会话不存在或已结束"
        val payload = base64Chunk.orEmpty()
        if (payload.isEmpty()) return ""
        if (payload.length > MAX_SAVE_CHUNK_CHARS) {
            abortSave(key)
            return "下载分片超过大小上限"
        }
        val decoded = try {
            Base64.decode(payload, Base64.DEFAULT)
        } catch (e: Exception) {
            abortSave(key)
            return "写入文件失败：${e.message ?: "未知错误"}"
        }
        var writeError: String? = null
        try {
            synchronized(entry.ioLock) {
                if (entry.closed) return "下载会话不存在或已结束"
                entry.stream.write(decoded)
            }
        } catch (e: Exception) {
            writeError = "写入文件失败：${e.message ?: "未知错误"}"
        }
        if (writeError != null) {
            abortSave(key)
            return writeError
        }
        return ""
    }

    fun finishSave(token: String?): String {
        val key = token?.trim().orEmpty()
        val entry = synchronized(savesLock) { pendingSaves.remove(key) }
            ?: return "err:下载会话不存在或已结束"
        synchronized(entry.ioLock) {
            if (entry.closed) return "err:下载会话不存在或已结束"
            entry.closed = true
            return try {
                entry.stream.flush()
                entry.stream.close()
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q && entry.uri != null) {
                    val doneValues = ContentValues().apply {
                        put(MediaStore.Downloads.IS_PENDING, 0)
                    }
                    if (activity.contentResolver.update(entry.uri, doneValues, null, null) != 1) {
                        throw java.io.IOException("无法发布下载文件")
                    }
                    val actualName = queryDisplayName(entry.uri) ?: entry.displayName
                    "ok:$actualName"
                } else if (entry.file != null) {
                    val target = publishLocalFileNoOverwrite(
                        entry.file,
                        entry.file.parentFile ?: activity.filesDir,
                        entry.displayName,
                    )
                    "ok:${target.name}"
                } else {
                    "ok:${entry.displayName}"
                }
            } catch (e: Exception) {
                cleanupPendingSaveLocked(entry)
                "err:完成文件保存失败：${e.message ?: "未知错误"}"
            }
        }
    }

    fun abortSave(token: String?) {
        val key = token?.trim().orEmpty()
        val entry = synchronized(savesLock) { pendingSaves.remove(key) } ?: return
        cleanupPendingSave(entry)
    }

    /** 取消并清理全部未完成下载（递增世代号防在途创建竞态，用于 WebView 刷新、重建或销毁）。 */
    fun abortAll() {
        val drained = synchronized(savesLock) {
            savesGeneration += 1
            pendingSaves.values.toList().also { pendingSaves.clear() }
        }
        dispatchCleanup(drained)
    }

    fun destroy() {
        val drained = synchronized(savesLock) {
            if (destroyed) return
            destroyed = true
            savesGeneration += 1
            pendingSaves.values.toList().also { pendingSaves.clear() }
        }
        dispatchCleanup(drained)
    }

    private fun dispatchCleanup(drained: List<PendingSave>) {
        // Activity 线程只摘除令牌，不等待文件锁或 MediaStore I/O。
        if (drained.isNotEmpty()) saveCleanup.execute {
            for (entry in drained) cleanupPendingSave(entry)
        }
    }

    /** 进程启动后异步清理一次超过 1 小时的本应用 `IS_PENDING=1` 或 `.part` 遗留残片。 */
    private fun cleanupStalePendingAsync() {
        if (!staleCleanedOnce.compareAndSet(false, true)) return
        val appCtx = activity.applicationContext
        saveCleanup.execute {
            val cutoffSecs = (System.currentTimeMillis() / 1000L) - STALE_PENDING_AGE_SECS
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                try {
                    val resolver = appCtx.contentResolver
                    val queryUri = MediaStore.setIncludePending(MediaStore.Downloads.EXTERNAL_CONTENT_URI)
                    val projection = arrayOf(MediaStore.MediaColumns._ID)
                    val selection =
                        "${MediaStore.Downloads.IS_PENDING} = 1 AND ${MediaStore.MediaColumns.OWNER_PACKAGE_NAME} = ? AND ${MediaStore.MediaColumns.DATE_MODIFIED} < ?"
                    val args = arrayOf(appCtx.packageName, cutoffSecs.toString())
                    val staleIds = mutableListOf<Long>()
                    resolver.query(queryUri, projection, selection, args, null)?.use { cursor ->
                        while (cursor.moveToNext()) staleIds.add(cursor.getLong(0))
                    }
                    for (id in staleIds) {
                        val uri = ContentUris.withAppendedId(MediaStore.Downloads.EXTERNAL_CONTENT_URI, id)
                        try {
                            resolver.delete(uri, null, null)
                        } catch (_: Exception) {
                        }
                    }
                } catch (_: Exception) {
                }
            } else {
                try {
                    val dir = appCtx.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS) ?: appCtx.filesDir
                    val cutoffMs = cutoffSecs * 1000L
                    dir.listFiles()?.forEach { f ->
                        if (f.isFile
                            && f.name.startsWith(".meshagent-download-")
                            && f.name.endsWith(".part")
                            && f.lastModified() in 1 until cutoffMs
                        ) {
                            f.delete()
                        }
                    }
                } catch (_: Exception) {
                }
            }
        }
    }

    private fun queryDisplayName(uri: Uri): String? =
        try {
            activity.contentResolver.query(
                uri,
                arrayOf(MediaStore.MediaColumns.DISPLAY_NAME),
                null,
                null,
                null,
            )?.use { cursor ->
                if (cursor.moveToFirst()) cursor.getString(0)?.takeIf { it.isNotBlank() } else null
            }
        } catch (_: Exception) {
            null
        }

    private fun cleanupPendingSave(entry: PendingSave) {
        synchronized(entry.ioLock) {
            if (entry.closed) return
            entry.closed = true
            cleanupPendingSaveLocked(entry)
        }
    }

    private fun cleanupPendingSaveLocked(entry: PendingSave) {
        try {
            entry.stream.close()
        } catch (_: Exception) {
        }
        if (entry.uri != null) {
            try {
                activity.contentResolver.delete(entry.uri, null, null)
            } catch (_: Exception) {
            }
        }
        if (entry.file != null) {
            try {
                entry.file.delete()
            } catch (_: Exception) {
            }
        }
    }

    private fun utf8ByteLen(codePoint: Int): Int = when {
        codePoint <= 0x7F -> 1
        codePoint <= 0x7FF -> 2
        codePoint <= 0xFFFF -> 3
        else -> 4
    }

    /** 按 UTF-8 字节上限截断并严格对齐码点边界（不拆代理对，与桌面端 `file_saves.rs` 一致）。 */
    private fun truncateUtf8(text: String, maxBytes: Int): String {
        if (maxBytes <= 0 || text.isEmpty()) return ""
        var bytes = 0
        var offset = 0
        while (offset < text.length) {
            val cp = text.codePointAt(offset)
            val cpBytes = utf8ByteLen(cp)
            if (bytes + cpBytes > maxBytes) break
            bytes += cpBytes
            offset += Character.charCount(cp)
        }
        return text.substring(0, offset)
    }

    /** 过滤控制符、Unicode 格式符（含 BiDi 覆写与零宽字符）及路径非法字符，防止伪造扩展名。 */
    private fun isBlockedFileNameChar(cp: Int): Boolean =
        Character.isISOControl(cp)
            || Character.getType(cp) == Character.FORMAT.toInt()
            || cp == 0x00AD
            || cp == 0x061C
            || cp in 0x200B..0x200F
            || cp in 0x2028..0x202F
            || cp in 0x2060..0x2069
            || cp == 0xFEFF
            || (cp < 128 && cp.toChar() in "/\\:*?\"<>|")

    private fun sanitizeFileName(raw: String?): String {
        val base = raw
            ?.replace('\\', '/')
            ?.trimEnd('/')
            ?.substringAfterLast('/')
            ?.trim()
            .orEmpty()
        val cleaned = buildString {
            var offset = 0
            while (offset < base.length) {
                val cp = base.codePointAt(offset)
                offset += Character.charCount(cp)
                if (isBlockedFileNameChar(cp)) continue
                appendCodePoint(cp)
            }
        }.trim { it == '.' || it.isWhitespace() }
        if (cleaned.isEmpty()) return "download"
        if (cleaned.toByteArray(Charsets.UTF_8).size <= MAX_NAME_BYTES) return cleaned
        val dot = cleaned.lastIndexOf('.')
        if (dot in 1 until cleaned.length - 1) {
            val ext = truncateUtf8(cleaned.substring(dot), MAX_EXT_BYTES)
            val extBytes = ext.toByteArray(Charsets.UTF_8).size
            val stem = truncateUtf8(
                cleaned.substring(0, dot),
                (MAX_NAME_BYTES - extBytes).coerceAtLeast(1),
            ).trimEnd { it == '.' || it.isWhitespace() }
            return "$stem$ext".trim { it == '.' || it.isWhitespace() }.ifEmpty { "download" }
        }
        return truncateUtf8(cleaned, MAX_NAME_BYTES)
            .trimEnd { it == '.' || it.isWhitespace() }
            .ifEmpty { "download" }
    }

    private fun splitStemExt(name: String): Pair<String, String> {
        val lower = name.lowercase(Locale.ROOT)
        for (ext in COMPOUND_EXTS) {
            if (name.length > ext.length && lower.endsWith(ext)) {
                val split = name.length - ext.length
                return name.substring(0, split) to name.substring(split)
            }
        }
        val dot = name.lastIndexOf('.')
        return if (dot > 0) name.substring(0, dot) to name.substring(dot) else name to ""
    }

    private fun buildBoundedCandidate(stem: String, suffix: String, ext: String): String {
        val fixedBytes = suffix.toByteArray(Charsets.UTF_8).size + ext.toByteArray(Charsets.UTF_8).size
        val maxStemBytes = (MAX_FILE_NAME_BYTES - fixedBytes).coerceAtLeast(1)
        val boundedStem = truncateUtf8(stem, maxStemBytes)
            .trimEnd { it == '.' || it.isWhitespace() }
            .ifEmpty { "download" }
        val candidate = "$boundedStem$suffix$ext"
        return if (candidate.toByteArray(Charsets.UTF_8).size <= MAX_FILE_NAME_BYTES) {
            candidate
        } else {
            truncateUtf8(candidate, MAX_FILE_NAME_BYTES)
                .trimEnd { it == '.' || it.isWhitespace() }
                .ifEmpty { "download" }
        }
    }

    private fun publishLocalFileNoOverwrite(part: File, dir: File, name: String): File {
        val (stem, ext) = splitStemExt(name)
        synchronized(publishLock) {
            for (i in 0..999) {
                val suffix = if (i == 0) "" else " ($i)"
                val candidate = buildBoundedCandidate(stem, suffix, ext)
                val target = File(dir, candidate)
                // createNewFile 对应 O_CREAT | O_EXCL，原子抢占新文件名避免覆盖已有文件。
                if (!target.createNewFile()) continue
                if (part.renameTo(target)) return target
                target.delete()
                throw java.io.IOException("无法发布下载文件")
            }
            val fallback = File(dir, buildBoundedCandidate(stem, "_${System.currentTimeMillis()}", ext))
            if (!fallback.createNewFile()) throw java.io.IOException("同名文件过多")
            if (part.renameTo(fallback)) return fallback
            fallback.delete()
            throw java.io.IOException("无法发布下载文件")
        }
    }
}
