package io.github.teamclouday.androidMic.domain.service

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class LockSetTest {

    private class FakeHandle(
        var failEngage: Boolean = false,
        var failDisengage: Boolean = false,
    ) : LockHandle {
        var engageCalls = 0
        var disengageCalls = 0
        var disengages = 0

        private var held = false

        override val isHeld: Boolean get() = held

        override fun engage() {
            engageCalls++
            if (held) return
            if (failEngage) throw IllegalStateException("engage refused")
            held = true
        }

        override fun disengage() {
            disengageCalls++
            if (!held) return
            if (failDisengage) throw IllegalStateException("release refused")
            held = false
            disengages++
        }
    }

    @Test
    fun `engages every lock and disengages all`() {
        val first = FakeHandle()
        val second = FakeHandle()
        val set = LockSet(listOf({ first }, { second }))

        set.engage()

        assertTrue(first.isHeld)
        assertTrue(second.isHeld)
        assertTrue(set.isHeld)

        set.disengage()

        assertFalse(first.isHeld)
        assertFalse(second.isHeld)
        assertFalse(set.isHeld)
        assertEquals(1, first.disengages)
        assertEquals(1, second.disengages)
    }

    @Test
    fun `factory failure keeps the locks acquired before it and reports once`() {
        val first = FakeHandle()
        val failures = mutableListOf<Throwable>()
        val set = LockSet(
            listOf(
                { first },
                { throw IllegalStateException("second lock unavailable") },
            ),
            onFailure = { failures.add(it) },
        )

        set.engage()

        assertTrue(first.isHeld)
        assertEquals(1, failures.size)
        assertTrue(set.isHeld)

        set.disengage()

        assertFalse(first.isHeld)
        assertEquals(1, first.disengages)
    }

    @Test
    fun `a handle that fails to engage is released and does not stay in the set`() {
        val first = FakeHandle()
        val broken = FakeHandle(failEngage = true)
        val failures = mutableListOf<Throwable>()
        val set = LockSet(listOf({ first }, { broken }), onFailure = { failures.add(it) })

        set.engage()

        assertTrue(first.isHeld)
        assertFalse(broken.isHeld)
        assertEquals(1, failures.size)
        // cleanup was attempted on the half-created handle, so no leak
        assertEquals(1, broken.disengageCalls)
    }

    @Test
    fun `release failure keeps the failed handle for a later retry`() {
        val first = FakeHandle(failDisengage = true)
        val second = FakeHandle()
        val set = LockSet(listOf({ first }, { second }))
        set.engage()

        set.disengage()

        // The other locks still release; the failed handle stays in the set.
        assertFalse(second.isHeld)
        assertEquals(1, second.disengages)
        assertTrue(first.isHeld)
        assertTrue(set.isHeld)
        assertEquals(1, first.disengageCalls)

        first.failDisengage = false
        set.disengage()

        assertFalse(first.isHeld)
        assertFalse(set.isHeld)
        assertEquals(2, first.disengageCalls)
        assertEquals(1, first.disengages)
    }

    @Test
    fun `reconnect after a partial release re-acquires only the missing lock`() {
        val retained = FakeHandle(failDisengage = true)
        val released = FakeHandle()
        val set = LockSet(listOf({ retained }, { released }))

        set.engage()
        set.disengage()

        // The retained handle keeps its slot; the released handle's slot clears.
        assertTrue(retained.isHeld)
        assertFalse(released.isHeld)

        set.engage()

        // The still-held lock is not re-acquired; the missing one is taken again.
        assertEquals(1, retained.engageCalls)
        assertTrue(retained.isHeld)
        assertEquals(2, released.engageCalls)
        assertTrue(released.isHeld)
    }

    @Test
    fun `engaging twice does not re-acquire`() {
        val first = FakeHandle()
        val second = FakeHandle()
        val set = LockSet(listOf({ first }, { second }))

        set.engage()
        set.engage()

        assertEquals(1, first.engageCalls)
        assertEquals(1, second.engageCalls)
    }

    @Test
    fun `can be re-engaged after disengage`() {
        val first = FakeHandle()
        val set = LockSet(listOf({ first }))

        set.engage()
        set.disengage()
        set.engage()

        assertTrue(first.isHeld)
        assertEquals(2, first.engageCalls)
        assertTrue(set.isHeld)
    }

    @Test
    fun `disengage before engage is a no-op`() {
        val first = FakeHandle()
        val set = LockSet(listOf({ first }))

        set.disengage()

        assertEquals(0, first.disengageCalls)
        assertFalse(set.isHeld)
    }
}
