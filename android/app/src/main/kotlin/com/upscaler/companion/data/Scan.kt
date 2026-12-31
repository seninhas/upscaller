package com.upscaler.companion.data

import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas
import android.graphics.ImageDecoder
import android.graphics.Matrix
import android.graphics.Paint
import android.net.Uri
import android.os.Build
import androidx.core.graphics.createBitmap
import androidx.core.graphics.scale
import java.io.IOException
import kotlin.math.max
import kotlin.math.roundToInt
import kotlin.math.sqrt

/** What is done with a photograph of an old photo on the phone. */
object Scan {
    /** More than this adds no detail of a print, but may not fit into the memory. */
    private const val MOST_PIXELS = 24_000_000L

    /** A picture from the phone, upright. */
    fun read(context: Context, uri: Uri): Bitmap {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            return ImageDecoder.decodeBitmap(ImageDecoder.createSource(context.contentResolver, uri)) { decoder, info, _ ->
                decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
                decoder.setTargetSampleSize(sample(info.size.width, info.size.height))
            }
        }
        fun decode(options: BitmapFactory.Options) = context.contentResolver.openInputStream(uri)?.use { BitmapFactory.decodeStream(it, null, options) }
        val size = BitmapFactory.Options().apply { inJustDecodeBounds = true }.also { decode(it) }
        return decode(BitmapFactory.Options().apply { inSampleSize = sample(size.outWidth, size.outHeight) })
            ?: throw IOException("This picture could not be read.")
    }

    private fun sample(width: Int, height: Int): Int {
        var n = 1
        while (width.toLong() / n * (height / n) > MOST_PIXELS) n *= 2
        return n
    }

    fun turn(photo: Bitmap, degrees: Int): Bitmap =
        if (degrees % 360 == 0) photo else Bitmap.createBitmap(photo, 0, 0, photo.width, photo.height, Matrix().apply { postRotate(degrees.toFloat()) }, true)

    /** A copy of at most [long] pixels a side, halved step by step so that no detail flickers. */
    fun small(photo: Bitmap, long: Int): Bitmap {
        var now = photo
        fun step(w: Int, h: Int) {
            val next = now.scale(max(1, w), max(1, h))
            if (now !== photo && now !== next) now.recycle()
            now = next
        }
        while (max(now.width, now.height) >= 2 * long) step(now.width / 2, now.height / 2)
        val by = long / max(now.width, now.height).toFloat()
        if (by < 1) step((now.width * by).roundToInt(), (now.height * by).roundToInt())
        return now
    }

    /** The corners of the photo in [picture], or null if none was found. */
    fun corners(picture: Bitmap): Quad? {
        val small = small(picture, Corners.LONG)
        val argb = IntArray(small.width * small.height)
        small.getPixels(argb, 0, small.width, 0, 0, small.width, small.height)
        return Corners.find(argb, small.width, small.height).also { if (small !== picture) small.recycle() }
    }

    /** Cuts the photo out along its corners and makes it a rectangle. */
    fun straighten(picture: Bitmap, corners: Quad): Bitmap {
        val (w, h) = corners.size(picture.width, picture.height)
        val by = sqrt(MOST_PIXELS.toDouble() / (w.toLong() * h)).coerceAtMost(1.0)
        val (width, height) = max(1, (w * by).toInt()) to max(1, (h * by).toInt())
        val from = corners.corners.flatMap { listOf(it.x * picture.width, it.y * picture.height) }.toFloatArray()
        val to = floatArrayOf(0f, 0f, width.toFloat(), 0f, width.toFloat(), height.toFloat(), 0f, height.toFloat())
        val matrix = Matrix()
        check(matrix.setPolyToPoly(from, 0, to, 0, 4)) { "These corners don't make a rectangle." }
        val out = createBitmap(width, height)
        Canvas(out).drawBitmap(picture, matrix, Paint(Paint.FILTER_BITMAP_FLAG or Paint.DITHER_FLAG))
        return out
    }
}
