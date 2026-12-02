package io.github.teamclouday.androidMic.domain.service

/**
 * A set of lazily-created locks that are engaged and released together.
 *
 * Each factory is tried in order. A factory or an individual lock failing to
 * engage never aborts the set: the failure is reported, the half-created
 * handle is released immediately if it may be held, and the locks that did
 * engage stay held. This is what stops a partially acquired Wi-Fi lock set
 * from leaking when the platform refuses the second lock type.
 *
 * On [disengage] every held handle is released. A handle whose release threw
 * stays in the set (and keeps [isHeld] true) instead of being dropped: the
 * next [disengage] retries it, and only a released handle is removed.
 *
 * The set is engaged once while a connection is up and released once when it
 * tears down; repeated calls are no-ops.
 */
class LockSet(
    private val factories: List<() -> LockHandle>,
    private val onFailure: (Throwable) -> Unit = {},
) {

    private val held = mutableListOf<LockHandle>()

    val isHeld: Boolean
        @Synchronized get() = held.any { it.isHeld }

    @Synchronized
    fun engage() {
        if (held.isNotEmpty()) return
        factories.forEach { factory ->
            var handle: LockHandle? = null
            try {
                handle = factory()
                handle.engage()
                held += handle
            } catch (e: Exception) {
                // A created handle may already hold its platform lock even
                // though engage() threw; release it before dropping the
                // reference so a partial acquire can never leak.
                handle?.let { created -> runCatching { created.disengage() } }
                onFailure(e)
            }
        }
    }

    @Synchronized
    fun disengage() {
        val stillHeld = mutableListOf<LockHandle>()
        for (handle in held) {
            val released = runCatching { handle.disengage() }.isSuccess
            // A failing release keeps its handle in the set for a retry; the
            // same applies if the platform still reports the lock held after
            // a call that returned normally.
            if (!released || handle.isHeld) stillHeld += handle
        }
        held.clear()
        held += stillHeld
    }
}
