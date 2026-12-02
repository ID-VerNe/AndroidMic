package io.github.teamclouday.androidMic.domain.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class StreamWakeLockTest {

    private class FakeActions {
        var acquires = 0
        var releases = 0
        var failAcquire = false

        val guard = StreamWakeLock(
            acquire = {
                if (failAcquire) throw IllegalStateException("vendor rejected the lock")
                acquires++
            },
            release = { releases++ },
        )
    }

    @Test
    fun `engage acquires once and repeated engage is a no-op`() {
        val fake = FakeActions()

        fake.guard.engage()
        fake.guard.engage()
        fake.guard.engage()

        assertTrue(fake.guard.isHeld)
        assertEquals(1, fake.acquires)
        assertEquals(0, fake.releases)
    }

    @Test
    fun `disengage releases once and repeated disengage is a no-op`() {
        val fake = FakeActions()
        fake.guard.engage()

        fake.guard.disengage()
        fake.guard.disengage()

        assertFalse(fake.guard.isHeld)
        assertEquals(1, fake.acquires)
        assertEquals(1, fake.releases)
    }

    @Test
    fun `disengage before engage never releases`() {
        val fake = FakeActions()

        fake.guard.disengage()

        assertFalse(fake.guard.isHeld)
        assertEquals(0, fake.acquires)
        assertEquals(0, fake.releases)
    }

    @Test
    fun `failed acquire leaves the holder released so a later engage retries`() {
        val fake = FakeActions()
        fake.failAcquire = true

        val thrown = runCatching { fake.guard.engage() }.exceptionOrNull()

        assertTrue(thrown is IllegalStateException)
        assertFalse(fake.guard.isHeld)
        assertEquals(0, fake.acquires)
        assertEquals(0, fake.releases)

        // recovery: the next engage must actually acquire instead of reusing a phantom hold
        fake.failAcquire = false
        fake.guard.engage()
        assertTrue(fake.guard.isHeld)
        assertEquals(1, fake.acquires)
    }

    @Test
    fun `reconnect cycle re-acquires after a release`() {
        val fake = FakeActions()

        fake.guard.engage()
        fake.guard.disengage()
        fake.guard.engage()

        assertTrue(fake.guard.isHeld)
        assertEquals(2, fake.acquires)
        assertEquals(1, fake.releases)
    }
}
