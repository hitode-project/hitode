package org.hitode.launcher

import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.util.Log
import androidx.core.content.FileProvider
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.security.MessageDigest

/** Adds notes through AnkiDroid's content provider. Called from a native worker. */
internal object AnkiDroid {
    const val PERMISSION = "com.ichi2.anki.permission.READ_WRITE_DATABASE"
    private const val PACKAGE = "com.ichi2.anki"
    private const val AUTHORITY = "com.ichi2.anki.flashcards"
    private const val SEPARATOR = "\u001f"
    private val root = Uri.parse("content://$AUTHORITY")

    /** What keeps AnkiDroid from taking notes, or "ready". */
    fun status(context: Context): String = when {
        // Its setting for the API disables the provider.
        context.packageManager.resolveContentProvider(AUTHORITY, 0) == null -> "missing"
        context.checkSelfPermission(PERMISSION) != PackageManager.PERMISSION_GRANTED -> "permission"
        else -> "ready"
    }

    fun add(context: Context, note: JSONObject): String {
        val status = status(context)
        if (status != "ready") return status
        return try {
            insert(context, note)
        } catch (error: RuntimeException) {
            // The message can quote the note.
            Log.e("hitode", "AnkiDroid: ${error.javaClass.name}")
            "failed"
        }
    }

    private fun insert(context: Context, note: JSONObject): String {
        val resolver = context.contentResolver
        val fields = strings(note.getJSONArray("fields"))
        val type = find(context, "models", "_id", "name", note.getString("type")) ?: createType(context, note)
        val known = resolver.query(
            Uri.withAppendedPath(root, "notes_v2"), arrayOf("_id"), "mid=$type and csum=${checksum(fields[0])}", null, null
        )
        if (known?.use { it.moveToFirst() } == true) return "duplicate"
        val name = note.getString("deck")
        val deck = find(context, "decks", "deck_id", "deck_name", name)
            ?: created(resolver.insert(Uri.withAppendedPath(root, "decks"), ContentValues().apply { put("deck_name", name) }))
        val picture = if (note.isNull("picture")) "" else addPicture(context, File(note.getString("picture")))
        val values = ContentValues().apply {
            put("mid", type)
            put("flds", (fields + picture).joinToString(SEPARATOR))
            put("tags", "hitode")
        }
        val notes = Uri.withAppendedPath(root, "notes").buildUpon().appendQueryParameter("deckId", "$deck").build()
        return if (resolver.bulkInsert(notes, arrayOf(values)) == 1) "added" else "failed"
    }

    private fun find(context: Context, table: String, id: String, column: String, name: String): Long? =
        context.contentResolver.query(Uri.withAppendedPath(root, table), arrayOf(id, column), null, null, null)?.use {
            while (it.moveToNext()) if (it.getString(1) == name) return@use it.getLong(0)
            null
        }

    private fun createType(context: Context, note: JSONObject): Long {
        val resolver = context.contentResolver
        val type = resolver.insert(Uri.withAppendedPath(root, "models"), ContentValues().apply {
            put("name", note.getString("type"))
            put("field_names", strings(note.getJSONArray("names")).joinToString(SEPARATOR))
            put("num_cards", 1)
            put("css", note.getString("css"))
        })
        val id = created(type)
        resolver.update(Uri.withAppendedPath(type, "templates/0"), ContentValues().apply {
            put("card_template_name", "Card 1")
            put("question_format", note.getString("front"))
            put("answer_format", note.getString("back"))
        }, null, null)
        return id
    }

    /** The picture's field, empty if AnkiDroid can't take it. The card goes without then. */
    private fun addPicture(context: Context, file: File): String {
        val uri = FileProvider.getUriForFile(context, "${context.packageName}.fileprovider", file)
        context.grantUriPermission(PACKAGE, uri, Intent.FLAG_GRANT_READ_URI_PERMISSION)
        val added = try {
            context.contentResolver.insert(Uri.withAppendedPath(root, "media"), ContentValues().apply {
                put("file_uri", "$uri")
                put("preferred_name", file.nameWithoutExtension)
            })
        } catch (error: RuntimeException) {
            Log.w("hitode", "AnkiDroid picture: ${error.javaClass.name}")
            null
        } finally {
            context.revokeUriPermission(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        return added?.lastPathSegment?.let { "<img src=\"$it\">" } ?: ""
    }

    private fun created(uri: Uri?): Long = checkNotNull(uri?.lastPathSegment?.toLong())

    private fun strings(array: JSONArray) = List(array.length()) { array.getString(it) }

    /** Anki's checksum of a note's first field. */
    private fun checksum(field: String): Long =
        MessageDigest.getInstance("SHA-1").digest(field.toByteArray()).take(4)
            .fold(0L) { sum, byte -> (sum shl 8) or (byte.toLong() and 0xff) }
}
