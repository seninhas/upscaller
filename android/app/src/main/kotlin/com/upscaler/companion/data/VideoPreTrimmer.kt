package com.upscaler.companion.data

import android.content.Context
import android.media.MediaCodec
import android.media.MediaExtractor
import android.media.MediaFormat
import android.media.MediaMetadataRetriever
import android.media.MediaMuxer
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.File
import java.nio.ByteBuffer
import java.util.UUID

/**
 * Safe optional local Android `MediaExtractor` + `MediaMuxer` GOP pre-slicing helper.
 *
 * Triggered ONLY when trimming removes `> 35%` off a `> 100 MB` MP4/MOV container:
 * slices with a `1 s` outer IDR margin, preserves `KEY_ROTATION`, rebases `X-Trim-Start-Ms` /
 * `X-Trim-End-Ms` relative to the slice's first video sync PTS, and falls back cleanly to the
 * full original file on any extractor/muxer error.
 */
object VideoPreTrimmer {
    const val MIN_FILE_BYTES = 100L * 1024 * 1024 // > 100 MB
    const val MIN_REMOVED_RATIO = 0.35            // > 35% removed
    const val OUTER_IDR_MARGIN_MS = 1_000L        // 1 s outer IDR margin

    data class PreTrimWindow(
        val outerStartMs: Long,
        val outerEndMs: Long,
        val effectiveStartMs: Long,
        val effectiveEndMs: Long,
    )

    data class Result(
        val file: File,
        val trimStartMs: Long?,
        val trimEndMs: Long?,
        val tempFile: File? = null,
    ) {
        fun cleanup() {
            tempFile?.let { runCatching { it.delete() } }
        }
    }

    fun isMp4OrMov(mimeType: String?, displayName: String): Boolean {
        val m = mimeType?.lowercase().orEmpty()
        if (m == "video/mp4" || m == "video/quicktime") return true
        val ext = displayName.substringAfterLast('.', "").lowercase()
        return ext == "mp4" || ext == "m4v" || ext == "mov"
    }

    /** Pure eligibility predicate for local GOP pre-slicing. */
    fun shouldPreTrim(
        fileSizeBytes: Long,
        mimeType: String?,
        displayName: String,
        durationMs: Long,
        trimStartMs: Long?,
        trimEndMs: Long?,
    ): Boolean {
        if (fileSizeBytes <= MIN_FILE_BYTES) return false
        if (!isMp4OrMov(mimeType, displayName)) return false
        if (durationMs <= 3_000L) return false
        if (trimStartMs == null && trimEndMs == null) return false
        val start = (trimStartMs ?: 0L).coerceIn(0L, durationMs)
        val end = (trimEndMs ?: durationMs).coerceIn(start, durationMs)
        val keptMs = end - start
        if (keptMs <= 0L) return false
        val removedRatio = 1.0 - (keptMs.toDouble() / durationMs.toDouble())
        return removedRatio > MIN_REMOVED_RATIO
    }

    /** Computes the outer 1 s IDR slice window for [trimStartMs]..[trimEndMs]. */
    fun computeWindow(durationMs: Long, trimStartMs: Long?, trimEndMs: Long?): PreTrimWindow {
        val effStart = (trimStartMs ?: 0L).coerceIn(0L, durationMs)
        val effEnd = (trimEndMs ?: durationMs).coerceIn(effStart, durationMs)
        val outerStart = (effStart - OUTER_IDR_MARGIN_MS).coerceAtLeast(0L)
        val outerEnd = (effEnd + OUTER_IDR_MARGIN_MS).coerceAtMost(durationMs)
        return PreTrimWindow(
            outerStartMs = outerStart,
            outerEndMs = outerEnd,
            effectiveStartMs = effStart,
            effectiveEndMs = effEnd,
        )
    }

    /** Rebases trim headers relative to the actual first keyframe PTS written to the pre-trimmed slice. */
    fun rebaseTrimHeaders(
        effectiveStartMs: Long,
        effectiveEndMs: Long,
        actualSliceStartMs: Long,
    ): Pair<Long, Long> {
        val start = (effectiveStartMs - actualSliceStartMs).coerceAtLeast(0L)
        val end = (effectiveEndMs - actualSliceStartMs).coerceAtLeast(start)
        return start to end
    }

    suspend fun preTrimIfEligible(
        context: Context,
        sourceFile: File,
        mimeType: String?,
        displayName: String,
        trimStartMs: Long?,
        trimEndMs: Long?,
    ): Result = withContext(Dispatchers.IO) {
        val fallback = Result(sourceFile, trimStartMs, trimEndMs, tempFile = null)
        if (trimStartMs == null && trimEndMs == null) return@withContext fallback
        val fileSize = sourceFile.length()
        if (fileSize <= MIN_FILE_BYTES || !isMp4OrMov(mimeType, displayName)) return@withContext fallback

        val (durationMs, rotation) = probeDurationAndRotation(sourceFile) ?: return@withContext fallback
        if (!shouldPreTrim(fileSize, mimeType, displayName, durationMs, trimStartMs, trimEndMs)) {
            return@withContext fallback
        }

        val window = computeWindow(durationMs, trimStartMs, trimEndMs)
        val stagedDir = File(context.filesDir, "staged").apply { mkdirs() }
        val outFile = File(stagedDir, "pretrim-${UUID.randomUUID()}.mp4")

        val sliced = runCatching {
            muxGopSlice(
                sourceFile = sourceFile,
                outFile = outFile,
                outerStartUs = window.outerStartMs * 1_000L,
                outerEndUs = window.outerEndMs * 1_000L,
                rotationHint = rotation,
            )
        }.getOrNull()

        if (sliced == null || !outFile.isFile || outFile.length() <= 0L || outFile.length() >= fileSize) {
            runCatching { outFile.delete() }
            return@withContext fallback
        }

        val actualStartMs = (sliced / 1_000L).coerceAtLeast(0L)
        val (rebasedStart, rebasedEnd) = rebaseTrimHeaders(
            effectiveStartMs = window.effectiveStartMs,
            effectiveEndMs = window.effectiveEndMs,
            actualSliceStartMs = actualStartMs,
        )
        Result(
            file = outFile,
            trimStartMs = rebasedStart,
            trimEndMs = rebasedEnd,
            tempFile = outFile,
        )
    }

    private fun probeDurationAndRotation(file: File): Pair<Long, Int>? = runCatching {
        val retriever = MediaMetadataRetriever()
        try {
            retriever.setDataSource(file.absolutePath)
            val dur = retriever.extractMetadata(MediaMetadataRetriever.METADATA_KEY_DURATION)?.toLongOrNull()
                ?: return@runCatching null
            val rot = retriever.extractMetadata(MediaMetadataRetriever.METADATA_KEY_VIDEO_ROTATION)?.toIntOrNull() ?: 0
            dur to rot
        } finally {
            runCatching { retriever.release() }
        }
    }.getOrNull()

    /**
     * Copies GOP-aligned video + audio packets in `[outerStartUs, outerEndUs]` into [outFile].
     * Returns the actual first video sample PTS in microseconds, or null on failure.
     */
    private fun muxGopSlice(
        sourceFile: File,
        outFile: File,
        outerStartUs: Long,
        outerEndUs: Long,
        rotationHint: Int,
    ): Long? {
        val extractor = MediaExtractor()
        var muxer: MediaMuxer? = null
        var muxerStarted = false
        try {
            extractor.setDataSource(sourceFile.absolutePath)
            val trackMap = LinkedHashMap<Int, Int>()
            var videoTrackIndex = -1
            var maxInputSize = 1024 * 1024
            var formatRotation = rotationHint

            muxer = MediaMuxer(outFile.absolutePath, MediaMuxer.OutputFormat.MUXER_OUTPUT_MPEG_4)
            for (i in 0 until extractor.trackCount) {
                val fmt = extractor.getTrackFormat(i)
                val mime = fmt.getString(MediaFormat.KEY_MIME).orEmpty()
                if (mime.startsWith("video/") || mime.startsWith("audio/")) {
                    if (mime.startsWith("video/")) {
                        videoTrackIndex = i
                        if (fmt.containsKey(MediaFormat.KEY_ROTATION)) {
                            formatRotation = fmt.getInteger(MediaFormat.KEY_ROTATION)
                        }
                    }
                    if (fmt.containsKey(MediaFormat.KEY_MAX_INPUT_SIZE)) {
                        maxInputSize = maxOf(maxInputSize, fmt.getInteger(MediaFormat.KEY_MAX_INPUT_SIZE))
                    }
                    val muxTrack = muxer.addTrack(fmt)
                    trackMap[i] = muxTrack
                    extractor.selectTrack(i)
                }
            }
            if (videoTrackIndex < 0 || trackMap.isEmpty()) return null

            if (formatRotation in setOf(0, 90, 180, 270)) {
                muxer.setOrientationHint(formatRotation)
            }

            muxer.start()
            muxerStarted = true

            extractor.seekTo(outerStartUs, MediaExtractor.SEEK_TO_PREVIOUS_SYNC)
            val buffer = ByteBuffer.allocate(maxInputSize.coerceIn(256 * 1024, 8 * 1024 * 1024))
            val info = MediaCodec.BufferInfo()
            var basePtsUs = -1L
            var videoSamples = 0

            while (true) {
                val trackIdx = extractor.sampleTrackIndex
                if (trackIdx < 0) break
                val sampleSize = extractor.readSampleData(buffer, 0)
                if (sampleSize < 0) break
                val samplePtsUs = extractor.sampleTime
                if (samplePtsUs > outerEndUs && videoSamples > 0) {
                    // Stop cleanly once all tracks pass the outer end bound.
                    if (trackIdx == videoTrackIndex) break
                    extractor.advance()
                    continue
                }
                if (basePtsUs < 0L) {
                    if (trackIdx != videoTrackIndex) {
                        extractor.advance()
                        continue
                    }
                    basePtsUs = samplePtsUs
                }
                val muxTrack = trackMap[trackIdx]
                if (muxTrack != null && samplePtsUs >= basePtsUs) {
                    info.offset = 0
                    info.size = sampleSize
                    info.presentationTimeUs = samplePtsUs - basePtsUs
                    val sampleFlags = extractor.sampleFlags
                    var bufferFlags = 0
                    if ((sampleFlags and MediaExtractor.SAMPLE_FLAG_SYNC) != 0) {
                        bufferFlags = bufferFlags or MediaCodec.BUFFER_FLAG_KEY_FRAME
                    }
                    if ((sampleFlags and MediaExtractor.SAMPLE_FLAG_PARTIAL_FRAME) != 0) {
                        bufferFlags = bufferFlags or MediaCodec.BUFFER_FLAG_PARTIAL_FRAME
                    }
                    info.flags = bufferFlags
                    muxer.writeSampleData(muxTrack, buffer, info)
                    if (trackIdx == videoTrackIndex) videoSamples++
                }
                extractor.advance()
            }

            return if (videoSamples > 0 && basePtsUs >= 0L) basePtsUs else null
        } finally {
            runCatching { extractor.release() }
            if (muxer != null) {
                if (muxerStarted) runCatching { muxer.stop() }
                runCatching { muxer.release() }
            }
        }
    }
}
