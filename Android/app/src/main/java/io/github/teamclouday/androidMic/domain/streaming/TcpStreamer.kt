package io.github.teamclouday.androidMic.domain.streaming

import Message.Messages
import android.content.Context
import android.net.ConnectivityManager
import android.os.Build
import android.os.Messenger
import android.util.Log
import com.google.protobuf.ByteString
import io.github.teamclouday.androidMic.domain.service.AudioPacket
import io.github.teamclouday.androidMic.domain.service.Command
import io.github.teamclouday.androidMic.domain.service.CommandData
import io.github.teamclouday.androidMic.utils.toBigEndianU32
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import java.io.IOException
import java.io.InputStream
import java.net.InetSocketAddress
import java.net.Socket
import java.net.SocketTimeoutException

class TcpStreamer(
    private val scope: CoroutineScope,
    private val tag: String,
    private val ip: String,
    @Volatile
    private var port: Int,
    /** LAN address tried after loopback in `AUTO`; null means USB only. */
    private val fallbackIp: String? = null,
    /** `AUTO` keeps the stream alive across a cable pull / replug. */
    private val autoReconnect: Boolean = false,
    /** 首次生成并持久化的手机 UUID，用于 PC 目标锁定。 */
    private val clientId: String = "",
    private val clientName: String = Build.MODEL,
) : Streamer {

    @Volatile
    private var socket: Socket? = null
    private var streamJob: Job? = null
    private var readerJob: Job? = null
    private var reconnectJob: Job? = null

    // serializes every write on the socket (audio frames and the hello ack) so two frames
    // can't interleave and corrupt the length prefix
    private val writeLock = Any()
    private var captureListener: CaptureListener? = null

    /** 身份帧每条连接只发一次；重连后重置。 */
    @Volatile
    private var identitySent = false

    /** 当前连接的实际路径，用于 ClientHello.transport_hint。 */
    @Volatile
    private var transportHint = "usb"

    /** PC 明确拒绝后，本次 Auto 重连窗口内不再拨号。 */
    @Volatile
    private var rejectedByPc = false

    /** 音频包序号：同一连接内单调递增，供 PC 侧多路混音做丢包/重复检测。 */
    private var audioSeq = 0L

    companion object {

        fun wifi(
            ctx: Context,
            scope: CoroutineScope,
            ip: String,
            port: Int,
            clientId: String = "",
            clientName: String = Build.MODEL,
        ): TcpStreamer {

            // check WIFI
            // reference: https://stackoverflow.com/questions/70107145/connectivity-manager-allnetworks-deprecated
            val cm = ctx.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
            val net = cm.activeNetwork
            require(net != null) {
                "Wifi not available"
            }
            require(cm.getNetworkCapabilities(net) != null) {
                "Wifi not available"
            }

            return TcpStreamer(
                scope = scope,
                tag = "WifiStreamer",
                ip = ip,
                port = port,
                clientId = clientId,
                clientName = clientName,
            )
        }

        fun adb(
            scope: CoroutineScope,
            port: Int,
            clientId: String = "",
            clientName: String = Build.MODEL,
        ) = TcpStreamer(
            scope = scope,
            tag = "AdbStreamer",
            ip = AutoTransport.LOOPBACK,
            port = port,
            clientId = clientId,
            clientName = clientName,
        )

        /**
         * `AUTO`: loopback (the PC's `adb reverse` tunnel) first, then the
         * configured LAN address, and keep retrying across a drop instead of
         * ending the stream.
         */
        fun auto(
            scope: CoroutineScope,
            lanIp: String?,
            port: Int,
            clientId: String = "",
            clientName: String = Build.MODEL,
        ) = TcpStreamer(
            scope = scope,
            tag = "AutoStreamer",
            ip = AutoTransport.LOOPBACK,
            port = port,
            fallbackIp = lanIp,
            autoReconnect = true,
            clientId = clientId,
            clientName = clientName,
        )
    }

    override fun setCaptureListener(listener: CaptureListener) {
        captureListener = listener
    }

    /**
     * PC 会为每台有线设备分配独立端口；remote wake 带着这个端口，重连时
     * 必须拨它才能经自己的 `adb reverse` tunnel 回到 PC。只影响后续连接，
     * 当前 socket 不动。
     */
    override fun updatePort(port: Int) {
        if (this.port != port) {
            Log.d(tag, "port updated: ${this.port} -> $port")
            this.port = port
        }
    }

    // connect to server
    override fun connect(): Boolean {
        // A manual/normal Connect starts a fresh window: a previous explicit
        // rejection must not keep the new attempt from dialling.
        rejectedByPc = false
        identitySent = false
        // AUTO walks loopback then LAN; the manual transports keep their single
        // configured endpoint.
        val candidates =
            if (autoReconnect) AutoTransport.candidates(fallbackIp) else listOf(ip)

        for (candidate in candidates) {
            val socket = createSocket(candidate, port, AutoTransport.CONNECT_TIMEOUT_MS)
                ?: continue

            if (!handShake(socket)) {
                Log.d(tag, "connect [$candidate]: handshake error")
                closeQuietly(socket)
                continue
            }

            this.socket = socket
            transportHint = if (candidate == AutoTransport.LOOPBACK) "usb" else "lan"
            identitySent = false
            Log.d(tag, "connect [$candidate]: connected ($transportHint)")
            return true
        }

        return false
    }

    // stream data through socket
    override fun start(audioStream: Flow<AudioPacket>, tx: Messenger) {
        streamJob?.cancel()
        audioSeq = 0L
        startReader()

        streamJob = scope.launch {
            audioStream.collect { data ->
                if (socket == null || socket?.isConnected != true) return@collect

                try {
                    val message = Messages.AudioPacketMessage.newBuilder()
                        .setBuffer(ByteString.copyFrom(data.buffer))
                        .setSampleRate(data.sampleRate)
                        .setAudioFormat(data.audioFormat)
                        .setChannelCount(data.channelCount)
                        .setSeq(audioSeq++)
                        .setCaptureTsNs(data.captureTsNs)
                        .build()
                    val pack = message.toByteArray()

                    // one write per packet, a separate length write would wait on an ack
                    val out = ByteArray(4 + pack.size)
                    System.arraycopy(pack.size.toBigEndianU32(), 0, out, 0, 4)
                    System.arraycopy(pack, 0, out, 4, pack.size)

                    synchronized(writeLock) {
                        socket!!.outputStream.write(out)
                        socket!!.outputStream.flush()
                    }
                } catch (e: IOException) {
                    Log.d(tag, "${e.message}")
                    if (autoReconnect) {
                        // Pulled cable / lost tunnel: keep the session alive and
                        // switch path instead of tearing the stream down (AC2).
                        scheduleReconnect(tx)
                        return@collect
                    }
                    delay(5)
                    disconnect()
                    tx.send(CommandData(Command.StopStream).toCommandMsg())
                } catch (e: Exception) {
                    Log.d(tag, "${e.message}")
                }
            }
        }
    }

    // disconnect from server
    override fun disconnect(): Boolean {
        reconnectJob?.cancel()
        reconnectJob = null
        rejectedByPc = false
        identitySent = false
        val hadSocket = socket != null
        teardownStream()
        Log.d(tag, "disconnect: complete")
        return hadSocket
    }

    /** Drop the live connection without touching the reconnect supervisor. */
    private fun teardownStream() {
        val current = socket
        socket = null
        if (current != null) {
            closeQuietly(current)
        }
        readerJob?.cancel()
        readerJob = null
        streamJob?.cancel()
        streamJob = null
    }

    // shutdown streamer
    override fun shutdown() {
        disconnect()
    }

    // get connected server information
    override fun getInfo(): String {
        if (socket == null) return ""
        return "[Device Address]:${socket?.remoteSocketAddress}"
    }

    // return true if is connected for streaming
    override fun isAlive(): Boolean {
        return (socket != null && socket?.isConnected == true)
    }


    fun createSocket(host: String, p: Int, timeout: Int): Socket? {
        val socket = Socket()
        return try {
            // send small audio packets right away instead of batching them (Nagle)
            socket.tcpNoDelay = true
            socket.connect(InetSocketAddress(host, p), timeout)
            socket.soTimeout = timeout
            socket
        } catch (e: IOException) {
            Log.d(tag, "connect [$host]: ${e.message}")
            null
        } catch (e: SocketTimeoutException) {
            Log.d(tag, "connect [$host]: ${e.message}")
            null
        }
    }

    /**
     * Bounded reconnect for `AUTO`: alternate the candidates for
     * [AutoTransport.RECONNECT_WINDOW_MS], restart the control reader on
     * success, and only then report the disconnect upstream.
     */
    private fun scheduleReconnect(tx: Messenger) {
        if (reconnectJob?.isActive == true) return

        reconnectJob = scope.launch {
            closeCurrentSocket()

            val deadline = System.currentTimeMillis() + AutoTransport.RECONNECT_WINDOW_MS
            while (isActive && !rejectedByPc && System.currentTimeMillis() < deadline) {
                delay(AutoTransport.RECONNECT_DELAY_MS)

                for (candidate in AutoTransport.candidates(fallbackIp)) {
                    // `createSocket` and `handShake` block; a user disconnect or a
                    // newer reconnect must not end up with a socket nobody owns.
                    if (!isActive || rejectedByPc) return@launch

                    val newSocket =
                        createSocket(candidate, port, AutoTransport.CONNECT_TIMEOUT_MS)
                            ?: continue

                    if (!isActive) {
                        closeQuietly(newSocket)
                        return@launch
                    }

                    val handshakeOk = handShake(newSocket)
                    // The handshake blocks up to CONNECT_TIMEOUT_MS; a disconnect
                    // during it must not leave this socket installed.
                    if (!handshakeOk || !isActive) {
                        closeQuietly(newSocket)
                        if (!isActive) return@launch
                        continue
                    }

                    socket = newSocket
                    transportHint = if (candidate == AutoTransport.LOOPBACK) "usb" else "lan"
                    identitySent = false
                    startReader()
                    Log.d(tag, "reconnected [$candidate] ($transportHint)")
                    return@launch
                }
            }

            if (!isActive) return@launch

            Log.d(tag, "auto reconnect gave up after ${AutoTransport.RECONNECT_WINDOW_MS} ms")
            teardownStream()
            runCatching { tx.send(CommandData(Command.StopStream).toCommandMsg()) }
        }
    }

    private fun closeCurrentSocket() {
        val current = socket ?: return
        socket = null
        closeQuietly(current)
    }

    private fun closeQuietly(target: Socket) {
        try {
            target.close()
        } catch (e: IOException) {
            Log.d(tag, "close: ${e.message}")
        }
    }

    fun handShake(
        socket: Socket,
    ): Boolean {

        return try {
            val out = socket.getOutputStream()
            out.write(CHECK_1.toByteArray())
            out.flush()

            val input = socket.getInputStream()
            val msgBuf = ByteArray(CHECK_2.length)
            input.read(msgBuf)
            msgBuf.contentEquals(CHECK_2.toByteArray())

        } catch (_: Exception) {
            false
        }
    }

    /**
     * Reader coroutine for PC -> phone control frames (4-byte big-endian length +
     * CaptureEnvelope). Started after the handshake; only TCP/ADB carry on-demand control.
     */
    private fun startReader() {
        readerJob?.cancel()
        val socket = socket ?: return

        try {
            // blocking read after the handshake; closing the socket unblocks the read and ends the loop
            socket.soTimeout = 0
        } catch (e: Exception) {
            Log.d(tag, "reader: soTimeout reset failed: ${e.message}")
        }

        readerJob = scope.launch {
            val input = socket.inputStream
            var failure: String? = null
            while (isActive) {
                val lenBuf = ByteArray(4)
                if (!readFully(input, lenBuf)) {
                    failure = "read failed or end of stream"
                    break
                }

                val len = readBigEndianU32(lenBuf)
                if (!isValidControlFrameLength(len)) {
                    failure = "unsupported control frame length $len"
                    Log.d(tag, "reader: ${failure}")
                    break
                }

                val payload = ByteArray(len)
                if (!readFully(input, payload)) {
                    failure = "read failed or end of stream"
                    break
                }

                // 身份拒绝帧带魔数，不能按 CaptureEnvelope 解析。
                if (hasIdentityMagic(payload)) {
                    val reason = parseIdentityReject(payload)
                    Log.d(tag, "identity frame=${payload.joinToString("") { "%02x".format(it) }} reason=$reason")
                    if (reason != null) {
                        handleReject(reason)
                        return@launch
                    }
                    continue
                }

                val message = parseCaptureEnvelope(payload) ?: continue
                when (message) {
                    is CaptureMessage.Hello -> handleHello(message)
                    is CaptureMessage.Control -> captureListener?.onCaptureControl(message.enabled)
                    is CaptureMessage.IdentityRequest -> sendClientHello()
                    is CaptureMessage.Reject -> {
                        handleReject(message.reason)
                        return@launch
                    }
                }
            }

            // An explicit disconnect nulls the socket; if it is still the one this
            // reader was bound to, the reader broke unexpectedly, so fail the control
            // channel open instead of freezing the gate at its last state. A
            // reconnect replaces the socket, and the old reader must not fire this.
            if (failure != null && this@TcpStreamer.socket === socket) {
                Log.w(tag, "reader: control channel closed unexpectedly (${failure}); failing open")
                captureListener?.onCaptureChannelClosed()
            }
            Log.d(tag, "reader: stopped")
        }
    }

    /** 回复 PC 的身份请求；每条连接只发一次。 */
    private fun sendClientHello() {
        if (identitySent) return
        if (clientId.isBlank()) {
            Log.w(tag, "no client id configured; PC target lock will fall back to IP/USB")
            return
        }

        val payload = buildClientHello(
            clientId = clientId,
            name = clientName,
            model = Build.MODEL,
            transportHint = transportHint,
        )
        try {
            writeFramed(payload)
            identitySent = true
            Log.d(tag, "ClientHello sent (id=$clientId, transport=$transportHint)")
        } catch (e: IOException) {
            Log.d(tag, "ClientHello write failed: ${e.message}")
        }
    }

    /**
     * PC 明确拒绝：停止 Auto 重连窗口，通知服务停止采集，并把原因送到界面。
     * 不再反复拨号，避免被锁定手机持续抢占连接。
     */
    private fun handleReject(reason: Int) {
        rejectedByPc = true
        reconnectJob?.cancel()
        reconnectJob = null
        Log.w(tag, "PC rejected this phone (reason=$reason); giving up this reconnect window")
        // 停止流程由 onCaptureRejected 的接收方统一执行；这里再发 StopStream
        // 会让服务收到两条停止命令，界面出现重复的“已断开”。
        captureListener?.onCaptureRejected(reason)
        closeCurrentSocket()
        teardownStream()
    }

    private fun handleHello(hello: CaptureMessage.Hello) {
        if (!isSupportedProtocolVersion(hello.protocolVersion)) {
            Log.d(tag, "unsupported hello protocol version ${hello.protocolVersion}, staying always-on")
            return
        }

        val ack = buildCaptureHelloAck(hello.nonce)
        try {
            writeFramed(ack.toByteArray())
        } catch (e: IOException) {
            Log.d(tag, "ack write failed: ${e.message}")
            return
        }

        captureListener?.onCaptureHello(hello)
    }

    private fun writeFramed(payload: ByteArray) {
        val socket = socket ?: return
        synchronized(writeLock) {
            val out = frameCapturePayload(payload)
            socket.outputStream.write(out)
            socket.outputStream.flush()
        }
    }

    private fun readFully(input: InputStream, buf: ByteArray): Boolean {
        var total = 0
        while (total < buf.size) {
            val n = try {
                input.read(buf, total, buf.size - total)
            } catch (e: IOException) {
                Log.d(tag, "reader: read failed: ${e.message}")
                return false
            }
            if (n < 0) return false
            total += n
        }
        return true
    }
}
