package io.github.teamclouday.androidMic.update

import android.content.Context
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.os.Build
import android.util.Log
import androidx.core.content.FileProvider
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.URL
import java.net.URLEncoder
import java.security.MessageDigest

private const val TAG = "AppUpdater"
private const val MANIFEST_URL =
    "https://github.com/ID-VerNe/AndroidMic/releases/latest/download/latest.json"
private const val ASSET_BASE_URL =
    "https://github.com/ID-VerNe/AndroidMic/releases/latest/download/"
private const val CONNECT_TIMEOUT_MS = 15_000
private const val READ_TIMEOUT_MS = 30_000
private const val MANIFEST_MAX_BYTES = 256 * 1024
private const val APK_MAX_BYTES = 200L * 1024 * 1024
private const val APK_MIME_TYPE = "application/vnd.android.package-archive"

/** 设置页展示的更新阶段。 */
sealed interface UpdatePhase {
    data object Idle : UpdatePhase
    data object Checking : UpdatePhase
    data object UpToDate : UpdatePhase
    data class Available(val manifest: ReleaseManifest) : UpdatePhase
    data class Downloading(val version: String) : UpdatePhase
    data class Ready(val version: String, val apk: File) : UpdatePhase
    data class Failed(val message: String) : UpdatePhase
}

/**
 * Android 端更新检查、下载与安装。
 *
 * 与 Windows 端共用 GitHub Release 里的 `latest.json`，不依赖 GitHub API。
 * 只在正式渠道启用；debug / nightly 由 [isSupportedChannel] 排除。
 */
object AppUpdater {

    sealed interface CheckResult {
        data class Available(val manifest: ReleaseManifest) : CheckResult
        data object UpToDate : CheckResult
        data class Failed(val message: String) : CheckResult
    }

    sealed interface DownloadResult {
        data class Ready(val version: String, val apk: File) : DownloadResult
        data class Failed(val message: String) : DownloadResult
    }

    /** debug 构建和 `.nightly` 包不参与正式版更新。 */
    fun isSupportedChannel(context: Context): Boolean {
        val debuggable =
            (context.applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE) != 0
        return !debuggable && !context.packageName.endsWith(".nightly")
    }

    suspend fun check(context: Context): CheckResult = withContext(Dispatchers.IO) {
        try {
            val installedCode = installedVersionCode(context)
            val manifest = parseManifest(fetchText(MANIFEST_URL, MANIFEST_MAX_BYTES))
            if (isNewerVersion(manifest.versionCode, installedCode)) {
                CheckResult.Available(manifest)
            } else {
                CheckResult.UpToDate
            }
        } catch (e: Exception) {
            Log.w(TAG, "update check failed: ${e.message}")
            CheckResult.Failed(e.message ?: "检查更新失败")
        }
    }

    /** 下载并校验 APK；只有哈希通过才返回可安装文件。 */
    suspend fun download(context: Context, manifest: ReleaseManifest): DownloadResult =
        withContext(Dispatchers.IO) {
            try {
                val dir = File(context.cacheDir, "updates")
                if (!dir.exists() && !dir.mkdirs()) {
                    throw IOException("无法创建更新目录")
                }
                // 上一轮中断留下的临时文件和旧版本 APK
                dir.listFiles { file ->
                    file.name.endsWith(".part") ||
                        (file.extension.equals("apk", ignoreCase = true) &&
                            file.name != manifest.android.name)
                }?.forEach { it.delete() }

                val encodedName = URLEncoder.encode(manifest.android.name, "UTF-8")
                    .replace("+", "%20")
                val apk = downloadTo(ASSET_BASE_URL + encodedName, manifest.android, dir)
                DownloadResult.Ready(manifest.version, apk)
            } catch (e: Exception) {
                Log.w(TAG, "update download failed: ${e.message}")
                DownloadResult.Failed(e.message ?: "下载更新失败")
            }
        }

    /** 拉起系统安装器；失败返回 false。 */
    fun install(context: Context, apk: File): Boolean {
        if (!apk.exists()) {
            Log.w(TAG, "apk missing: ${apk.absolutePath}")
            return false
        }
        return try {
            val uri = FileProvider.getUriForFile(
                context,
                "${context.packageName}.fileprovider",
                apk,
            )
            val intent = Intent(Intent.ACTION_VIEW).apply {
                setDataAndType(uri, APK_MIME_TYPE)
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            context.startActivity(intent)
            true
        } catch (e: Exception) {
            Log.e(TAG, "failed to launch installer", e)
            false
        }
    }

    private fun installedVersionCode(context: Context): Long {
        val packageInfo = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            context.packageManager.getPackageInfo(
                context.packageName,
                PackageManager.PackageInfoFlags.of(0),
            )
        } else {
            @Suppress("DEPRECATION")
            context.packageManager.getPackageInfo(context.packageName, 0)
        }
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            packageInfo.longVersionCode
        } else {
            @Suppress("DEPRECATION")
            packageInfo.versionCode.toLong()
        }
    }

    private fun fetchText(url: String, maxBytes: Int): String {
        val connection = openConnection(url)
        try {
            val code = connection.responseCode
            if (code == HttpURLConnection.HTTP_NOT_FOUND) {
                throw IOException("latest.json 不存在（发布流程尚未生成）")
            }
            if (code !in 200..299) {
                throw IOException("HTTP $code")
            }
            val bytes = connection.inputStream.use { it.readAtMost(maxBytes) }
            return bytes.toString(Charsets.UTF_8)
        } finally {
            connection.disconnect()
        }
    }

    internal fun downloadTo(url: String, asset: ReleaseAsset, dir: File): File {
        // 清单解析已经校验过，这里再挡一次，避免内部调用绕过校验。
        if (!isBareApkName(asset.name)) {
            throw IOException("APK 文件名无效：${asset.name}")
        }

        val part = File(dir, "${asset.name}.part")
        val target = File(dir, asset.name)
        val digest = MessageDigest.getInstance("SHA-256")

        try {
            val connection = openConnection(url)
            try {
                val code = connection.responseCode
                if (code !in 200..299) {
                    throw IOException("HTTP $code")
                }
                connection.inputStream.use { input ->
                    FileOutputStream(part).use { output ->
                        val buffer = ByteArray(64 * 1024)
                        var total = 0L
                        while (true) {
                            val read = input.read(buffer)
                            if (read < 0) break
                            total += read
                            if (total > APK_MAX_BYTES) {
                                throw IOException("安装包过大")
                            }
                            output.write(buffer, 0, read)
                            digest.update(buffer, 0, read)
                        }
                    }
                }
            } finally {
                connection.disconnect()
            }

            val actual = digest.digest().toHex()
            if (actual != asset.sha256) {
                throw IOException("SHA256 不匹配")
            }

            if (target.exists() && !target.delete()) {
                throw IOException("无法替换旧安装包")
            }
            if (!part.renameTo(target)) {
                throw IOException("保存安装包失败")
            }
            return target
        } catch (e: Exception) {
            part.delete()
            throw e
        }
    }

    private fun openConnection(url: String): HttpURLConnection {
        return (URL(url).openConnection() as HttpURLConnection).apply {
            connectTimeout = CONNECT_TIMEOUT_MS
            readTimeout = READ_TIMEOUT_MS
            instanceFollowRedirects = true
            setRequestProperty("User-Agent", "AndroidMic-Android")
        }
    }

    private fun InputStream.readAtMost(maxBytes: Int): ByteArray {
        val output = ByteArrayOutputStream()
        val buffer = ByteArray(8 * 1024)
        while (true) {
            val read = read(buffer)
            if (read < 0) break
            output.write(buffer, 0, read)
            if (output.size() > maxBytes) {
                throw IOException("响应过大")
            }
        }
        return output.toByteArray()
    }
}

/** 小写十六进制 SHA256，测试和下载校验共用。 */
internal fun ByteArray.toHex(): String {
    return joinToString("") { "%02x".format(it.toInt() and 0xff) }
}
