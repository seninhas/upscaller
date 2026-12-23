package com.upscaler.companion.bubble

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Typeface
import android.view.View
import androidx.compose.ui.graphics.toArgb
import androidx.core.content.ContextCompat
import com.upscaler.companion.R
import com.upscaler.companion.ui.UpscalerColors

/** The round button: an arrow, a tick just after a link was sent, and a count of links waiting. */
@SuppressLint("ViewConstructor")
class BubbleView(context: Context) : View(context) {
    data class Look(val waiting: Int = 0, val failed: Boolean = false, val sent: Boolean = false)

    var look = Look()
        set(value) {
            if (field == value) return
            field = value
            describe()
            invalidate()
        }

    private val dp = resources.displayMetrics.density
    val sizePx = (SIZE_DP * dp).toInt()
    private val arrow = ContextCompat.getDrawable(context, R.drawable.ic_bubble)
    private val tick = ContextCompat.getDrawable(context, R.drawable.ic_bubble_sent)
    private val fill = Paint(Paint.ANTI_ALIAS_FLAG)
    private val ring = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        strokeWidth = 2 * dp
        color = UpscalerColors.Bg.toArgb()
    }
    private val text = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = UpscalerColors.Bg.toArgb()
        textAlign = Paint.Align.CENTER
        textSize = 11 * dp
        typeface = Typeface.DEFAULT_BOLD
    }

    init {
        isClickable = true
        describe()
    }

    private fun describe() {
        contentDescription = when {
            look.sent -> context.getString(R.string.bubble_sent)
            look.waiting > 0 -> resources.getQuantityString(R.plurals.bubble_waiting, look.waiting, look.waiting)
            else -> context.getString(R.string.bubble_idle)
        }
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) = setMeasuredDimension(sizePx, sizePx)

    /** Whether Android has asked it to draw yet, so whether it really showed. */
    var drawn = false
        private set

    override fun onDraw(canvas: Canvas) {
        drawn = true
        val c = sizePx / 2f
        fill.color = (if (look.sent) UpscalerColors.Good else UpscalerColors.Accent).toArgb()
        canvas.drawCircle(c, c, c - 3 * dp, fill)
        canvas.drawCircle(c, c, c - 3 * dp, ring)
        val half = (13 * dp).toInt()
        (if (look.sent) tick else arrow)?.run {
            setBounds(c.toInt() - half, c.toInt() - half, c.toInt() + half, c.toInt() + half)
            draw(canvas)
        }
        if (look.waiting > 0 && !look.sent) {
            val r = 9 * dp
            val (bx, by) = sizePx - r - dp to r + dp
            fill.color = (if (look.failed) UpscalerColors.Warn else UpscalerColors.Text).toArgb()
            canvas.drawCircle(bx, by, r, fill)
            canvas.drawCircle(bx, by, r, ring)
            val label = if (look.waiting > 9) "9+" else look.waiting.toString()
            canvas.drawText(label, bx, by - (text.ascent() + text.descent()) / 2, text)
        }
    }

    companion object {
        const val SIZE_DP = 60
    }
}
