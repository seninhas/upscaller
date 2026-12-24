package com.upscaler.companion.bubble

import android.animation.ValueAnimator
import android.annotation.SuppressLint
import android.app.AppOpsManager
import android.app.Notification
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.content.res.Configuration
import android.graphics.PixelFormat
import android.graphics.drawable.GradientDrawable
import android.os.Build
import android.os.IBinder
import android.provider.Settings
import android.util.Log
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import android.view.WindowInsets
import android.view.WindowManager
import android.widget.ImageView
import androidx.compose.ui.graphics.toArgb
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import com.upscaler.companion.R
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.ui.BubbleActivity
import com.upscaler.companion.ui.MainActivity
import com.upscaler.companion.ui.UpscalerColors
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.launch
import kotlin.math.hypot

/**
 * Keeps the floating bubble over other apps. Tapping it opens [BubbleActivity], which can read the
 * copied link: Android shows the clipboard only to the app that has focus.
 */
class BubbleService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val app get() = application as UpscalerApp
    private lateinit var wm: WindowManager
    private lateinit var appOps: AppOpsManager
    private var bubble: BubbleView? = null
    private var bin: ImageView? = null
    private var snap: ValueAnimator? = null
    private var tick: Job? = null
    @SuppressLint("RtlHardcoded") // x counts from the left, whatever the language.
    private val at = overlayParams().apply { gravity = Gravity.TOP or Gravity.LEFT }

    private val permissionWatch = AppOpsManager.OnOpChangedListener { _, _ ->
        scope.launch {
            if (!Settings.canDrawOverlays(this@BubbleService)) {
                app.diag.add("Permission to show over other apps was taken away")
                turnOff()
            }
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        wm = getSystemService(WINDOW_SERVICE) as WindowManager
        appOps = getSystemService(APP_OPS_SERVICE) as AppOpsManager
        // The window first: from Android 15, a visible one is what allows starting in the background.
        val shown = Settings.canDrawOverlays(this) && runCatching { showBubble() }
            .onFailure { noteFailure("Could not show the bubble", it) }.isSuccess
        val started = runCatching {
            val type = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE
            } else {
                0
            }
            ServiceCompat.startForeground(this, NOTIF_ID, notification(), type)
        }.onFailure { noteFailure("Could not keep the bubble running", it) }.isSuccess
        app.diag.add("Bubble service started: shown $shown, foreground $started")
        if (!shown || !started) {
            stopSelf()
            return
        }
        appOps.startWatchingMode(AppOpsManager.OPSTR_SYSTEM_ALERT_WINDOW, packageName, permissionWatch)
        watchQueue()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_HIDE) {
            turnOff()
            return START_NOT_STICKY
        }
        return if (bubble != null) START_STICKY else START_NOT_STICKY
    }

    private fun noteFailure(what: String, e: Throwable) {
        Log.w(TAG, what, e)
        app.diag.add("$what: ${e.javaClass.simpleName} ${e.message.orEmpty()}")
    }

    override fun onDestroy() {
        app.diag.add("Bubble service stopped")
        scope.cancel()
        appOps.stopWatchingMode(permissionWatch)
        snap?.cancel()
        hideBin()
        bubble?.let { runCatching { wm.removeViewImmediate(it) } }
        bubble = null
        super.onDestroy()
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        snap?.cancel()
        hideBin()
        // Once the screen has its new size.
        bubble?.post { rest(animate = false) }
    }

    private fun turnOff() {
        app.bubble.setEnabled(false)
        stopSelf()
    }

    private fun watchQueue() {
        scope.launch {
            app.db.dao().observeAll().collect { items ->
                val links = items.filter { it.isLink }
                bubble?.run { look = look.copy(waiting = links.size, failed = links.any { it.lastError != null }) }
            }
        }
        scope.launch {
            app.linkSent.collect {
                tick?.cancel()
                tick = scope.launch {
                    bubble?.run { look = look.copy(sent = true) }
                    delay(TICK_MS)
                    bubble?.run { look = look.copy(sent = false) }
                }
            }
        }
        scope.launch { probes.collect { it.complete(probe()) } }
        scope.launch {
            panelOpen.collect { bubble?.visibility = if (it) View.GONE else View.VISIBLE }
        }
    }

    /** For the phone check: how the bubble is doing, and then a tap on it. */
    private fun probe(): Probe {
        val view = bubble ?: return Probe(visible = false, drawn = false, detail = "no window", tapError = null)
        val visible = view.isAttachedToWindow && view.windowVisibility == View.VISIBLE
        val (w, h) = area()
        val detail = "at ${at.x},${at.y} in $w x $h"
        val drawn = view.drawn
        val error = runCatching { openPanel() }.exceptionOrNull()
        return Probe(visible, drawn, detail, error?.let { "${it.javaClass.simpleName} ${it.message.orEmpty()}" })
    }

    // ---- The window

    private fun overlayParams() = WindowManager.LayoutParams(
        WindowManager.LayoutParams.WRAP_CONTENT,
        WindowManager.LayoutParams.WRAP_CONTENT,
        WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY,
        WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE,
        PixelFormat.TRANSLUCENT,
    )

    /** The size of the screen without the system bars and cutout, where overlays are placed. */
    private fun area(): Pair<Int, Int> {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val m = wm.currentWindowMetrics
            val bars = m.windowInsets.getInsetsIgnoringVisibility(
                WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout()
            )
            return m.bounds.width() - bars.left - bars.right to m.bounds.height() - bars.top - bars.bottom
        }
        return resources.displayMetrics.run { widthPixels to heightPixels }
    }

    @SuppressLint("ClickableViewAccessibility") // Dragger sends taps through performClick().
    private fun showBubble() {
        val view = BubbleView(this)
        view.setOnClickListener { openPanel() }
        view.setOnTouchListener(Dragger())
        val (w, h) = area()
        app.bubble.position.toXy(w, h, view.sizePx).let { (x, y) -> at.x = x; at.y = y }
        wm.addView(view, at)
        bubble = view
    }

    private fun openPanel() {
        startActivity(Intent(this, BubbleActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
    }

    private fun moveTo(x: Int, y: Int) {
        val view = bubble ?: return
        at.x = x
        at.y = y
        runCatching { wm.updateViewLayout(view, at) }
    }

    /** Moves the bubble to its resting place. */
    private fun rest(animate: Boolean) {
        val view = bubble ?: return
        val (w, h) = area()
        val (toX, toY) = app.bubble.position.toXy(w, h, view.sizePx)
        if (!animate) return moveTo(toX, toY)
        val (fromX, fromY) = at.x to at.y
        snap = ValueAnimator.ofFloat(0f, 1f).apply {
            duration = 180
            addUpdateListener {
                val t = it.animatedValue as Float
                moveTo(fromX + ((toX - fromX) * t).toInt(), fromY + ((toY - fromY) * t).toInt())
            }
            start()
        }
    }

    private inner class Dragger : View.OnTouchListener {
        private val slop = ViewConfiguration.get(this@BubbleService).scaledTouchSlop
        private var downX = 0f
        private var downY = 0f
        private var startX = 0
        private var startY = 0
        private var dragging = false

        @SuppressLint("ClickableViewAccessibility") // A tap goes through performClick().
        override fun onTouch(v: View, e: MotionEvent): Boolean {
            when (e.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    snap?.cancel()
                    downX = e.rawX
                    downY = e.rawY
                    startX = at.x
                    startY = at.y
                    dragging = false
                }
                MotionEvent.ACTION_MOVE -> {
                    if (!dragging && hypot(e.rawX - downX, e.rawY - downY) > slop) {
                        dragging = true
                        showBin()
                    }
                    if (dragging) {
                        val (w, h) = area()
                        val size = (v as BubbleView).sizePx
                        moveTo(
                            (startX + (e.rawX - downX).toInt()).coerceIn(0, (w - size).coerceAtLeast(0)),
                            (startY + (e.rawY - downY).toInt()).coerceIn(0, (h - size).coerceAtLeast(0)),
                        )
                        bin?.isActivated = overBin(e)
                    }
                }
                MotionEvent.ACTION_UP -> when {
                    !dragging -> v.performClick()
                    overBin(e) -> turnOff()
                    else -> drop(v as BubbleView)
                }
                MotionEvent.ACTION_CANCEL -> if (dragging) drop(v as BubbleView)
            }
            return true
        }

        private fun drop(v: BubbleView) {
            hideBin()
            val (w, h) = area()
            app.bubble.position = BubblePosition.nearest(at.x, at.y, w, h, v.sizePx)
            rest(animate = true)
        }
    }

    // ---- The X to drop the bubble on

    private fun showBin() {
        if (bin != null) return
        val dp = resources.displayMetrics.density
        val view = ImageView(this).apply {
            setImageResource(R.drawable.ic_bubble_close)
            contentDescription = getString(R.string.bubble_hide)
            val pad = (18 * dp).toInt()
            setPadding(pad, pad, pad, pad)
            background = android.graphics.drawable.StateListDrawable().apply {
                fun disc(fill: Int) = GradientDrawable().apply {
                    shape = GradientDrawable.OVAL
                    setColor(fill)
                    setStroke((2 * dp).toInt(), UpscalerColors.Border.toArgb())
                }
                addState(intArrayOf(android.R.attr.state_activated), disc(UpscalerColors.Accent.toArgb()))
                addState(intArrayOf(), disc(UpscalerColors.Panel.toArgb()))
            }
        }
        val params = overlayParams().apply {
            width = (64 * dp).toInt()
            height = width
            gravity = Gravity.BOTTOM or Gravity.CENTER_HORIZONTAL
            y = (32 * dp).toInt()
            flags = flags or WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE
        }
        if (runCatching { wm.addView(view, params) }.isSuccess) bin = view
    }

    private fun hideBin() {
        bin?.let { runCatching { wm.removeViewImmediate(it) } }
        bin = null
    }

    private fun overBin(e: MotionEvent): Boolean {
        val view = bin ?: return false
        if (view.width == 0) return false
        val xy = IntArray(2).also(view::getLocationOnScreen)
        return hypot(e.rawX - (xy[0] + view.width / 2f), e.rawY - (xy[1] + view.height / 2f)) < view.width
    }

    private fun notification(): Notification {
        val flags = PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        val open = PendingIntent.getActivity(this, 0, Intent(this, MainActivity::class.java), flags)
        val hide = PendingIntent.getService(this, 1, Intent(this, BubbleService::class.java).setAction(ACTION_HIDE), flags)
        return NotificationCompat.Builder(this, UpscalerApp.CHANNEL_BUBBLE)
            .setSmallIcon(R.drawable.ic_bubble)
            .setContentTitle(getString(R.string.bubble_running))
            .setContentText(getString(R.string.bubble_running_text))
            .setContentIntent(open)
            .addAction(0, getString(R.string.bubble_hide), hide)
            .setOngoing(true)
            .setSilent(true)
            .setShowWhen(false)
            .build()
    }

    class Probe(val visible: Boolean, val drawn: Boolean, val detail: String, val tapError: String?)

    companion object {
        /** Requests from the phone check, answered by the running service. */
        val probes = MutableSharedFlow<CompletableDeferred<Probe>>(extraBufferCapacity = 1)

        private const val TAG = "UpscalerBubble"
        private const val NOTIF_ID = 4103
        private const val TICK_MS = 2000L
        private const val ACTION_HIDE = "com.upscaler.companion.HIDE_BUBBLE"

        /** Set while the panel shows, so the bubble doesn't sit on top of it. */
        val panelOpen = MutableStateFlow(false)

        /** Shows the bubble if it is turned on and allowed. Call from a visible activity. */
        fun startIfEnabled(context: Context) {
            val app = context.applicationContext as UpscalerApp
            if (app.bubble.enabled.value && Settings.canDrawOverlays(context)) {
                ContextCompat.startForegroundService(context, Intent(context, BubbleService::class.java))
            }
        }

        fun stop(context: Context) {
            context.stopService(Intent(context, BubbleService::class.java))
        }
    }
}
