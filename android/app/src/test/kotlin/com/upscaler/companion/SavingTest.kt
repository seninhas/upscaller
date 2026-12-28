package com.upscaler.companion

import com.upscaler.companion.work.GallerySaver
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.File

class SavingTest {
    @get:Rule
    val folder = TemporaryFolder()

    @Test
    fun aTakenNameGetsANumber() {
        fun next(name: String) = GallerySaver.freeName(folder.root, name).name
        assertEquals("a.b.jpg", next("a.b.jpg"))
        File(folder.root, "a.b.jpg").createNewFile()
        assertEquals("a.b (1).jpg", next("a.b.jpg"))
        File(folder.root, "a.b (1).jpg").createNewFile()
        assertEquals("a.b (2).jpg", next("a.b.jpg"))
        File(folder.root, "film").createNewFile()
        assertEquals("film (1)", next("film"))
    }

    @Test
    fun galleryFolderUsesOfficina() {
        assertEquals("Officina", GallerySaver.GALLERY_FOLDER)
    }
}
