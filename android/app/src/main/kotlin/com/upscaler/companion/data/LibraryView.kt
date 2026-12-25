package com.upscaler.companion.data

enum class LibraryKind(val label: String) {
    ALL("Everything"),
    VIDEOS("Videos"),
    PICTURES("Pictures"),
}

enum class LibrarySort(val label: String) {
    NEWEST("Newest first"),
    OLDEST("Oldest first"),
    NAME("Name"),
    LARGEST("Largest first"),
}

/** What of the library is shown, and in which order. */
data class LibraryView(
    val query: String = "",
    val kind: LibraryKind = LibraryKind.ALL,
    val sort: LibrarySort = LibrarySort.NEWEST,
    val favouritesOnly: Boolean = false,
) {
    fun of(items: List<LibraryItem>): List<LibraryItem> {
        val words = query.split(' ').filter { it.isNotBlank() }
        val shown = items.filter { item ->
            (!favouritesOnly || item.favourite) &&
                words.all { word ->
                    item.name.contains(word, ignoreCase = true) ||
                        item.prompt.contains(word, ignoreCase = true) ||
                        item.model.contains(word, ignoreCase = true)
                } && when (kind) {
                LibraryKind.ALL -> true
                // Only videos can be copied, and a copy being made doesn't say what it is.
                LibraryKind.VIDEOS -> !item.isImage
                LibraryKind.PICTURES -> item.isImage
            }
        }
        // Copies being made have no time or size yet, and stay on top as the PC sends them.
        val (making, done) = shown.partition { !it.isReady }
        return making + when (sort) {
            LibrarySort.NEWEST -> done.sortedByDescending { it.finishedAtMs ?: 0 }
            LibrarySort.OLDEST -> done.sortedBy { it.finishedAtMs ?: 0 }
            LibrarySort.NAME -> done.sortedWith(compareBy(String.CASE_INSENSITIVE_ORDER) { it.name })
            LibrarySort.LARGEST -> done.sortedByDescending { it.bytes ?: 0 }
        }
    }
}
