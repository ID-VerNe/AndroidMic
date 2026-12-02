package io.github.teamclouday.androidMic.domain.service

import io.github.teamclouday.androidMic.Mode
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ConnectionLocksTest {

    /** LockHandle double counting real transitions; failures are injected. */
    private class FakeLock : LockHandle {
        var engageCalls = 0
        var engages = 0
        var disengages = 0
        var failEngage = false
        var failDisengage = false

        private var held = false

        override val isHeld: Boolean get() = held

        override fun engage() {
            engageCalls++
            if (held) return
            if (failEngage) throw IllegalStateException("engage refused")
            held = true
            engages++
        }

        override fun disengage() {
            if (!held) return
            if (failDisengage) throw IllegalStateException("release refused")
            held = false
            disengages++
        }
    }

    private class Fixture {
        val cpu = FakeLock()
        val wifi = FakeLock()
        val failures = mutableListOf<String>()
        val locks = ConnectionLocks(
            cpu = cpu,
            wifi = wifi,
            onFailure = { name, _ -> failures.add(name) },
        )
    }

    @Test
    fun `wifi connect takes both locks and disconnect releases both`() {
        val f = Fixture()

        f.locks.onConnected(Mode.WIFI)
        assertTrue(f.cpu.isHeld)
        assertTrue(f.wifi.isHeld)

        f.locks.onDisconnected()
        assertFalse(f.cpu.isHeld)
        assertFalse(f.wifi.isHeld)
        assertEquals(1, f.cpu.engages)
        assertEquals(1, f.wifi.engages)
        assertEquals(1, f.cpu.disengages)
        assertEquals(1, f.wifi.disengages)
        assertTrue(f.failures.isEmpty())
    }

    @Test
    fun `usb connect takes only the cpu lock`() {
        val f = Fixture()

        f.locks.onConnected(Mode.USB)
        assertTrue(f.cpu.isHeld)
        assertFalse(f.wifi.isHeld)
        assertEquals(0, f.wifi.engages)

        f.locks.onDisconnected()
        assertFalse(f.cpu.isHeld)
        assertEquals(1, f.cpu.disengages)
    }

    @Test
    fun `repeated connect does not double acquire`() {
        val f = Fixture()

        f.locks.onConnected(Mode.WIFI)
        f.locks.onConnected(Mode.WIFI)
        f.locks.onConnected(Mode.WIFI)

        assertEquals(1, f.cpu.engageCalls)
        assertEquals(1, f.wifi.engageCalls)
    }

    @Test
    fun `reconnect after disconnect acquires again`() {
        val f = Fixture()

        f.locks.onConnected(Mode.WIFI)
        f.locks.onDisconnected()
        f.locks.onConnected(Mode.WIFI)

        assertTrue(f.cpu.isHeld)
        assertTrue(f.wifi.isHeld)
        assertEquals(2, f.cpu.engages)
        assertEquals(2, f.wifi.engages)
    }

    @Test
    fun `switching from wifi to usb while connected releases the wifi locks`() {
        val f = Fixture()

        f.locks.onConnected(Mode.WIFI)
        f.locks.onConnected(Mode.USB)

        assertTrue(f.cpu.isHeld)
        assertFalse(f.wifi.isHeld)
        assertEquals(1, f.wifi.disengages)
    }

    @Test
    fun `cpu failure is reported and wifi is still taken`() {
        val f = Fixture()
        f.cpu.failEngage = true

        f.locks.onConnected(Mode.WIFI)

        assertFalse(f.cpu.isHeld)
        assertTrue(f.wifi.isHeld)
        assertTrue("CPU wake lock" in f.failures)

        // teardown still releases the lock that was actually taken
        f.locks.onDisconnected()
        assertFalse(f.wifi.isHeld)
        assertEquals(1, f.wifi.disengages)
    }

    @Test
    fun `wifi failure is reported and the cpu lock stays on`() {
        val f = Fixture()
        f.wifi.failEngage = true

        f.locks.onConnected(Mode.WIFI)

        assertTrue(f.cpu.isHeld)
        assertFalse(f.wifi.isHeld)
        assertTrue("Wi-Fi lock" in f.failures)

        // the failed Wi-Fi lock must not keep the connection from tearing down
        f.locks.onDisconnected()
        assertFalse(f.cpu.isHeld)
        assertEquals(1, f.cpu.disengages)
    }

    @Test
    fun `disconnect before connect is a no-op`() {
        val f = Fixture()

        f.locks.onDisconnected()

        assertEquals(0, f.cpu.engages)
        assertEquals(0, f.cpu.disengages)
        assertEquals(0, f.wifi.engages)
        assertEquals(0, f.wifi.disengages)
    }

    @Test
    fun `disconnect twice releases once`() {
        val f = Fixture()
        f.locks.onConnected(Mode.WIFI)

        f.locks.onDisconnected()
        f.locks.onDisconnected()

        assertEquals(1, f.cpu.disengages)
        assertEquals(1, f.wifi.disengages)
    }

    @Test
    fun `release failure is reported and does not block the other lock`() {
        val f = Fixture()
        f.locks.onConnected(Mode.WIFI)
        f.cpu.failDisengage = true

        f.locks.onDisconnected()

        assertTrue("CPU wake lock" in f.failures)
        assertFalse(f.wifi.isHeld)
        assertEquals(1, f.wifi.disengages)
    }

    @Test
    fun `only wifi transports use the wifi locks`() {
        assertTrue(ConnectionLocks.usesWifi(Mode.WIFI))
        assertTrue(ConnectionLocks.usesWifi(Mode.UDP))
        assertTrue(ConnectionLocks.usesWifi(Mode.AUTO))
        assertFalse(ConnectionLocks.usesWifi(Mode.USB))
        assertFalse(ConnectionLocks.usesWifi(Mode.ADB))
    }

    @Test
    fun `repeated connect on the same transport does not try to re-acquire`() {
        val f = Fixture()

        f.locks.onConnected(Mode.WIFI)
        f.locks.onConnected(Mode.WIFI)

        assertEquals(1, f.cpu.engageCalls)
        assertEquals(1, f.wifi.engageCalls)
    }

    @Test
    fun `wifi release failure is reported and the cpu lock is still released`() {
        val f = Fixture()
        f.locks.onConnected(Mode.WIFI)
        f.wifi.failDisengage = true

        f.locks.onDisconnected()

        assertTrue("Wi-Fi lock" in f.failures)
        assertFalse(f.cpu.isHeld)
        assertEquals(1, f.cpu.disengages)
    }

    @Test
    fun `failure then disconnect then recovery reconnects`() {
        val f = Fixture()
        f.cpu.failEngage = true

        f.locks.onConnected(Mode.WIFI)
        assertFalse(f.cpu.isHeld)
        assertTrue(f.wifi.isHeld)

        f.locks.onDisconnected()
        assertFalse(f.wifi.isHeld)

        f.cpu.failEngage = false
        f.locks.onConnected(Mode.WIFI)
        assertTrue(f.cpu.isHeld)
        assertTrue(f.wifi.isHeld)
    }

    @Test
    fun `udp and auto run the full wifi lifecycle`() {
        listOf(Mode.UDP, Mode.AUTO).forEach { mode ->
            val f = Fixture()

            f.locks.onConnected(mode)
            assertTrue("$mode cpu", f.cpu.isHeld)
            assertTrue("$mode wifi", f.wifi.isHeld)

            f.locks.onDisconnected()
            assertFalse("$mode cpu released", f.cpu.isHeld)
            assertFalse("$mode wifi released", f.wifi.isHeld)
            assertEquals(1, f.cpu.disengages)
            assertEquals(1, f.wifi.disengages)
        }
    }
}
