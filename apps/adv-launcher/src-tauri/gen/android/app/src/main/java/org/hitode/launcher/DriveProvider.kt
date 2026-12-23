package org.hitode.launcher

import android.database.Cursor
import android.database.MatrixCursor
import android.os.CancellationSignal
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.provider.DocumentsContract.Root
import android.provider.DocumentsProvider
import android.system.Os
import android.webkit.MimeTypeMap
import java.io.File
import java.io.FileNotFoundException
import java.io.IOException
import java.nio.file.FileVisitResult
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.Path
import java.nio.file.SimpleFileVisitor
import java.nio.file.attribute.BasicFileAttributes

internal data class DriveEntry(
    val id: String,
    val displayName: String,
    val isDirectory: Boolean,
    val extension: String,
    val flags: Int,
    val size: Long,
    val lastModified: Long,
)

/**
 * Pure filesystem operations behind [DriveProvider], kept independent of
 * Android framework stubs so JVM unit tests can exercise document resolution,
 * existence checks, and managed-root protections directly.
 */
internal class DriveDocuments(
    private val dataDir: File,
    private val isGameRunning: () -> Boolean = { false },
    /** Whether a file may lack bytes that only its server has (HOST-NET-9). */
    private val isRemote: (File) -> Boolean = { false },
) {
    internal data class ParsedId(
        val rootId: String,
        val segments: List<String>,
    ) {
        val isRoot: Boolean get() = segments.isEmpty()
        val isManaged: Boolean get() = rootId == GAMES
        val relativePath: String get() = segments.joinToString("/")
        val canonicalId: String
            get() = if (segments.isEmpty()) rootId else "$rootId/$relativePath"
    }

    companion object {
        const val ROOT = "drive"
        const val DRIVE = "C:"
        const val GAMES = "Games:"
        const val IMPORTS = "imports"
        /** Screenshots, one folder per game (`screenshot.rs`). */
        const val SHOTS = "Shots:"
        const val SCREENSHOTS = "screenshots"

        /**
         * Parses a Hitode document ID under `C:`, `Games:` or `Shots:`, accepting both
         * `<root>/<relative>` (canonical) and `<root><relative>` (synthesized by
         * SAF clients that follow `ExternalStorageProvider`'s `primary:dir/file`
         * convention).
         */
        internal fun parse(documentId: String): ParsedId? {
            if ('\u0000' in documentId) return null
            val rootId = when {
                documentId.startsWith(DRIVE) -> DRIVE
                documentId.startsWith(GAMES) -> GAMES
                documentId.startsWith(SHOTS) -> SHOTS
                else -> return null
            }
            val tail = documentId.substring(rootId.length)
            if (tail.isEmpty()) return ParsedId(rootId, emptyList())
            val relative = tail.removePrefix("/")
            if (relative.isEmpty()) return null
            val segments = relative.split('/')
            if (segments.any { it.isEmpty() || it == "." || it == ".." }) return null
            return ParsedId(rootId, segments)
        }

        fun isChildDocument(parentDocumentId: String, documentId: String): Boolean {
            val parent = parse(parentDocumentId) ?: return false
            val child = parse(documentId) ?: return false
            if (parent.rootId != child.rootId || child.segments.size < parent.segments.size) {
                return false
            }
            return child.segments.subList(0, parent.segments.size) == parent.segments
        }
    }

    /**
     * Where `drive.rs` keeps drive C: on Android: the prefix in Tauri's app
     * data directory, which is the app's own data directory.
     */
    val drive: File
        get() = File(dataDir, "wine/drive_c")

    val imports: File
        get() = File(dataDir, IMPORTS)

    val screenshots: File
        get() = File(dataDir, SCREENSHOTS)

    private fun parseOrThrow(id: String): ParsedId = parse(id) ?: throw FileNotFoundException(id)
    private fun root(rootId: String) = when (rootId) {
        GAMES -> imports
        SHOTS -> screenshots
        else -> drive
    }
    private fun exists(file: File) = Files.exists(file.toPath(), LinkOption.NOFOLLOW_LINKS)
    private fun validImport(file: File) = file.canonicalFile ==
        File(File(dataDir.canonicalFile, IMPORTS), file.toRelativeString(imports))

    fun resolve(id: String): File = resolve(parseOrThrow(id), id)

    private fun resolve(parsed: ParsedId, rawId: String): File {
        val root = root(parsed.rootId)
        if (parsed.isRoot) {
            if (!exists(root)) root.mkdirs()
            if (!root.isDirectory || (parsed.isManaged && !validImport(root))) {
                throw FileNotFoundException(rawId)
            }
            return root
        }
        val file = File(root, parsed.relativePath)
        if (!exists(file)) throw FileNotFoundException(rawId)
        if (parsed.isManaged && (!parsed.segments.first().matches(Regex("[A-Za-z0-9_-]+")) ||
                !validImport(file))) {
            throw FileNotFoundException(rawId)
        }
        return file
    }

    private fun writable(parsed: ParsedId, file: File) =
        file.canonicalFile.startsWith(root(parsed.rootId).canonicalFile) &&
            (!parsed.isManaged || !parsed.isRoot && !isGameRunning())

    private fun removable(parsed: ParsedId, file: File): Boolean {
        if (!writable(parsed, file) || parsed.isRoot) return false
        if (!parsed.isManaged) return true
        // The import wrapper and its payload root are managed in Hitode.
        return if (file.isDirectory) parsed.segments.size >= 3 else parsed.segments.size >= 2
    }

    private fun mutable(parsed: ParsedId, rawId: String, removing: Boolean = false): File {
        val file = resolve(parsed, rawId)
        if (!(if (removing) removable(parsed, file) else writable(parsed, file))) {
            throw FileNotFoundException(rawId)
        }
        return file
    }

    /** The launcher knows a server's file by its place, so neither it nor a folder above it moves. */
    private fun holdsRemote(parsed: ParsedId, file: File) = parsed.isManaged &&
        file.walkTopDown().any { !it.isDirectory && isRemote(it) }

    /** A name the player gives stays one entry of its directory. */
    private fun child(parent: File, name: String): File {
        if (name.isEmpty() || name == "." || name == ".." || '/' in name || '\u0000' in name) {
            throw FileNotFoundException(name)
        }
        return File(parent, name)
    }

    /** Removes `file` and what it holds; a link is removed, never what it leads to. */
    private fun delete(file: File) {
        Files.walkFileTree(file.toPath(), object : SimpleFileVisitor<Path>() {
            override fun visitFile(path: Path, attributes: BasicFileAttributes): FileVisitResult {
                Files.delete(path)
                return FileVisitResult.CONTINUE
            }

            override fun postVisitDirectory(path: Path, error: IOException?): FileVisitResult {
                if (error != null) throw error
                Files.delete(path)
                return FileVisitResult.CONTINUE
            }
        })
    }

    private fun entry(parsed: ParsedId, file: File): DriveEntry {
        var flags = 0
        if (writable(parsed, file)) {
            flags = if (file.isDirectory) Document.FLAG_DIR_SUPPORTS_CREATE else Document.FLAG_SUPPORTS_WRITE
            if (removable(parsed, file)) flags = flags or Document.FLAG_SUPPORTS_DELETE or Document.FLAG_SUPPORTS_RENAME
            if (parsed.isManaged && !file.isDirectory && isRemote(file)) {
                flags = flags and (Document.FLAG_SUPPORTS_WRITE or Document.FLAG_SUPPORTS_RENAME).inv()
            }
        }
        val name = if (parsed.isRoot) parsed.rootId else file.name
        return DriveEntry(
            id = parsed.canonicalId,
            displayName = name,
            isDirectory = file.isDirectory,
            extension = file.extension,
            flags = flags,
            size = file.length(),
            lastModified = file.lastModified(),
        )
    }

    fun entry(documentId: String): DriveEntry {
        val parsed = parseOrThrow(documentId)
        return entry(parsed, resolve(parsed, documentId))
    }

    fun children(parentDocumentId: String): List<DriveEntry> {
        val parsed = parseOrThrow(parentDocumentId)
        val parent = resolve(parsed, parentDocumentId)
        if (!parent.isDirectory) throw FileNotFoundException(parentDocumentId)
        return parent.listFiles()?.sortedBy { it.name.lowercase() }?.mapNotNull {
            if (!parsed.isManaged || (!parsed.isRoot || it.name.matches(Regex("[A-Za-z0-9_-]+")) && it.isDirectory) &&
                validImport(it)) {
                entry(ParsedId(parsed.rootId, parsed.segments + it.name), it)
            } else null
        }.orEmpty()
    }

    fun path(parentDocumentId: String?, childDocumentId: String): Pair<String?, List<String>> {
        val child = parseOrThrow(childDocumentId)
        resolve(child, childDocumentId)
        val parent = if (parentDocumentId != null) {
            parseOrThrow(parentDocumentId)
        } else {
            ParsedId(child.rootId, emptyList())
        }
        if (parent.rootId != child.rootId ||
            child.segments.size < parent.segments.size ||
            child.segments.subList(0, parent.segments.size) != parent.segments
        ) {
            throw FileNotFoundException(childDocumentId)
        }
        val path = (parent.segments.size..child.segments.size).map { depth ->
            ParsedId(child.rootId, child.segments.subList(0, depth)).canonicalId
        }
        val rootKey = when {
            parentDocumentId != null -> null
            child.isManaged -> IMPORTS
            child.rootId == SHOTS -> SCREENSHOTS
            else -> ROOT
        }
        return rootKey to path
    }

    fun openFile(documentId: String, reading: Boolean): File {
        val parsed = parseOrThrow(documentId)
        val file = if (reading) resolve(parsed, documentId) else mutable(parsed, documentId)
        if (file.isDirectory || holdsRemote(parsed, file)) throw FileNotFoundException(documentId)
        return file
    }

    fun create(parentDocumentId: String, directory: Boolean, displayName: String): String {
        val parsed = parseOrThrow(parentDocumentId)
        val parent = mutable(parsed, parentDocumentId)
        if (!parent.isDirectory) throw FileNotFoundException(parentDocumentId)
        var target = child(parent, displayName)
        var index = 1
        while (exists(target)) target = File(parent, "$displayName (${index++})")
        val created = try {
            if (directory) target.mkdir() else target.createNewFile()
        } catch (error: IOException) {
            throw FileNotFoundException(displayName).apply { initCause(error) }
        }
        if (!created) throw FileNotFoundException(displayName)
        return ParsedId(parsed.rootId, parsed.segments + target.name).canonicalId
    }

    fun deleteDocument(documentId: String) {
        val parsed = parseOrThrow(documentId)
        delete(mutable(parsed, documentId, removing = true))
    }

    fun rename(documentId: String, displayName: String): String {
        val parsed = parseOrThrow(documentId)
        val source = mutable(parsed, documentId, removing = true)
        val target = child(source.parentFile ?: throw FileNotFoundException(documentId), displayName)
        if ((parsed.isManaged && exists(target)) || holdsRemote(parsed, source) || !source.renameTo(target)) {
            throw FileNotFoundException(documentId)
        }
        return ParsedId(parsed.rootId, parsed.segments.dropLast(1) + target.name).canonicalId
    }
}

/**
 * Drive C:, managed game copies and screenshots as separate roots of the
 * system Files app. DocumentsUI rejects an empty root ID, so documents are
 * identified by `C:`, `Games:` or `Shots:` followed by the path below that root.
 */
class DriveProvider : DocumentsProvider() {
    companion object {
        const val AUTHORITY = BuildConfig.APPLICATION_ID + ".drive"
        const val ROOT = DriveDocuments.ROOT
        const val DRIVE = DriveDocuments.DRIVE
        const val GAMES = DriveDocuments.GAMES
        const val SHOTS = DriveDocuments.SHOTS
        private const val IMPORTS = DriveDocuments.IMPORTS
        private const val SCREENSHOTS = DriveDocuments.SCREENSHOTS
        @Volatile var gameRunning = false
        private val ROOT_COLUMNS = arrayOf(
            Root.COLUMN_ROOT_ID, Root.COLUMN_FLAGS, Root.COLUMN_TITLE,
            Root.COLUMN_DOCUMENT_ID, Root.COLUMN_ICON,
        )
        private val DOCUMENT_COLUMNS = arrayOf(
            Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME, Document.COLUMN_MIME_TYPE,
            Document.COLUMN_FLAGS, Document.COLUMN_SIZE, Document.COLUMN_LAST_MODIFIED,
        )
    }

    private val store: DriveDocuments
        get() = DriveDocuments(context!!.dataDir, { gameRunning }) { file ->
            runCatching { Os.getxattr(file.path, "user.hitode.network") }.isSuccess
        }

    override fun onCreate() = true

    private fun type(entry: DriveEntry) = if (entry.isDirectory) Document.MIME_TYPE_DIR else
        MimeTypeMap.getSingleton().getMimeTypeFromExtension(entry.extension.lowercase())
            ?: "application/octet-stream"

    private fun row(cursor: MatrixCursor, entry: DriveEntry) {
        cursor.newRow()
            .add(Document.COLUMN_DOCUMENT_ID, entry.id)
            .add(Document.COLUMN_DISPLAY_NAME, entry.displayName)
            .add(Document.COLUMN_MIME_TYPE, type(entry))
            .add(Document.COLUMN_FLAGS, entry.flags)
            .add(Document.COLUMN_SIZE, entry.size)
            .add(Document.COLUMN_LAST_MODIFIED, entry.lastModified)
    }

    override fun queryRoots(projection: Array<out String>?): Cursor {
        val cursor = MatrixCursor(projection ?: ROOT_COLUMNS)
        val documents = store
        documents.drive.mkdirs()
        cursor.newRow()
            .add(Root.COLUMN_ROOT_ID, ROOT)
            .add(Root.COLUMN_FLAGS, Root.FLAG_SUPPORTS_CREATE or Root.FLAG_SUPPORTS_IS_CHILD)
            .add(Root.COLUMN_TITLE, "Hitode C:")
            .add(Root.COLUMN_DOCUMENT_ID, DRIVE)
            .add(Root.COLUMN_ICON, R.mipmap.ic_launcher)
        documents.imports.mkdirs()
        cursor.newRow()
            .add(Root.COLUMN_ROOT_ID, IMPORTS)
            .add(Root.COLUMN_FLAGS, Root.FLAG_SUPPORTS_IS_CHILD)
            .add(Root.COLUMN_TITLE, "Hitode Games")
            .add(Root.COLUMN_DOCUMENT_ID, GAMES)
            .add(Root.COLUMN_ICON, R.mipmap.ic_launcher)
        documents.screenshots.mkdirs()
        cursor.newRow()
            .add(Root.COLUMN_ROOT_ID, SCREENSHOTS)
            .add(Root.COLUMN_FLAGS, Root.FLAG_SUPPORTS_IS_CHILD)
            .add(Root.COLUMN_TITLE, "Hitode Screenshots")
            .add(Root.COLUMN_DOCUMENT_ID, SHOTS)
            .add(Root.COLUMN_ICON, R.mipmap.ic_launcher)
        return cursor
    }

    override fun queryDocument(documentId: String, projection: Array<out String>?): Cursor {
        val cursor = MatrixCursor(projection ?: DOCUMENT_COLUMNS)
        row(cursor, store.entry(documentId))
        return cursor
    }

    override fun queryChildDocuments(
        parentDocumentId: String,
        projection: Array<out String>?,
        sortOrder: String?,
    ): Cursor {
        val cursor = MatrixCursor(projection ?: DOCUMENT_COLUMNS)
        store.children(parentDocumentId).forEach { row(cursor, it) }
        return cursor
    }

    override fun isChildDocument(parentDocumentId: String, documentId: String) =
        DriveDocuments.isChildDocument(parentDocumentId, documentId)

    override fun findDocumentPath(parentDocumentId: String?, childDocumentId: String): DocumentsContract.Path {
        val (rootKey, path) = store.path(parentDocumentId, childDocumentId)
        return DocumentsContract.Path(rootKey, path)
    }

    override fun getDocumentType(documentId: String) = type(store.entry(documentId))

    override fun openDocument(
        documentId: String,
        mode: String,
        signal: CancellationSignal?,
    ): ParcelFileDescriptor {
        val access = ParcelFileDescriptor.parseMode(mode)
        val reading = access == ParcelFileDescriptor.MODE_READ_ONLY
        return ParcelFileDescriptor.open(store.openFile(documentId, reading), access)
    }

    override fun createDocument(parentDocumentId: String, mimeType: String, displayName: String): String =
        store.create(parentDocumentId, mimeType == Document.MIME_TYPE_DIR, displayName)

    override fun deleteDocument(documentId: String) {
        store.deleteDocument(documentId)
    }

    override fun renameDocument(documentId: String, displayName: String): String =
        store.rename(documentId, displayName)
}
