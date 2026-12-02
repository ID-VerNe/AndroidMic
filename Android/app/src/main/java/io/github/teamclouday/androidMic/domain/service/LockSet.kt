package io.github.teamclouday.androidMic.domain.service

/**
 * A set of lazily-created locks that are engaged and released together.
 *
 * Each factory occupies a fixed slot by index. A factory or an individual
 * lock failing to engage never aborts the set: the failure is reported,
 * the half-created handle is released immediately if it may be held, and
 * the locks that did engage stay held. This is what stops a partially
 * acquired Wi-Fi lock set from leaking when the platform refuses the
 * second lock type.
 *
 * [engage] reconciles the slots instead of treating the set as all-or-
 * nothing: a slot that already holds its lock is skipped, an empty or
 * released slot is filled. A reconnect after a partial release therefore
 * re-acquires only the locks that went away, without double-acquiring
 * the ones still held.
 *
 * On [disengage] every slot is released. A handle whose release threw
 * stays in its slot (and keeps [isHeld] true) instead of being dropped:
 * the next [disengage] retries it, and only a released handle clears the
 * slot.
 */
class LockSet(
    private val factories: List<() -> LockHandle>,
    private val onFailure: (Throwable) -> Unit = {},
) {

    private val slots = MutableList<LockHandle?>(factories.size) { null }

    val isHeld: Boolean
        @Synchronized get() = slots.any { runCatching { it?.isHeld == true }.getOrDefault(false) }

    @Synchronized
    fun engage() {
        factories.forEachIndexed { index, factory ->
            val existing = slots[index]
            val alreadyHeld = runCatching { existing?.isHeld == true }.getOrDefault(false)
            if (alreadyHeld) return@forEachIndexed
            var handle = existing
            try {
                if (handle == null) handle = factory()
                handle.engage()
                slots[index] = handle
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
        slots.forEachIndexed { index, handle ->
            handle ?: return@forEachIndexed
            val released = runCatching { handle.disengage() }
                .onFailure { onFailure(it) }
                .isSuccess
            // Reading the state must not abort the walk: if it fails, keep
            // the slot so the next disengage can retry.
            val stillHeld = runCatching { handle.isHeld }.getOrElse { true }
            if (released && !stillHeld) slots[index] = null
        }
    }
}
