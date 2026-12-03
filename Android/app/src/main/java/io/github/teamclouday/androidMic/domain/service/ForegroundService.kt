package io.github.teamclouday.androidMic.domain.service

import android.Manifest
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Intent
import android.content.pm.PackageManager
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.Looper
import android.os.Message
import android.os.Messenger
import android.os.PowerManager
import android.os.Process
import android.util.Log
import androidx.core.content.ContextCompat
import io.github.teamclouday.androidMic.AndroidMicApp
import io.github.teamclouday.androidMic.AppPreferences
import io.github.teamclouday.androidMic.Mode
import io.github.teamclouday.androidMic.R
import io.github.teamclouday.androidMic.domain.audio.CaptureGate
import io.github.teamclouday.androidMic.domain.audio.MicAudioManager
import io.github.teamclouday.androidMic.domain.streaming.AutoTransport
import io.github.teamclouday.androidMic.domain.streaming.CaptureListener
import io.github.teamclouday.androidMic.domain.streaming.CaptureMessage
import io.github.teamclouday.androidMic.domain.streaming.MicStreamManager
import io.github.teamclouday.androidMic.ui.MainActivity
import io.github.teamclouday.androidMic.utils.Either
import io.github.teamclouday.androidMic.utils.ignore
import java.util.UUID
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlin.time.Duration.Companion.milliseconds


data class ServiceStates(
    var isStreamStarted: Boolean = false,
    var isAudioStarted: Boolean = false,
    var isMuted: Boolean = false,
    var mode: Mode = Mode.WIFI
)

private const val TAG = "ForegroundService"
const val WAIT_PERIOD = 500L


const val BIND_SERVICE_ACTION = "BIND_SERVICE_ACTION"
const val STOP_STREAM_ACTION = "STOP_STREAM_ACTION"
const val MUTE_ACTION = "MUTE_ACTION"
const val UNMUTE_ACTION = "UNMUTE_ACTION"

/**
 * Silent wake from [io.github.teamclouday.androidMic.ui.AutoConnectActivity].
 * Carries [MainActivity.EXTRA_PC_IP] / [MainActivity.EXTRA_PC_PORT] and reuses
 * the same prefs as a manual Connect.
 */
const val AUTO_CONNECT_ACTION = "AUTO_CONNECT_ACTION"

class ForegroundService : Service() {
    private val scope = CoroutineScope(Dispatchers.Default)

    fun updateNotification() {
        val notificationManager =
            getSystemService(NotificationManager::class.java)
        val notification = messageui.getNotification(states.isMuted)
        notificationManager.notify(NOTIF_ID, notification)
    }

    private inner class ServiceHandler(looper: Looper) : Handler(looper) {
        override fun handleMessage(msg: Message) {

            val commandData = CommandData.fromMessage(msg)

            when (Command.entries[msg.what]) {
                Command.StartStream -> startStream(commandData, msg.replyTo)
                Command.StopStream -> stopStream(msg.replyTo)
                Command.GetStatus -> getStatus(msg.replyTo)
                Command.BindCheck -> {
                    uiMessenger = msg.replyTo
                }

                Command.Mute -> {
                    states.isMuted = true
                    managerAudio?.mute()
                    captureGate?.update(true)
                    updateNotification()
                }

                Command.Unmute -> {
                    states.isMuted = false
                    managerAudio?.unmute()
                    captureGate?.update(false)
                    updateNotification()
                }
            }

        }
    }

    private fun reply(replyTo: Messenger?, resp: ResponseData) {
        replyTo?.send(resp.toResponseMsg())
    }

    private lateinit var handlerThread: HandlerThread
    private lateinit var serviceLooper: Looper
    private lateinit var serviceHandler: ServiceHandler
    private lateinit var serviceMessenger: Messenger

    private var managerAudio: MicAudioManager? = null
    private var managerStream: MicStreamManager? = null
    private var captureGate: CaptureGate? = null

    /** Partial CPU wake lock held while a stream is up: see [acquireCpuWakeLock]. */
    private var cpuWakeLock: PowerManager.WakeLock? = null
    private val cpuLockHandle = StreamWakeLock(
        acquire = ::acquireCpuWakeLock,
        release = ::releaseCpuWakeLock,
    )
    private val wifiLockHandle = object : LockHandle {
        override val isHeld: Boolean get() = wifiLockSet.isHeld
        override fun engage() = wifiLockSet.engage()
        override fun disengage() = wifiLockSet.disengage()
    }

    /** Built lazily: the service's Application context exists only after attach. */
    private val wifiLockSet: LockSet by lazy { createWifiLockSet() }

    /**
     * Connection-scoped locks: CPU always, Wi-Fi only on Wi-Fi transports.
     * Any lock failure is logged and swallowed so streaming stays fail-open.
     */
    private val connectionLocks = ConnectionLocks(
        cpu = cpuLockHandle,
        wifi = wifiLockHandle,
        onFailure = { name, e ->
            Log.w(TAG, "failed to update $name: ${e.message}; continuing without it")
        },
    )


    private val states = ServiceStates()
    private lateinit var messageui: MessageUi

    // This field is true if the UI is running
    private var isBind = false
    /** Written on the service handler thread, read from the capture loop. */
    @Volatile
    private var uiMessenger: Messenger? = null

    /**
     * Bumped for every AUTO_CONNECT_ACTION: a newer wake supersedes the
     * retries of an older one, so a stale cycle can never tear down the
     * connection a newer cycle just made.
     */
    @Volatile
    private var wakeGeneration = 0


    override fun onCreate() {
        Log.d(TAG, "onCreate")
        // create message handler
        handlerThread = HandlerThread("MicServiceStart", Process.THREAD_PRIORITY_BACKGROUND)
        handlerThread.start()
        serviceLooper = handlerThread.looper
        serviceHandler = ServiceHandler(handlerThread.looper)
        serviceMessenger = Messenger(serviceHandler)

        // Create the NotificationChannel, but only on API 26+ because
        // the NotificationChannel class is new and not in the support library
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val name = getString(R.string.app_name)
            val importance = NotificationManager.IMPORTANCE_DEFAULT
            val channel = NotificationChannel(CHANNEL_ID, name, importance)
            // Register the channel with the system
            val notificationManager: NotificationManager =
                getSystemService(NOTIFICATION_SERVICE) as NotificationManager
            notificationManager.createNotificationChannel(channel)
        }
        messageui = MessageUi(this)
    }

    // note that onBind is only called on the first call of bind()
    // that's why we set isBind = true in onStartCommand
    override fun onBind(intent: Intent?): IBinder? {
        Log.d(TAG, "onBind")
        isBind = true

        return serviceMessenger.binder
    }

    private var serviceShouldStop = false

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        Log.d(TAG, "onStartCommand")
        when (intent?.action) {
            STOP_STREAM_ACTION -> {
                Log.d(TAG, "STOP_STREAM_ACTION")
                stopStream(null)
            }

            BIND_SERVICE_ACTION -> {
                isBind = true
                serviceShouldStop = false
            }

            MUTE_ACTION -> {
                states.isMuted = true
                managerAudio?.mute()
                captureGate?.update(true)
                updateNotification()
                reply(uiMessenger, ResponseData(isMuted = true))
            }

            UNMUTE_ACTION -> {
                states.isMuted = false
                managerAudio?.unmute()
                captureGate?.update(false)
                updateNotification()
                reply(uiMessenger, ResponseData(isMuted = false))
            }

            AUTO_CONNECT_ACTION -> {
                Log.d(TAG, "AUTO_CONNECT_ACTION")
                val generation = ++wakeGeneration
                // startForegroundService gives us five seconds to show a
                // notification, and a wake that arrives after the trampoline
                // finished can be past the foreground-service window. A throw
                // here would otherwise leave a dead service instead of a
                // declined wake.
                try {
                    startForeground(NOTIF_ID, messageui.getNotification(states.isMuted))
                } catch (e: Exception) {
                    Log.w(TAG, "remote wake: can't enter the foreground", e)
                    serviceHandler.post { stopRemoteWake(generation) }
                    return START_STICKY
                }
                // the address rides along with this wake only; a newer wake
                // must not reuse the older cycle's retries
                val pcIp = intent.getStringExtra(MainActivity.EXTRA_PC_IP)
                val pcPort = intent.getIntExtra(MainActivity.EXTRA_PC_PORT, -1)
                serviceHandler.post { attemptRemoteWake(generation, 0, pcIp, pcPort) }
            }

            else -> {
                Log.w(TAG, "unknown action for onStartCommand")
            }
        }
        return START_STICKY
    }

    /**
     * Runs on the service handler thread, so it shares the same sequencing as
     * a UI Connect (one `startStream` at a time). The activity already checked
     * the gate; re-checking here closes the window between the two and also
     * covers a service started by an old PC build.
     */
    private fun attemptRemoteWake(generation: Int, attempt: Int, pcIp: String?, pcPort: Int) {
        if (generation != wakeGeneration) return

        // 即使已经在串流也要先更新地址/端口：插入 USB 后 PC 会把这台设备
        // 迁移到它自己的 loopback 端口，手机下一次重连必须拨新端口才能落回
        // tunnel，而不是一直走 Wi-Fi。
        val prefs = AndroidMicApp.appModule.appPreferences
        applyRemoteAddress(prefs, pcIp, pcPort)

        if (states.isStreamStarted) {
            // 已经在串流：让下一次 Auto 重连直接拨 PC 为本机分配的新端口，
            // 否则会落到别的设备的 lane 上。
            if (pcPort > 0) {
                managerStream?.updatePort(pcPort)
            }
            return
        }

        if (!remoteWakeAllowed(prefs)) {
            Log.i(TAG, "remote wake: declined by the phone settings")
            stopRemoteWake(generation)
            return
        }

        val parsed = runBlocking { CommandData.fromPref(prefs, Command.StartStream) }
        val data = when (parsed) {
            is Either.Right -> {
                Log.w(TAG, "remote wake: invalid settings (${parsed.value})")
                stopRemoteWake(generation)
                return
            }

            is Either.Left -> parsed.value
        }

        Log.i(
            TAG,
            "remote wake: connecting (attempt ${attempt + 1}/${RemoteWakePolicy.MAX_ATTEMPTS})"
        )
        startStream(data, null)

        if (states.isStreamStarted) {
            Log.i(TAG, "remote wake: connected")
            return
        }
        if (attempt + 1 >= RemoteWakePolicy.MAX_ATTEMPTS) {
            Log.w(TAG, "remote wake: no connection after ${RemoteWakePolicy.MAX_ATTEMPTS} attempts")
            stopRemoteWake(generation)
            return
        }

        serviceHandler.postDelayed(
            { attemptRemoteWake(generation, attempt + 1, pcIp, pcPort) },
            RemoteWakePolicy.delayFor(attempt + 1)
        )
    }

    private fun remoteWakeAllowed(prefs: AppPreferences): Boolean {
        return RemoteWakePolicy.shouldWake(
            mode = prefs.mode.getBlocking(),
            autoConnect = prefs.autoConnect.getBlocking(),
            paused = prefs.autoConnectPaused.getBlocking(),
            hasRecordPermission = ContextCompat.checkSelfPermission(
                this,
                Manifest.permission.RECORD_AUDIO
            ) == PackageManager.PERMISSION_GRANTED,
            alreadyStreaming = states.isStreamStarted,
        )
    }

    /**
     * Only fills in what the PC knows: a real LAN address is left alone, and a
     * port pushed with the intent is the one the reverse tunnel listens on.
     */
    private fun applyRemoteAddress(prefs: AppPreferences, pcIp: String?, pcPort: Int) {
        if (pcPort > 0) {
            runBlocking { prefs.port.update(pcPort.toString()) }
        }

        val ip = pcIp ?: return
        runBlocking {
            if (AutoTransport.usableLanIp(prefs.ip.get()) == null &&
                AutoTransport.usableLanIp(ip) != null
            ) {
                prefs.ip.update(ip)
            }
        }
    }

    private fun stopRemoteWake(generation: Int) {
        if (generation != wakeGeneration) return
        shutdownStream()
        shutdownAudio()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
            stopForeground(STOP_FOREGROUND_REMOVE)
        }
        if (!isBind) {
            stopService()
        }
    }

    override fun onUnbind(intent: Intent?): Boolean {
        super.onUnbind(intent)
        Log.d(TAG, "onUnbind")
        isBind = false
        uiMessenger = null

        if (!states.isStreamStarted) {
            // delay to handle reconfiguration
            // (Service is not destroy when the screen rotate)
            serviceShouldStop = true
            scope.launch {
                delay(3000.milliseconds)
                if (serviceShouldStop)
                    stopService()
            }
        }
        return true
    }

    override fun onDestroy() {
        super.onDestroy()
        Log.d(TAG, "onDestroy")
        stopService()
    }

    private fun stopService() {
        Log.d(TAG, "stopService")
        managerAudio?.shutdown()
        managerAudio = null
        connectionLocks.onDisconnected()
        managerStream?.shutdown()
        managerStream = null
        serviceLooper.quitSafely()
        ignore { handlerThread.join(WAIT_PERIOD) }

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
            stopForeground(STOP_FOREGROUND_REMOVE)
        }
        stopSelf()
    }


    private fun showMessage(msg: String) {
        if (!isBind) {
            messageui.showMessage(msg)
        }
    }

    // start streaming
    private fun startStream(msg: CommandData, replyTo: Messenger?) {
        states.isMuted = false
        // check connection state
        if (states.isStreamStarted) {
            reply(
                replyTo,
                ResponseData(
                    msg = this.getString(R.string.stream_already_started),
                    isConnected = true,
                    isMuted = states.isMuted,
                )
            )
            return
        }
        shutdownStream()
        shutdownAudio()

        Log.d(TAG, "startStream [start]")

        try {
            managerStream = MicStreamManager(
                applicationContext,
                scope,
                msg.mode!!,
                msg.ip,
                msg.port,
                ensureClientId(),
                Build.MODEL,
            )
        } catch (e: IllegalArgumentException) {
            Log.d(TAG, "start stream with mode ${msg.mode!!.name} failed:\n${e.message}")

            reply(
                replyTo,
                ResponseData(
                    msg = applicationContext.getString(R.string.error) + e.message,
                    isConnected = false,
                    isMuted = states.isMuted,
                )
            )
            return
        }

        if (managerStream?.connect() != true || managerStream?.isConnected() != true
        ) {

            reply(
                replyTo,
                ResponseData(
                    msg = applicationContext.getString(R.string.failed_to_connect),
                    isConnected = false,
                    isMuted = states.isMuted,
                )
            )
            shutdownStream()
            return
        }


        val gate = CaptureGate()
        captureGate = gate
        // Push every gate transition to the UI so it can stop claiming the mic
        // is recording while on-demand standby keeps it closed (issue #41).
        gate.onStateChanged = { state ->
            reply(uiMessenger, ResponseData(captureState = state))
        }
        managerStream?.setCaptureListener(object : CaptureListener {
            override fun onCaptureHello(hello: CaptureMessage.Hello) {
                gate.link(hello.captureEnabled)
                gate.update(states.isMuted)
            }

            override fun onCaptureControl(enabled: Boolean) {
                gate.setPcEnabled(enabled)
                gate.update(states.isMuted)
            }

            override fun onCaptureChannelClosed() {
                // control channel broke unexpectedly: fail open back to always-on
                gate.reset()
            }

            override fun onCaptureRejected(reason: Int) {
                Log.w(TAG, "PC rejected this phone (reason=$reason)")
                val msg = applicationContext.getString(R.string.pc_rejected_other_phone)
                // 先让界面看到原因，再走正常的停止流程（会追加“已断开”）。
                reply(
                    uiMessenger,
                    ResponseData(msg = msg, isConnected = false, isMuted = states.isMuted)
                )
                showMessage(msg)
                serviceHandler.post { stopStream(null) }
            }
        })

        if (!startAudio(msg, replyTo)) {
            shutdownStream()
            shutdownAudio()
            return
        }

        managerStream?.start(
            managerAudio!!.audioStream(),
            serviceMessenger
        )

        states.isStreamStarted = true
        // On-demand capture sleeps the mic between demands, so the CPU and the
        // Wi-Fi link must stay responsive while the PC may ask for audio. The
        // CPU lock replaces the wake lock AudioFlinger used to hold for legacy
        // always-on streaming; the Wi-Fi locks are only for Wi-Fi transports
        // (issue #56). ConnectionLocks keeps that policy testable.
        connectionLocks.onConnected(msg.mode)
        Log.d(TAG, "startStream [connected]")

        reply(
            replyTo,
            ResponseData(
                msg = applicationContext.getString(R.string.connected_device) + managerStream?.getInfo(),
                isConnected = true,
                isMuted = states.isMuted,
            )
        )

    }

    // stop streaming
    fun stopStream(replyTo: Messenger?) {
        Log.d(TAG, "stopStream")

        stopAudio(replyTo)

        shutdownStream()

        reply(
            uiMessenger,
            ResponseData(
                msg = applicationContext.getString(R.string.device_disconnected),
                isConnected = false,
                isMuted = states.isMuted,
            )
        )

        if (!isBind) {
            stopService()
        }
    }

    /** 首次生成并持久化手机 UUID，之后所有连接复用同一个身份。 */
    private fun ensureClientId(): String {
        val prefs = AndroidMicApp.appModule.appPreferences
        val existing = prefs.clientId.getBlocking()
        if (existing.isNotBlank()) return existing

        val id = UUID.randomUUID().toString()
        runBlocking { prefs.clientId.update(id) }
        Log.i(TAG, "generated client id $id")
        return id
    }

    private fun shutdownStream() {
        managerStream?.shutdown()
        managerStream = null
        states.isStreamStarted = false
        connectionLocks.onDisconnected()
        captureGate?.reset()
        captureGate = null
    }

    // Wi-Fi power saving holds packets back, sometimes for hundreds of ms.
    // Two lock types are used; a partial failure must keep the acquired one
    // (and release it later) instead of leaking it, hence LockSet.
    private fun createWifiLockSet(): LockSet {
        val wifiManager = applicationContext.getSystemService(WIFI_SERVICE) as WifiManager

        @Suppress("DEPRECATION")
        val modes = mutableListOf(WifiManager.WIFI_MODE_FULL_HIGH_PERF)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            modes.add(WifiManager.WIFI_MODE_FULL_LOW_LATENCY)
        }

        val factories: List<() -> LockHandle> = modes.map { mode ->
            {
                WifiLockHandle {
                    wifiManager.createWifiLock(mode, "AndroidMic:stream").asPlatformLock()
                }
            }
        }
        return LockSet(factories, onFailure = { e ->
            Log.w(TAG, "failed to update Wi-Fi lock: ${e.message}; continuing without it")
        })
    }

    /** Adapt a real [WifiManager.WifiLock] to the injectable lock abstraction. */
    private fun WifiManager.WifiLock.asPlatformLock(): PlatformWifiLock {
        setReferenceCounted(false)
        val platformLock = this
        return object : PlatformWifiLock {
            override val isHeld: Boolean get() = platformLock.isHeld
            override fun acquire() = platformLock.acquire()
            override fun release() = platformLock.release()
        }
    }

    private fun acquireCpuWakeLock() {
        val powerManager = getSystemService(POWER_SERVICE) as PowerManager
        val lock = powerManager.newWakeLock(
            PowerManager.PARTIAL_WAKE_LOCK,
            "AndroidMic:stream"
        )
        lock.setReferenceCounted(false)
        try {
            lock.acquire()
        } catch (e: Exception) {
            // Don't leave a held lock behind when the bookkeeping below never runs.
            if (lock.isHeld) lock.release()
            throw e
        }
        cpuWakeLock = lock
    }

    private fun releaseCpuWakeLock() {
        // Clear the field first: even if the platform release throws, this
        // service must not keep a stale reference to a lock it no longer owns.
        val lock = cpuWakeLock
        cpuWakeLock = null
        lock?.let { if (it.isHeld) it.release() }
    }


    // start mic
    private fun startAudio(msg: CommandData, replyTo: Messenger?): Boolean {
        // check audio state
        if (states.isAudioStarted) {
            reply(replyTo, ResponseData(msg = this.getString(R.string.microphone_already_started)))
            return true
        }

        Log.d(TAG, "startAudio [start]")

        // start audio recording
        managerAudio?.shutdown()
        try {
            managerAudio = MicAudioManager(
                ctx = applicationContext,
                scope = scope,
                sampleRate = msg.sampleRate!!.value,
                audioFormat = msg.audioFormat!!.value,
                channelCount = msg.channelCount!!.value,
                audioSource = msg.audioSource!!,
                forceUnprocessed = msg.forceUnprocessed,
                gate = captureGate ?: CaptureGate(),
            )
        } catch (e: IllegalArgumentException) {
            reply(replyTo, ResponseData(msg = application.getString(R.string.error) + e.message))
            return false
        }

        managerAudio?.start()

        // we need to start in foreground to use the mic
        // but no need to specify a flag because we declared
        // the type in manifest
        startForeground(NOTIF_ID, messageui.getNotification(states.isMuted))

        Log.d(TAG, "startAudio [recording]")
        states.isAudioStarted = true

        var startMsg = application.getString(R.string.mic_start_recording)
        if (managerAudio?.isUnprocessedFallback == true) {
            startMsg += "\n" + application.getString(R.string.unprocessed_not_supported)
        }
        reply(replyTo, ResponseData(msg = startMsg))

        return true
    }

    // stop mic
    private fun stopAudio(replyTo: Messenger?) {
        Log.d(TAG, "stopAudio")
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
            stopForeground(STOP_FOREGROUND_REMOVE)
        }
        shutdownAudio()
        reply(replyTo, ResponseData(msg = application.getString(R.string.recording_stopped)))
    }


    private fun shutdownAudio() {
        managerAudio?.shutdown()
        managerAudio = null
        states.isAudioStarted = false
    }


    private fun getStatus(replyTo: Messenger) {
        Log.d(TAG, "getStatus")

        reply(
            replyTo,
            ResponseData(
                isConnected = states.isStreamStarted,
                isMuted = states.isMuted,
                // Included here as well: pushes are dropped while the UI is
                // unbound, so a rebind would otherwise keep showing the state
                // from before the app went to the background.
                captureState = captureGate?.state,
            )
        )
    }
}