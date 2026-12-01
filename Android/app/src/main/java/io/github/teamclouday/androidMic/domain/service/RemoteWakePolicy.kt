package io.github.teamclouday.androidMic.domain.service

import io.github.teamclouday.androidMic.Mode

/**
 * Gate and retry policy for the PC-initiated, silent auto-connect.
 *
 * The PC reaches the phone through [io.github.teamclouday.androidMic.ui.AutoConnectActivity]
 * after it rebuilt the `adb reverse` tunnel. That entry must stay opt-in: the
 * phone-side "Auto connect" switch already carries the "start streaming
 * automatically when a USB/ADB tunnel is available" meaning, and a paused
 * stream (the user tapped Disconnect) must not be resumed behind their back.
 */
object RemoteWakePolicy {
    /** the tunnel exists by the time the PC asks; four attempts cover a slow phone */
    const val MAX_ATTEMPTS = 4

    /** first attempt immediately, then the same cadence as a manual connect */
    private val RETRY_DELAYS_MS = longArrayOf(0L, 1_000L, 2_000L, 4_000L)

    fun delayFor(attempt: Int): Long =
        RETRY_DELAYS_MS[attempt.coerceIn(RETRY_DELAYS_MS.indices)]

    fun shouldWake(
        mode: Mode,
        autoConnect: Boolean,
        paused: Boolean,
        hasRecordPermission: Boolean,
        alreadyStreaming: Boolean = false,
    ): Boolean = when {
        alreadyStreaming -> false
        paused -> false
        !autoConnect -> false
        !hasRecordPermission -> false
        mode == Mode.ADB || mode == Mode.AUTO -> true
        else -> false
    }
}
