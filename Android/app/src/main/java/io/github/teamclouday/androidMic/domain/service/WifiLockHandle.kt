package io.github.teamclouday.androidMic.domain.service

/**
 * One platform lock that can be acquired and released; substituted by a fake
 * in JVM unit tests so the handle does not depend on `WifiManager`.
 */
internal interface PlatformWifiLock {
    val isHeld: Boolean
    fun acquire()
    fun release()
}

/**
 * Idempotent holder for one Wi-Fi lock.
 *
 * The platform lock is created through [lockFactory] so the acquire/release
 * lifecycle can be exercised without the Android framework. Semantics:
 * - [engage] acquires only when released; [disengage] releases only when held;
 * - repeated calls never double-acquire or double-release;
 * - if [acquire] throws after the platform reports the lock held, the lock is
 *   released before the exception propagates, so a half-acquired lock never
 *   leaks;
 * - the reference is cleared only after [release] returns, so a throwing
 *   release keeps the reference for the next [disengage] retry (issue #63).
 */
internal class WifiLockHandle(
    private val lockFactory: () -> PlatformWifiLock,
) : LockHandle {

    private var lock: PlatformWifiLock? = null

    override val isHeld: Boolean
        @Synchronized get() = lock?.isHeld == true

    @Synchronized
    override fun engage() {
        if (lock?.isHeld == true) return
        val acquired = lockFactory()
        try {
            acquired.acquire()
        } catch (e: Exception) {
            // A created lock may already hold the platform lock even though
            // acquire() threw; release it before dropping the reference.
            if (acquired.isHeld) acquired.release()
            throw e
        }
        lock = acquired
    }

    @Synchronized
    override fun disengage() {
        val current = lock ?: return
        if (!current.isHeld) {
            lock = null
            return
        }
        // Clear the reference only after release succeeds; a throwing release
        // leaves it in place so the next disengage can retry the same lock.
        current.release()
        lock = null
    }
}
