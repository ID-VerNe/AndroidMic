package io.github.teamclouday.androidMic.domain.service

/**
 * Idempotent holder for one connection-scoped wake lock.
 *
 * The acquire/release actions are injected so the lifecycle can be unit tested
 * without the Android framework. Semantics:
 * - [engage] acquires only when released, [disengage] releases only when held;
 * - repeated calls never double-acquire or double-release;
 * - a throwing [acquire] leaves the holder released, so a later [engage] retries
 *   instead of pinning a lock that was never taken.
 *
 * Instances are touched from the service handler thread, hence [Synchronized].
 */
class StreamWakeLock(
    private val acquire: () -> Unit,
    private val release: () -> Unit,
) : LockHandle {

    private var held = false

    override val isHeld: Boolean
        @Synchronized get() = held

    @Synchronized
    override fun engage() {
        if (held) return
        acquire()
        held = true
    }

    @Synchronized
    override fun disengage() {
        if (!held) return
        held = false
        release()
    }
}
