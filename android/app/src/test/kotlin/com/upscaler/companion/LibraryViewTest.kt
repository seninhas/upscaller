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
}
