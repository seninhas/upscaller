package com.upscaler.companion

import android.app.Application
import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.Context
import android.graphics.Bitmap
import android.net.Uri
import android.os.Build
import coil.Coil
import coil.ImageLoader
import coil.ImageLoaderFactory
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.DiagLog
import com.upscaler.companion.data.EndpointRouter
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.LanDiscovery
import com.upscaler.companion.data.LanGuard
import com.upscaler.companion.data.LinkRules
import com.upscaler.companion.data.MakeRequest
import com.upscaler.companion.data.MediaStager
import com.upscaler.companion.data.PcFinder
import com.upscaler.companion.data.PcHealth
import com.upscaler.companion.data.PcWaker
import com.upscaler.companion.data.PendingIngestDb
import com.upscaler.companion.data.PendingIngestEntity
import com.upscaler.companion.data.PhysicalUnmeteredTracker
import com.upscaler.companion.data.Quad
import com.upscaler.companion.data.Scan
import com.upscaler.companion.data.SentItemEntity
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.data.TokenVault
import com.upscaler.companion.data.clearPrivateSharedCache
import com.upscaler.companion.work.BackupWorker
import com.upscaler.companion.work.FollowWorker
import com.upscaler.companion.work.IngestWorker
import com.upscaler.companion.work.PhoneCheck
import com.upscaler.companion.work.PostWorker
import com.upscaler.companion.work.ShortFollowService
import com.upscaler.companion.work.TransferCoordinator
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import okhttp3.Call
import java.io.File
import java.io.IOException
import java.time.LocalDateTime
import java.time.format.DateTimeFormatter
import java.util.Locale
import java.util.UUID
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

class UpscalerApp : Application(), ImageLoaderFactory {
    lateinit var vault: TokenVault
        private set
    lateinit var db: PendingIngestDb
        private set
    lateinit var api: ApiClient
        private set
    lateinit var router: EndpointRouter
        private set
    lateinit var unmeteredTracker: PhysicalUnmeteredTracker
        private set
    lateinit var discovery: LanDiscovery
        private set
    lateinit var finder: PcFinder
        private set
    lateinit var diag: DiagLog
        private set
    lateinit var prefs: AppPrefs
        private set
    lateinit var waker: PcWaker
        private set
    val phoneCheck by lazy { PhoneCheck(this) }

    /** True while MainActivity's command deck holds an active foreground SSE connection. */
    val foregroundDeckActive = AtomicBoolean(false)

    /** True only while the user has explicitly unlocked Cubiculum's private gallery on this screen. */
    val privateGalleryUnlocked = AtomicBoolean(false)

    private val _privateUnlocked = MutableStateFlow(false)
    val privateUnlocked: StateFlow<Boolean> = _privateUnlocked.asStateFlow()

    /** Suppresses one background auto-lock when handing off to PlayerActivity or the Share chooser. */
    val suppressNextStopLock = AtomicBoolean(false)

    private val startedActivities = AtomicInteger(0)

    /** True whenever at least one activity in this app is currently visible to the user. */
    val isVisible: Boolean get() = startedActivities.get() > 0

    /** Fires each time the PC accepts a link. */
    val linkSent = MutableSharedFlow<Unit>(extraBufferCapacity = 8)

    fun unlockPrivateGallery() {
        privateGalleryUnlocked.set(true)
        _privateUnlocked.value = true
    }

    /** Immediately locks Cubiculum's private vault and purges private thumbnails and cached files. */
    fun lockPrivateGallery() {
        privateGalleryUnlocked.set(false)
        _privateUnlocked.value = false
        suppressNextStopLock.set(false)
        runCatching {
            val mem = Coil.imageLoader(this).memoryCache ?: return@runCatching
            val toRemove = mem.keys.filter { key ->
                key.key.contains("cub:") || key.key.contains("/api/v1/cubiculum/works/")
            }
            toRemove.forEach { mem.remove(it) }
        }
        clearPrivateSharedCache(this)
    }

    fun onActivityStarted() {
        startedActivities.incrementAndGet()
        suppressNextStopLock.set(false)
    }

    /**
     * Tracks foreground activity transitions across MainActivity and PlayerActivity.
     * Returns true when the app has genuinely moved to the background (not a config change or
     * suppressed handoff) and the private vault was locked.
     */
    fun onActivityStopped(isChangingConfigurations: Boolean): Boolean {
        val remaining = startedActivities.updateAndGet { (it - 1).coerceAtLeast(0) }
        if (remaining > 0 || isChangingConfigurations) return false
        if (suppressNextStopLock.compareAndSet(true, false)) return false
        lockPrivateGallery()
        return true
    }

    private val appScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

    override fun onCreate() {
        super.onCreate()
        diag = DiagLog(this).apply { watchCrashes() }
        appScope.launch { diag.add("App process started") }
        vault = TokenVault(this)
        db = PendingIngestDb.get(this)
        prefs = AppPrefs(this)
        api = ApiClient(
            phoneId = prefs.phoneId,
            isPrivateUnlocked = { privateGalleryUnlocked.get() },
            hostResolver = { cfg -> if (::router.isInitialized) router.currentHost(cfg) else cfg.activeHost() },
            onSpkiUpgraded = { pin ->
                vault.updateSpkiPin(pin)
                appScope.launch { diag.add("Upgraded pairing to SPKI-pinned TLS 1.3") }
            },
        )
        router = EndpointRouter.create(api, vault, diag)
        waker = PcWaker(api, diag)
        discovery = LanDiscovery(this)
        finder = PcFinder(vault, api, discovery, diag)
        unmeteredTracker = PhysicalUnmeteredTracker(
            context = this,
            onPhysicalUnmeteredAvailable = {
                appScope.launch {
                    if (vault.current().isPaired && db.dao().count() > 0) {
                        IngestWorker.enqueue(this@UpscalerApp)
                    }
                }
            },
            onTopologyChanged = { router.invalidate() },
        ).also { it.start() }
        createNotificationChannels()
        TransferCoordinator.reconcileOnStart(this)
    }

    override fun newImageLoader(): ImageLoader {
        val dynamicFactory = Call.Factory { orig ->
            val cfg = vault.current()
            val req = if (cfg.isPaired && LanGuard.isPrivateLanHost(orig.url.host)) {
                orig.newBuilder()
                    .header("Authorization", "Bearer ${cfg.token}")
                    .header(ApiClient.PHONE_HEADER, prefs.phoneId)
                    .apply {
                        if (privateGalleryUnlocked.get()) {
                            header(ApiClient.PRIVATE_HEADER, "1")
                        }
                    }
                    .build()
            } else {
                orig
            }
            api.httpClientFor(cfg).newCall(req)
        }
        return ImageLoader.Builder(this)
            .callFactory(dynamicFactory)
            .allowRgb565(Build.VERSION.SDK_INT < 34)
            .crossfade(true)
            .build()
    }

    /** Outlives the screen it is started from while the phone check completes and reports to PC. */
    fun startPhoneCheck() {
        appScope.launch { phoneCheck.run() }
    }

    /** Queues links for the PC, once each, and starts sending them. */
    suspend fun queueLinks(urls: List<String>, mode: IngestMode, presetId: String? = null) {
        if (urls.isEmpty()) return
        val dao = db.dao()
        val wish = prefs.wishFor(mode)
        val cleanPreset = presetId?.trim()?.takeIf { it.isNotEmpty() }
        for (url in urls) {
            val waiting = dao.findByUrl(url)
            if (waiting != null) {
                dao.askAgain(waiting.id, mode.wire, wish.style?.wire, wish.size?.wire, cleanPreset)
            } else {
                dao.insert(
                    PendingIngestEntity(
                        kind = PendingIngestEntity.KIND_LINK,
                        url = url,
                        displayName = LinkRules.label(url),
                        modeWire = mode.wire,
                        wishStyle = wish.style?.wire,
                        wishSize = wish.size?.wire,
                        presetId = cleanPreset,
                    )
                )
            }
        }
        IngestWorker.enqueue(this, IngestWorker.Kind.LINKS, byUser = true)
    }

    /** Stages local media URIs into app-private storage and starts uploading them. Returns staged count. */
    suspend fun stageMedia(
        uris: List<Uri>,
        mode: IngestMode,
        presetId: String? = null,
        trimStartMs: Long? = null,
        trimEndMs: Long? = null,
    ): Int {
        if (uris.isEmpty()) return 0
        val dao = db.dao()
        val wish = prefs.wishFor(mode)
        var count = 0
        var lastError: Exception? = null
        val applyTrim = uris.size == 1
        for (uri in uris) {
            try {
                val entity = MediaStager.stageUri(
                    context = this,
                    uri = uri,
                    mode = mode,
                    wish = wish,
                    presetId = presetId,
                    trimStartMs = if (applyTrim) trimStartMs else null,
                    trimEndMs = if (applyTrim) trimEndMs else null,
                )
                dao.insert(entity)
                count++
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                lastError = e
            }
        }
        if (count > 0) {
            IngestWorker.enqueue(this, IngestWorker.Kind.FILES, byUser = true)
        } else if (lastError != null) {
            throw lastError
        }
        return count
    }

    /** Queues a straightened old photo; the PC repairs and enlarges it. Goes on when the screen is closed. */
    suspend fun sendScan(photo: Bitmap, corners: Quad, faces: Boolean) = appScope.async {
        val file = File(File(filesDir, "staged").apply { mkdirs() }, "${UUID.randomUUID()}.jpg")
        try {
            val straight = Scan.straighten(photo, corners)
            val written = try {
                file.outputStream().use { straight.compress(Bitmap.CompressFormat.JPEG, 95, it) }
            } finally {
                straight.recycle()
            }
            if (!written) throw IOException("The scan could not be saved on this phone.")
            db.dao().insert(
                PendingIngestEntity(
                    kind = PendingIngestEntity.KIND_MEDIA,
                    stagedPath = file.absolutePath,
                    displayName = "Scan ${LocalDateTime.now().format(DateTimeFormatter.ofPattern("yyyy-MM-dd HH.mm.ss", Locale.ROOT))}.jpg",
                    mimeType = "image/jpeg",
                    sizeBytes = file.length(),
                    modeWire = IngestMode.UPSCALE.wire,
                    oldPhoto = true,
                    faces = faces,
                )
            )
        } catch (e: Exception) {
            file.delete()
            throw e
        }
        IngestWorker.enqueue(this@UpscalerApp, IngestWorker.Kind.FILES, byUser = true)
    }.await()

    /** Whether [urls] is one page with pictures to choose from. Takes the PC a second or two. */
    suspend fun isGallery(urls: List<String>): Boolean {
        val url = urls.singleOrNull()?.takeIf { AppPrefs.GALLERY in prefs.features.value && LinkRules.mayBeGallery(it) } ?: return false
        return try {
            api.isGallery(vault.current(), url)
        } catch (e: IOException) {
            // Then it is sent like any other link.
            false
        }
    }

    /** Queues a creation for the PC, with optional staged photo, mask PNG, and up to 4 reference photos. */
    suspend fun queueMake(
        request: MakeRequest,
        staged: PendingIngestEntity?,
        maskFile: File? = null,
        refFiles: List<File> = emptyList(),
    ) {
        val from = staged ?: PendingIngestEntity(kind = PendingIngestEntity.KIND_MAKE, displayName = "")
        val hasMask = maskFile != null
        val cleanRefs = refFiles.take(4)
        val cleanUrl = request.sourceUrl?.trim()?.takeIf { it.isNotEmpty() }
        val cleanModel = request.modelOverride?.trim()?.takeIf { it.isNotEmpty() }
        val cleanSourceWork = request.sourceWorkId?.trim()?.takeIf { it.isNotEmpty() }
        val spotJson = request.filmSpot?.toJson()
        db.dao().insert(
            from.copy(
                kind = PendingIngestEntity.KIND_MAKE,
                // The photo's own name says what the PC gets; this is what the user reads.
                url = staged?.displayName,
                maskPath = maskFile?.absolutePath,
                refPathsJson = PendingIngestEntity.encodeRefPathsJson(cleanRefs.map { it.absolutePath }),
                sourceUrl = cleanUrl,
                modelOverride = cleanModel,
                sourceWorkId = cleanSourceWork,
                filmSpotJson = spotJson,
                displayName = request.prompt.replace(Regex("\\s+"), " ").take(80),
                request = request.copy(
                    photo = staged != null,
                    mask = hasMask,
                    sourceUrl = cleanUrl,
                    refCount = cleanRefs.size,
                    modelOverride = cleanModel,
                    sourceWorkId = cleanSourceWork,
                ).toJson(),
            )
        )
        IngestWorker.enqueue(this, IngestWorker.Kind.MAKE, byUser = true)
    }

    /** The PC's state, keeping what is worth knowing while it is away. */
    suspend fun health(cfg: ServerConfig): PcHealth = api.health(cfg).also { h ->
        if (cfg.token == vault.current().token) {
            prefs.remember(h)
            h.endpoints?.let { ep -> vault.updateEndpoints(ep.lan, ep.tailscale) }
            if (AppPrefs.PRESETS in h.features) {
                appScope.launch {
                    runCatching { api.presets(vault.current()) }
                        .onSuccess { prefs.savePresets(it) }
                }
            }
            if (cfg.spkiSha256.isNullOrBlank() && !h.spki.isNullOrBlank()) {
                appScope.launch {
                    val pin = api.bootstrapSpkiPin(vault.current())
                    if (pin != null) vault.updateSpkiPin(pin)
                }
            }
        }
    }

    /**
     * Whether the paired PC answers over LAN or Tailscale (Happy-Eyeballs), also at a new address.
     * With [wake], and if the user turned that on, it is woken from sleep; [onWaking] is called when that starts.
     */
    suspend fun reachPc(wake: Boolean, onWaking: suspend () -> Unit = {}): Boolean {
        val cfg = vault.current()
        if (!cfg.isPaired) return false
        if (router.resolve(cfg) != null) return true
        if (api.ping(cfg)) return true
        val target = prefs.wakeTarget.value
        if (wake && prefs.wakePc.value && target != null) {
            onWaking()
            if (waker.wake(cfg, target)) {
                router.invalidate()
                return true
            }
        }
        return finder.find().also { found -> if (found) router.invalidate() }
    }

    /** Pairs with a PC, and forgets what was known about another one. */
    fun pairWith(cfg: ServerConfig) {
        val other = vault.current().token != cfg.token
        router.invalidate()
        vault.save(cfg)
        if (other) {
            prefs.forgetPc()
            BackupWorker.schedule(this)
            appScope.launch {
                db.dao().forgetSent()
                db.dao().forgetBackedUp()
            }
        }
        syncNow()
    }

    /** Follows items on the PC that this phone sent, to tell when they are finished. */
    suspend fun follow(items: List<SentItemEntity>) {
        if (items.isEmpty()) return
        items.forEach { db.dao().insertSent(it) }
        if (isVisible && !foregroundDeckActive.get()) {
            ShortFollowService.startIfVisible(this)
        }
        FollowWorker.enqueue(this)
    }

    /** The user asked to send what waits: that includes items the PC refused before. */
    fun syncNow() {
        appScope.launch {
            db.dao().clearRefusals()
            IngestWorker.enqueue(this@UpscalerApp, byUser = true)
        }
    }

    /** Gets what the PC has for this phone: small things at once, files as soon as the network allows. */
    fun receiveNow() {
        if (!PostWorker.wanted(this)) return
        PostWorker.enqueue(this)
        appScope.launch { PostWorker.fetchSmall(this@UpscalerApp) }
    }

    /** Resumes background follow tracking once the foreground deck closes, if items remain in flight. */
    fun resumeFollowIfNeeded() {
        appScope.launch {
            if (vault.current().isPaired && db.dao().sent().isNotEmpty()) {
                FollowWorker.enqueue(this@UpscalerApp)
            }
        }
    }

    private fun createNotificationChannels() {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        nm.createNotificationChannel(
            NotificationChannel(
                CHANNEL_SYNC,
                "PC Sync & Uploads",
                NotificationManager.IMPORTANCE_LOW
            ).apply {
                description = "Shows upload and download progress with your Officina PC over Wi-Fi."
            }
        )
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_FOLLOW, "Progress on your PC", NotificationManager.IMPORTANCE_LOW).apply {
                description = "Shown while your PC works on something you sent."
                setShowBadge(false)
            }
        )
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_DONE, "Finished", NotificationManager.IMPORTANCE_DEFAULT).apply {
                description = "When something you sent is ready, or didn't work."
            }
        )
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_POST, "From your PC", NotificationManager.IMPORTANCE_DEFAULT).apply {
                description = "Files, links and texts your PC sent to this phone."
            }
        )
    }

    companion object {
        const val CHANNEL_SYNC = "upscaler_sync"
        const val CHANNEL_FOLLOW = "upscaler_follow"
        const val CHANNEL_DONE = "upscaler_done"
        const val CHANNEL_POST = "nuntius_post"

        const val NOTIF_SYNC = 4101
        const val NOTIF_SYNC_DONE = 4102
        const val NOTIF_SYNC_MAKE = 4103
        const val NOTIF_DONE = 4104
        const val NOTIF_FOLLOW = 4105
        const val NOTIF_SHORT_FOLLOW = 4106
        const val NOTIF_PUSH_WAKE = 4107
        const val NOTIF_POST = 4108
        const val NOTIF_BACKUP = 4109
        const val NOTIF_SAVE_BASE = 5000
    }
}
