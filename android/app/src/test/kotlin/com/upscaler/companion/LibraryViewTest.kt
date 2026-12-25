package com.upscaler.companion

import com.upscaler.companion.data.LibraryItem
import com.upscaler.companion.data.LibraryKind
import com.upscaler.companion.data.LibrarySort
import com.upscaler.companion.data.LibraryView
import org.junit.Assert.assertEquals
import org.junit.Test

class LibraryViewTest {
    private fun item(name: String, kind: String?, bytes: Long?, at: Long?, state: String = "ready") =
        LibraryItem(name, name, state, kind, null, null, null, bytes, at, null, null, null, null)

    private val items = listOf(
        item("Copy.mp4", null, null, null, "making"),
        item("beach Holiday.mp4", "video", 50, 3),
        item("Cat.png", "image", 90, 2),
        item("a holiday at the beach.jpg", "image", 10, 1),
    )

    private fun names(v: LibraryView) = v.of(items).map { it.name.take(4) }

    @Test
    fun itIsSearchedFilteredAndSorted() {
        assertEquals(listOf("Copy", "beac", "Cat.", "a ho"), names(LibraryView()))
        assertEquals(listOf("Copy", "a ho", "Cat.", "beac"), names(LibraryView(sort = LibrarySort.OLDEST)))
        assertEquals(listOf("Copy", "a ho", "beac", "Cat."), names(LibraryView(sort = LibrarySort.NAME)))
        assertEquals(listOf("Copy", "Cat.", "beac", "a ho"), names(LibraryView(sort = LibrarySort.LARGEST)))
        assertEquals(listOf("Copy", "beac"), names(LibraryView(kind = LibraryKind.VIDEOS)))
        assertEquals(listOf("Cat.", "a ho"), names(LibraryView(kind = LibraryKind.PICTURES)))
        // Every word, in any order and case.
        assertEquals(listOf("beac", "a ho"), names(LibraryView(query = " HOLIDAY beach")))
        assertEquals(emptyList<String>(), names(LibraryView(query = "holiday", kind = LibraryKind.VIDEOS, sort = LibrarySort.NAME).copy(query = "dog")))
    }

    @Test
    fun cubiculumSearchMatchesPromptModelAndFavouritesFilter() {
        val cub = listOf(
            LibraryItem("cub:1", "work1.png", "ready", "image", 1024, 1024, null, 100, 2, null, null, null, null, prompt = "red lighthouse at dusk", favourite = true, model = "Qwen-Image-2.1"),
            LibraryItem("cub:2", "work2.mp4", "ready", "video", 1280, 720, 3.0, 200, 1, null, null, null, null, prompt = "misty pine forest", favourite = false, model = "Wan-2.2"),
        )
        assertEquals(listOf("cub:1"), LibraryView(query = "lighthouse").of(cub).map { it.key })
        assertEquals(listOf("cub:2"), LibraryView(query = "wan-2.2").of(cub).map { it.key })
        assertEquals(listOf("cub:1"), LibraryView(favouritesOnly = true).of(cub).map { it.key })
    }
}
