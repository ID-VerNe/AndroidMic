package io.github.teamclouday.androidMic.domain.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class WifiLockHandleTest {

    private class FakePlatformLock(
        var failAcquire: Boolean = false,
        var failRelease: Boolean = false,
        var holdBeforeAcquireThrow: Boolean = false,
    ) {
        var acquireCalls = 0
        var releaseCalls = 0
        var held = false

        val lock: PlatformWifiLock = object : PlatformWifiLock {
            override val isHeld: Boolean get() = held

            override fun acquire() {
                acquireCalls++
                if (failAcquire) {
                    if (holdBeforeAcquireThrow) held = true
                    throw IllegalStateException("vendor rejected acquire")
                }
                held = true
            }

            override fun release() {
                releaseCalls++
                if (failRelease) throw IllegalStateException("vendor rejected release")
                held = false
            }
        }
    }

    private class Fixture {
        val locks = mutableListOf<FakePlatformLock>()
        val handle = WifiLockHandle { FakePlatformLock().also { locks.add(it) }.lock }
    }

    @Test
    fun `engage acquires and the lock stays held`() {
        val f = Fixture()

        f.handle.engage()

        assertTrue(f.handle.isHeld)
        assertEquals(1, f.locks.size)
        assertEquals(1, f.locks[0].acquireCalls)
        assertEquals(0, f.locks[0].releaseCalls)
    }

    @Test
    fun `repeated engage does not re-acquire`() {
        val f = Fixture()

        f.handle.engage()
        f.handle.engage()
        f.handle.engage()

        assertTrue(f.handle.isHeld)
        assertEquals(1, f.locks[0].acquireCalls)
        assertEquals(0, f.locks[0].releaseCalls)
    }

    @Test
    fun `acquire that throws after holding releases the lock and rethrows`() {
        val lock = FakePlatformLock(failAcquire = true, holdBeforeAcquireThrow = true)
        val handle = WifiLockHandle { lock.lock }

        val thrown = runCatching { handle.engage() }.exceptionOrNull()

        assertTrue(thrown is IllegalStateException)
        assertFalse(handle.isHeld)
        assertEquals(1, lock.releaseCalls)
        assertFalse(lock.held)
    }

    @Test
    fun `acquire that throws without holding does not release`() {
        val lock = FakePlatformLock(failAcquire = true)
        val handle = WifiLockHandle { lock.lock }

        val thrown = runCatching { handle.engage() }.exceptionOrNull()

        assertTrue(thrown is IllegalStateException)
        assertEquals(0, lock.releaseCalls)
        assertFalse(lock.held)
    }

    @Test
    fun `disengage releases once and repeated disengage is a no-op`() {
        val f = Fixture()
        f.handle.engage()

        f.handle.disengage()
        f.handle.disengage()

        assertFalse(f.handle.isHeld)
        assertEquals(1, f.locks[0].releaseCalls)
    }

    @Test
    fun `disengage before engage is a no-op`() {
        val f = Fixture()

        f.handle.disengage()

        assertFalse(f.handle.isHeld)
        assertEquals(0, f.locks.size)
    }

    @Test
    fun `release failure keeps the reference and the next disengage retries it`() {
        val f = Fixture()
        f.handle.engage()
        f.locks[0].failRelease = true

        val thrown = runCatching { f.handle.disengage() }.exceptionOrNull()

        assertTrue(thrown is IllegalStateException)
        assertTrue(f.handle.isHeld)
        assertTrue(f.locks[0].held)
        assertEquals(1, f.locks[0].releaseCalls)

        f.locks[0].failRelease = false
        f.handle.disengage()

        assertFalse(f.handle.isHeld)
        assertFalse(f.locks[0].held)
        assertEquals(2, f.locks[0].releaseCalls)
    }
}
