package com.upscaler.companion

import com.upscaler.companion.data.Check
import com.upscaler.companion.data.CheckStatus
import com.upscaler.companion.data.PhoneReport
import com.upscaler.companion.data.ShareTextParser
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Test

class BubbleTest {
    @Test
    fun phoneReportsNeverCarryLinks() {
        val report = PhoneReport(
            "Phone", "16", "1", "now",
            listOf(Check("Queue", CheckStatus.WARN, "failed for https://secret.example/a?b=1 twice")),
            listOf("sent HTTP://Secret.example/x"),
        )
        for (out in listOf(report.toJson(), report.toText())) assertFalse(out, out.contains("secret.example", ignoreCase = true))
        assertEquals("Nuntius phone check", report.toText().lineSequence().first())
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
