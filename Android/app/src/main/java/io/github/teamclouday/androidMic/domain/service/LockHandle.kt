package io.github.teamclouday.androidMic.domain.service

/**
 * One connection-scoped performance lock.
 *
 * Implementations must make [engage] and [disengage] idempotent: a lock is
 * engaged once while the stream is up and released once when it tears down,
 * regardless of how many connect/disconnect callbacks arrive.
 */
interface LockHandle {
    val isHeld: Boolean
    fun engage()
    fun disengage()
}
