package com.upscaler.companion.work

import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.PendingIngestEntity
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import java.util.concurrent.ConcurrentHashMap

/**
 * Coordinates in-process transfer locks so [UidtTransferJobService], [IngestWorker], and
 * [SaveWorker] never upload or download the same item twice, and reconciles unfinished Room queue
 * rows on process startup (e.g. after Android Task Manager stops).
 */
object TransferCoordinator {
    private val activeKeys = ConcurrentHashMap.newKeySet<String>()
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

    fun tryAcquire(key: String): Boolean = activeKeys.add(key)

    fun release(key: String) {
        activeKeys.remove(key)
    }

    fun isActive(key: String): Boolean = key in activeKeys

    suspend inline fun <T> withLock(key: String, block: () -> T): T? {
        if (!tryAcquire(key)) return null
        return try {
            block()
        } finally {
            release(key)
        }
    }

    /**
     * Called from [UpscalerApp.onCreate] to recover cleanly after an Android Task Manager kill or
     * process restart by re-enqueuing any unfinished, non-refused rows in `PendingIngestDb`.
     */
    fun reconcileOnStart(app: UpscalerApp) {
        scope.launch {
            runCatching {
                if (!app.vault.current().isPaired) return@runCatching
                val dao = app.db.dao()
                val pending = dao.getAll().filter { !it.refused }
                if (pending.isNotEmpty()) {
                    val kinds = buildSet {
                        if (pending.any { it.kind == PendingIngestEntity.KIND_LINK }) add(IngestWorker.Kind.LINKS)
                        if (pending.any { it.kind == PendingIngestEntity.KIND_MEDIA }) add(IngestWorker.Kind.FILES)
                        if (pending.any { it.kind == PendingIngestEntity.KIND_MAKE }) add(IngestWorker.Kind.MAKE)
                    }
                    if (kinds.isNotEmpty()) {
                        IngestWorker.enqueue(app, *kinds.toTypedArray(), byUser = false)
                    }
                }
                if (dao.sent().isNotEmpty()) {
                    FollowWorker.enqueue(app, later = false)
                }
            }
        }
    }
}
