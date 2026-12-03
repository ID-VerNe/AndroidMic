package io.github.teamclouday.androidMic.update

import org.json.JSONObject

/** 发布清单里的单个资产。 */
data class ReleaseAsset(val name: String, val sha256: String)

/**
 * `latest.json` 中 Android 端需要的字段。
 *
 * Windows 资产不在这里解析：手机端只需要自己的 APK。
 */
data class ReleaseManifest(
    val version: String,
    val versionCode: Int,
    val android: ReleaseAsset,
)

private val VERSION_PATTERN = Regex("""^(\d+)\.(\d+)\.(\d+)$""")
private val SHA256_PATTERN = Regex("^[0-9a-f]{64}$")

/**
 * 解析并校验 `latest.json`。
 *
 * 只接受正式版三段式版本号；APK 名必须是纯文件名且以 `.apk` 结尾；
 * SHA256 必须是 64 位十六进制。
 */
fun parseManifest(raw: String): ReleaseManifest {
    val root = JSONObject(raw)

    val version = root.optString("version").trim()
        .removePrefix("v")
        .removePrefix("V")
    require(VERSION_PATTERN.matches(version)) { "版本号无效：$version" }

    val assets = root.optJSONObject("assets")
        ?: throw IllegalArgumentException("latest.json 缺少 assets")
    val android = assets.optJSONObject("android")
        ?: throw IllegalArgumentException("latest.json 未提供 Android 安装包")

    val name = android.optString("name").trim()
    require(isBareApkName(name)) { "APK 文件名无效：$name" }

    val sha256 = android.optString("sha256").trim().lowercase()
    require(SHA256_PATTERN.matches(sha256)) { "SHA256 必须是 64 位十六进制" }

    val versionCode = if (root.has("versionCode")) {
        root.optInt("versionCode", 0)
    } else {
        versionCodeFromName(version) ?: 0
    }
    require(versionCode > 0) { "versionCode 无效" }

    return ReleaseManifest(
        version = version,
        versionCode = versionCode,
        android = ReleaseAsset(name = name, sha256 = sha256),
    )
}

/** 按 `major * 10000 + minor * 100 + patch` 计算 versionCode。 */
fun versionCodeFromName(version: String): Int? {
    val normalized = version.trim().removePrefix("v").removePrefix("V")
    val match = VERSION_PATTERN.matchEntire(normalized) ?: return null
    val (major, minor, patch) = match.destructured

    val majorValue = major.toLongOrNull() ?: return null
    val minorValue = minor.toLongOrNull() ?: return null
    val patchValue = patch.toLongOrNull() ?: return null

    val code = majorValue * 10_000 + minorValue * 100 + patchValue
    return code.takeIf { it in 1..Int.MAX_VALUE.toLong() }?.toInt()
}

/** 远端 versionCode 必须严格大于已安装版本。 */
fun isNewerVersion(remoteCode: Int, installedCode: Long): Boolean {
    return remoteCode.toLong() > installedCode
}

/** 资产名只能是纯文件名，避免路径穿越。 */
fun isBareApkName(name: String): Boolean {
    if (name.isEmpty() || name == "." || name == "..") return false
    if (name.any { it == '/' || it == '\\' || it == ':' || it.isISOControl() }) return false
    return name.length > ".apk".length && name.endsWith(".apk", ignoreCase = true)
}
