package io.github.teamclouday.androidMic.update

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.security.MessageDigest

class ReleaseManifestTest {

    private val validJson = """
        {
          "version": "2.2.14",
          "versionCode": 20214,
          "publishedAt": "2026-12-03T08:00:00Z",
          "assets": {
            "android": {
              "name": "AndroidMic_2.2.14.apk",
              "sha256": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
            },
            "windows": {
              "name": "android-mic_2.2.14_x64-setup.exe",
              "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            }
          }
        }
    """.trimIndent()

    @Test
    fun parsesAndroidAssetAndNormalizesSha() {
        val manifest = parseManifest(validJson)

        assertEquals("2.2.14", manifest.version)
        assertEquals(20214, manifest.versionCode)
        assertEquals("AndroidMic_2.2.14.apk", manifest.android.name)
        assertEquals("a".repeat(64), manifest.android.sha256)
    }

    @Test
    fun acceptsVPrefixedVersionAndDerivesVersionCode() {
        val json = validJson
            .replace("\"version\": \"2.2.14\"", "\"version\": \"v2.2.14\"")
            .replace("\"versionCode\": 20214,", "")

        val manifest = parseManifest(json)

        assertEquals("2.2.14", manifest.version)
        assertEquals(20214, manifest.versionCode)
    }

    @Test
    fun rejectsPrereleaseVersion() {
        val json = validJson.replace("\"version\": \"2.2.14\"", "\"version\": \"2.2.14-beta.1\"")

        assertThrows(IllegalArgumentException::class.java) { parseManifest(json) }
    }

    @Test
    fun rejectsManifestWithoutAndroidAsset() {
        val json = """
            {
              "version": "2.2.14",
              "assets": {
                "windows": {"name": "setup.exe", "sha256": "${"0".repeat(64)}"}
              }
            }
        """.trimIndent()

        assertThrows(IllegalArgumentException::class.java) { parseManifest(json) }
    }

    @Test
    fun rejectsUnsafeAssetNames() {
        for (name in listOf("../update.apk", "sub/update.apk", "sub\\\\update.apk", "update.msi", ".apk")) {
            val json = validJson.replace("AndroidMic_2.2.14.apk", name)
            assertThrows("should reject $name", IllegalArgumentException::class.java) {
                parseManifest(json)
            }
        }
    }

    @Test
    fun rejectsInvalidSha256() {
        val json = validJson.replace("A".repeat(64), "not-a-sha")

        assertThrows(IllegalArgumentException::class.java) { parseManifest(json) }
    }

    @Test
    fun derivesVersionCodeFromSemver() {
        assertEquals(20213, versionCodeFromName("2.2.13"))
        assertEquals(20214, versionCodeFromName("v2.2.14"))
        assertEquals(30000, versionCodeFromName("3.0.0"))
        assertNull(versionCodeFromName("2.2"))
        assertNull(versionCodeFromName("2.2.x"))
    }

    @Test
    fun comparesVersionCodeStrictly() {
        assertTrue(isNewerVersion(20214, 20213L))
        // 同版本不算更新，避免重复下载同一个 APK。
        assertFalse(isNewerVersion(20213, 20213L))
        assertFalse(isNewerVersion(20213, 20214L))
        // 已安装版本用 Long 保存，远端 Int 不能溢出比较。
        assertFalse(isNewerVersion(20213, 2_147_483_648L))
    }

    @Test
    fun sha256HexMatchesKnownVector() {
        val digest = MessageDigest.getInstance("SHA-256").digest("abc".toByteArray())

        assertEquals(
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            digest.toHex(),
        )
    }
}
