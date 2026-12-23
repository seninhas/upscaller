package com.upscaler.companion

import com.upscaler.companion.bubble.BubblePosition
import com.upscaler.companion.data.ShareTextParser
import com.upscaler.companion.data.Check
import com.upscaler.companion.data.CheckStatus
import com.upscaler.companion.data.PhoneReport
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Test

class BubbleTest {
    @Test
    fun bubbleSnapsToTheNearestSide() {
        assertEquals(false, BubblePosition.nearest(x = 300, y = 0, width = 1000, height = 2000, size = 100).onRight)
        assertEquals(true, BubblePosition.nearest(x = 600, y = 0, width = 1000, height = 2000, size = 100).onRight)
        assertEquals(900 to 950, BubblePosition.nearest(600, 950, 1000, 2000, 100).toXy(1000, 2000, 100))
        assertEquals(0 to 950, BubblePosition.nearest(300, 950, 1000, 2000, 100).toXy(1000, 2000, 100))
    }

    @Test
    fun bubbleStaysOnScreen() {
        assertEquals(0 to 0, BubblePosition.nearest(-50, -80, 1000, 2000, 100).toXy(1000, 2000, 100))
        assertEquals(900 to 1900, BubblePosition.nearest(5000, 5000, 1000, 2000, 100).toXy(1000, 2000, 100))
        // Turned to landscape, at the very bottom before.
        assertEquals(1900 to 900, BubblePosition(onRight = true, down = 1f).toXy(2000, 1000, 100))
        // A screen smaller than the bubble.
        assertEquals(0 to 0, BubblePosition(onRight = true, down = 1f).toXy(50, 50, 100))
    }

    @Test
    fun phoneReportsNeverCarryLinks() {
        val report = PhoneReport(
            "Phone", "16", "1", "now",
            listOf(Check("Queue", CheckStatus.WARN, "failed for https://secret.example/a?b=1 twice")),
            listOf("sent HTTP://Secret.example/x"),
        )
        for (out in listOf(report.toJson(), report.toText())) assertFalse(out, out.contains("secret.example", ignoreCase = true))
        val check = JSONObject(report.toJson()).getJSONArray("checks").getJSONObject(0)
        assertEquals("warn", check.getString("status"))
        assertEquals("failed for [link] twice", check.getString("detail"))
    }

    @Test
    fun onlyLinksAreFilledInFromCopiedText() {
        assertEquals("https://youtu.be/abc?si=1", ShareTextParser.linksOnly("Watch https://youtu.be/abc?si=1, it's great"))
        assertEquals("https://a.example/1\nhttps://b.example/2", ShareTextParser.linksOnly("https://a.example/1 https://b.example/2 https://a.example/1"))
        assertEquals("", ShareTextParser.linksOnly("my password"))
        assertEquals("", ShareTextParser.linksOnly(null))
    }
}
