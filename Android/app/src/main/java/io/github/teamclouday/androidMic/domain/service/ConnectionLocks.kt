package io.github.teamclouday.androidMic.domain.service

import io.github.teamclouday.androidMic.Mode

/**
 * Connection-scoped lock set owned by [ForegroundService].
 *
 * While a stream is up the phone must stay responsive to the PC:
 * - the CPU wake lock is always taken, so the on-demand capture loop's gate
 *   poll and the first `AudioRecord` buffer are not delayed by CPU suspend;
 * - the Wi-Fi locks are taken for the transports that ride Wi-Fi and released
 *   for USB/ADB, matching the pre-existing per-mode behaviour.
 *
 * A lock that fails to engage (vendor power policy, missing service) is
 * reported through [onFailure] and the connection continues fail-open: the
 * stream must never fail because a performance lock was refused.
 */
class ConnectionLocks(
    private val cpu: LockHandle,
    private val wifi: LockHandle,
    private val onFailure: (String, Throwable) -> Unit = { _, _ -> },
) {

    private var connected = false
    private var activeMode: Mode? = null

    /** A stream came up on [mode]: take the CPU lock and the matching Wi-Fi locks. */
    @Synchronized
    fun onConnected(mode: Mode) {
        // Repeated connect on the same transport is a no-op; a different
        // transport while connected must re-evaluate the Wi-Fi locks.
        if (connected && activeMode == mode) return
        connected = true
        activeMode = mode
        engage(CPU_LOCK, cpu)
        if (usesWifi(mode)) {
            engage(WIFI_LOCK, wifi)
        } else {
            release(WIFI_LOCK, wifi)
        }
    }

    /** The stream is gone: release everything, exactly once. */
    @Synchronized
    fun onDisconnected() {
        if (!connected) return
        connected = false
        activeMode = null
        release(CPU_LOCK, cpu)
        release(WIFI_LOCK, wifi)
    }

    private fun engage(name: String, handle: LockHandle) {
        try {
            handle.engage()
        } catch (e: Exception) {
            onFailure(name, e)
        }
    }

    private fun release(name: String, handle: LockHandle) {
        try {
            handle.disengage()
        } catch (e: Exception) {
            onFailure(name, e)
        }
    }

    companion object {
        private const val CPU_LOCK = "CPU wake lock"
        private const val WIFI_LOCK = "Wi-Fi lock"

        /** Transports that ride Wi-Fi and therefore need the low-latency Wi-Fi locks. */
        fun usesWifi(mode: Mode): Boolean =
            mode == Mode.WIFI || mode == Mode.UDP || mode == Mode.AUTO
    }
}
