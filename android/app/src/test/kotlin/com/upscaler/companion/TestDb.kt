package com.upscaler.companion

import androidx.sqlite.db.SupportSQLiteDatabase
import java.lang.reflect.Proxy
import java.sql.Connection

/** What a migration of the database needs, on a real SQLite. */
internal fun Connection.asRoom() = Proxy.newProxyInstance(SupportSQLiteDatabase::class.java.classLoader, arrayOf(SupportSQLiteDatabase::class.java)) { _, method, args ->
    check(method.name == "execSQL" && args.size == 1) { "${method.name} isn't for this test" }
    createStatement().use { it.execute(args[0] as String) }
    null
} as SupportSQLiteDatabase

internal fun Connection.rows(sql: String): List<Map<String, Any?>> = createStatement().use { s ->
    val r = s.executeQuery(sql)
    buildList { while (r.next()) add((1..r.metaData.columnCount).associate { r.metaData.getColumnName(it) to r.getObject(it) }) }
}
