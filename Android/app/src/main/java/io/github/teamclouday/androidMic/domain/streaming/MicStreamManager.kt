package io.github.teamclouday.androidMic.domain.streaming

import android.content.Context
import android.os.Messenger
import io.github.teamclouday.androidMic.Mode
import io.github.teamclouday.androidMic.domain.service.AudioPacket
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.flow.Flow

// manage streaming data
class MicStreamManager(
    ctx: Context,
    scope: CoroutineScope,
    val mode: Mode,
    ip: String?,
    port: Int?,
    /** 持久化手机 UUID；PC 目标锁定用它区分两台手机。 */
    clientId: String = "",
    clientName: String = "",
) {

    private var streamer: Streamer = when (mode) {
        Mode.WIFI -> {
            TcpStreamer.wifi(ctx, scope, ip!!, port!!, clientId, clientName)
        }

        Mode.ADB -> {
            TcpStreamer.adb(scope, port!!, clientId, clientName)
        }

        // Loopback tunnel first, configured LAN address as the fallback; a
        // blank LAN address is the documented USB-only state.
        Mode.AUTO -> {
            TcpStreamer.auto(scope, ip, port!!, clientId, clientName)
        }

        Mode.USB -> {
            UsbStreamer(ctx, scope)
        }

        Mode.UDP -> {
            UdpStreamer(scope, ip!!, port!!)
        }
    }


    companion object {
        const val STREAM_DELAY = 1L
    }

    fun connect(): Boolean {
        return streamer.connect()
    }

    fun start(audioStream: Flow<AudioPacket>, tx: Messenger) {
        streamer.start(audioStream, tx)
    }

    fun setCaptureListener(listener: CaptureListener) {
        streamer.setCaptureListener(listener)
    }

    /** 更新 PC 为本机分配的 loopback 端口（下一次重连生效）。 */
    fun updatePort(port: Int) {
        streamer.updatePort(port)
    }

    fun stop() {
        streamer.disconnect()
    }

    // should not call any methods after calling
    fun shutdown() {
        streamer.shutdown()
    }

    fun getInfo(): String {
        return "[Streaming Mode] ${mode.name}\n${streamer.getInfo()}"
    }

    fun isConnected(): Boolean {
        return streamer.isAlive()
    }
}