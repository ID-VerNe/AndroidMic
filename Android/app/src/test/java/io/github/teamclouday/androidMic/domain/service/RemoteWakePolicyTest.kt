package io.github.teamclouday.androidMic.domain.service

import io.github.teamclouday.androidMic.Mode
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class RemoteWakePolicyTest {

    private fun shouldWake(
        mode: Mode = Mode.AUTO,
        autoConnect: Boolean = true,
        paused: Boolean = false,
        hasRecordPermission: Boolean = true,
        alreadyStreaming: Boolean = false,
    ) = RemoteWakePolicy.shouldWake(
        mode = mode,
        autoConnect = autoConnect,
        paused = paused,
        hasRecordPermission = hasRecordPermission,
        alreadyStreaming = alreadyStreaming,
    )

    @Test
    fun `adb and auto modes may wake`() {
        assertTrue(shouldWake(mode = Mode.ADB))
        assertTrue(shouldWake(mode = Mode.AUTO))
    }

    @Test
    fun `transports without a reverse tunnel never wake`() {
        // The PC only builds the tunnel for ADB/AUTO; a Wi-Fi or USB stream
        // must not be started by an adb intent.
        assertFalse(shouldWake(mode = Mode.WIFI))
        assertFalse(shouldWake(mode = Mode.UDP))
        assertFalse(shouldWake(mode = Mode.USB))
    }

    @Test
    fun `the phone side switch is authoritative`() {
        // Default is false: an app that was never configured must not start
        // recording because a PC plugged the cable in.
        assertFalse(shouldWake(autoConnect = false))
    }

    @Test
    fun `an explicit disconnect stays respected`() {
        // autoConnectPaused is set by the Disconnect button and cleared by
        // Connect; a rebuild of the tunnel must not undo the user's choice.
        assertFalse(shouldWake(paused = true))
    }

    @Test
    fun `a revoked record permission blocks the wake`() {
        assertFalse(shouldWake(hasRecordPermission = false))
    }

    @Test
    fun `an already running stream is a no-op`() {
        assertFalse(shouldWake(alreadyStreaming = true))
    }

    @Test
    fun `four attempts with the manual connect cadence`() {
        assertEquals(4, RemoteWakePolicy.MAX_ATTEMPTS)
        assertEquals(0L, RemoteWakePolicy.delayFor(0))
        assertEquals(1_000L, RemoteWakePolicy.delayFor(1))
        assertEquals(2_000L, RemoteWakePolicy.delayFor(2))
        assertEquals(4_000L, RemoteWakePolicy.delayFor(3))
        assertEquals(4_000L, RemoteWakePolicy.delayFor(99))
        assertEquals(0L, RemoteWakePolicy.delayFor(-1))
    }
}
