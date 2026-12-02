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
        held.forEach { runCatching { it.disengage() } }
        held.clear()
    }
}
