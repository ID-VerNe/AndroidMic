package io.github.teamclouday.androidMic.update

import com.sun.net.httpserver.HttpServer
import org.junit.After
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.File
import java.io.IOException
import java.net.InetSocketAddress
import java.security.MessageDigest

class AppUpdaterDownloadTest {

    @get:Rule
    val temporaryFolder = TemporaryFolder()

    private var server: HttpServer? = null

    @After
    fun stopServer() {
        server?.stop(0)
    }

    private fun serve(body: ByteArray): String {
        val httpServer = HttpServer.create(InetSocketAddress("127.0.0.1", 0), 0)
        httpServer.createContext("/") { exchange ->
            exchange.sendResponseHeaders(200, body.size.toLong())
            exchange.responseBody.use { it.write(body) }
        }
        httpServer.start()
        server = httpServer
        return "http://127.0.0.1:${httpServer.address.port}/AndroidMic.apk"
    }

    @Test
    fun downloadsAndVerifiesSha256() {
        val payload = "fake apk bytes".toByteArray()
        val url = serve(payload)
        val sha = MessageDigest.getInstance("SHA-256").digest(payload).toHex()
        val dir = temporaryFolder.newFolder("updates")

        val apk = AppUpdater.downloadTo(
            url,
            ReleaseAsset(name = "AndroidMic.apk", sha256 = sha),
            dir,
        )

        assertArrayEquals(payload, apk.readBytes())
        assertFalse(File(dir, "AndroidMic.apk.part").exists())
    }

    @Test
    fun rejectsMismatchedSha256AndRemovesPartialFile() {
        val url = serve("tampered".toByteArray())
        val dir = temporaryFolder.newFolder("updates-bad")
        val asset = ReleaseAsset(name = "AndroidMic.apk", sha256 = "0".repeat(64))

        val error = assertThrows(IOException::class.java) {
            AppUpdater.downloadTo(url, asset, dir)
        }

        assertTrue(error.message.orEmpty().contains("SHA256"))
        assertFalse(File(dir, "AndroidMic.apk").exists())
        assertFalse(File(dir, "AndroidMic.apk.part").exists())
    }
}
