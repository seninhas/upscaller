package com.upscaler.companion

import android.app.Application
import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.Uri
import coil.Coil
import coil.ImageLoader
import coil.ImageLoaderFactory
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.DiagLog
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
import com.upscaler.companion.data.SentItemEntity
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.data.TokenVault
import com.upscaler.companion.data.clearPrivateSharedCache
import com.upscaler.companion.work.FollowWorker
import com.upscaler.companion.work.IngestWorker
import com.upscaler.companion.work.PhoneCheck
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import java.io.File
import java.io.IOException
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

class UpscalerApp : Application(), ImageLoaderFactory {
    lateinit var vault: TokenVault
        private set
    lateinit var db: PendingIngestDb
        private set
    lateinit var api: ApiClient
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
        api = ApiClient(phoneId = prefs.phoneId, isPrivateUnlocked = { privateGalleryUnlocked.get() })
        waker = PcWaker(api, diag)
        discovery = LanDiscovery(this)
        finder = PcFinder(vault, api, discovery, diag)
        createNotificationChannels()
        registerWifiSyncTrigger()
    }

    override fun newImageLoader(): ImageLoader {
        val authClient = api.httpClient.newBuilder()
            .addInterceptor { chain ->
                val orig = chain.request()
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
                chain.proceed(req)
            }
            .build()
        return ImageLoader.Builder(this)
            .okHttpClient(authClient)
            .crossfade(true)
            .build()
    }

    /** Outlives the screen it is started from while the phone check completes and reports to PC. */
    fun startPhoneCheck() {
        appScope.launch { phoneCheck.run() }
    }

    /** Queues links for the PC, once each, and starts sending them. */
    suspend fun queueLinks(urls: List<String>, mode: IngestMode) {
        if (urls.isEmpty()) return
        val dao = db.dao()
        val wish = prefs.wishFor(mode)
        for (url in urls) {
            val waiting = dao.findByUrl(url)
            if (waiting != null) {
                dao.askAgain(waiting.id, mode.wire, wish.style?.wire, wish.size?.wire)
            } else {
                dao.insert(
                    PendingIngestEntity(
                        kind = PendingIngestEntity.KIND_LINK,
                        url = url,
                        displayName = LinkRules.label(url),
                        modeWire = mode.wire,
                        wishStyle = wish.style?.wire,
                        wishSize = wish.size?.wire,
                    )
                )
            }
        }
        IngestWorker.enqueue(this, IngestWorker.Kind.LINKS, byUser = true)
    }

    /** Stages local media URIs into app-private storage and starts uploading them. Returns staged count. */
    suspend fun stageMedia(uris: List<Uri>, mode: IngestMode): Int {
        if (uris.isEmpty()) return 0
        val dao = db.dao()
        val wish = prefs.wishFor(mode)
        var count = 0
        var lastError: Exception? = null
        for (uri in uris) {
            try {
                val entity = MediaStager.stageUri(this, uri, mode, wish)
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
        db.dao().insert(
            from.copy(
                kind = PendingIngestEntity.KIND_MAKE,
                // The photo's own name says what the PC gets; this is what the user reads.
                url = staged?.displayName,
                maskPath = maskFile?.absolutePath,
                refPathsJson = PendingIngestEntity.encodeRefPathsJson(cleanRefs.map { it.absolutePath }),
                sourceUrl = cleanUrl,
                modelOverride = cleanModel,
                displayName = request.prompt.replace(Regex("\\s+"), " ").take(80),
                request = request.copy(
                    photo = staged != null,
                    mask = hasMask,
                    sourceUrl = cleanUrl,
                    refCount = cleanRefs.size,
                    modelOverride = cleanModel,
                ).toJson(),
            )
        )
        IngestWorker.enqueue(this, IngestWorker.Kind.MAKE, byUser = true)
    }

    /** The PC's state, keeping what is worth knowing while it is away. */
    suspend fun health(cfg: ServerConfig): PcHealth = api.health(cfg).also {
        if (cfg.token == vault.current().token) prefs.remember(it)
    }

    /**
     * Whether the paired PC answers, also at a new address. With [wake], and if the user turned
     * that on, it is woken from sleep; [onWaking] is called when that starts.
     */
    suspend fun reachPc(wake: Boolean, onWaking: suspend () -> Unit = {}): Boolean {
        if (!vault.current().isPaired) return false
        if (api.ping(vault.current())) return true
        val target = prefs.wakeTarget.value
        if (wake && prefs.wakePc.value && target != null) {
            onWaking()
            if (waker.wake(vault.current(), target)) return true
        }
        return finder.find()
    }

    /** Pairs with a PC, and forgets what was known about another one. */
    fun pairWith(cfg: ServerConfig) {
        val other = vault.current().token != cfg.token
        vault.save(cfg)
        if (other) {
            prefs.forgetPc()
            appScope.launch { db.dao().forgetSent() }
        }
        syncNow()
    }

    /** Follows items on the PC that this phone sent, to tell when they are finished. */
    suspend fun follow(items: List<SentItemEntity>) {
        if (items.isEmpty()) return
        items.forEach { db.dao().insertSent(it) }
        FollowWorker.enqueue(this)
    }

    /** The user asked to send what waits: that includes items the PC refused before. */
    fun syncNow() {
        appScope.launch {
            db.dao().clearRefusals()
            IngestWorker.enqueue(this@UpscalerApp, byUser = true)
        }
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
                description = "Shows upload and download progress with your Upscaler PC over Wi-Fi."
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
    }

    /**
     * Automatically triggers WorkManager sync of the dual offline queue (URLs + staged media)
     * whenever the phone joins a Wi-Fi network.
     */
    private fun registerWifiSyncTrigger() {
        val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return
        val req = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .build()
        runCatching {
            cm.registerNetworkCallback(req, object : ConnectivityManager.NetworkCallback() {
                override fun onAvailable(network: Network) {
                    appScope.launch {
                        if (vault.current().isPaired && db.dao().count() > 0) {
                            IngestWorker.enqueue(this@UpscalerApp)
                        }
                    }
                }
            })
        }
    }

    companion object {
        const val CHANNEL_SYNC = "upscaler_sync"
        const val CHANNEL_FOLLOW = "upscaler_follow"
        const val CHANNEL_DONE = "upscaler_done"

        const val NOTIF_SYNC = 4101
        const val NOTIF_SYNC_DONE = 4102
        const val NOTIF_SYNC_MAKE = 4103
        const val NOTIF_DONE = 4104
        const val NOTIF_FOLLOW = 4105
        const val NOTIF_SAVE_BASE = 5000
    }
}
