package org.hitode.launcher

import android.provider.DocumentsContract.Document
import java.io.File
import java.io.FileNotFoundException
import java.nio.file.Files
import java.nio.file.LinkOption
import org.junit.Assert.*
import org.junit.Test

class DriveProviderTest {
    private fun withStore(
        isGameRunning: () -> Boolean = { false },
        isRemote: (File) -> Boolean = { false },
        block: (File, DriveDocuments) -> Unit,
    ) {
        val dataDir = Files.createTempDirectory("drive-provider-test").toFile()
        try {
            block(dataDir, DriveDocuments(dataDir, isGameRunning, isRemote))
        } finally {
            dataDir.deleteRecursively()
        }
    }

    private inline fun assertNotFound(block: () -> Unit) {
        try {
            block()
            fail("Expected FileNotFoundException")
        } catch (_: FileNotFoundException) {
            // Expected.
        }
    }

    // spec: AND-APP-17
    @Test fun missingDocumentsThrowFileNotFoundInsteadOfReportingFakeFile() = withStore { dataDir, store ->
        val roaming = File(dataDir, "wine/drive_c/users/Player/AppData/Roaming").apply { mkdirs() }
        val missingDirId = "C:/users/Player/AppData/Roaming/Backup"
        val missingFileId = "C:/users/Player/AppData/Roaming/Backup/save.dat"

        // SAF mounts that probe synthesized child document IDs must see FileNotFoundException
        // before creating directories or files, not a phantom non-directory document.
        assertNotFound { store.entry(missingDirId) }
        assertNotFound { store.children(missingDirId) }
        assertNotFound { store.openFile(missingDirId, reading = true) }
        assertNotFound { store.openFile(missingDirId, reading = false) }
        assertNotFound { store.create(missingDirId, directory = false, displayName = "save.dat") }
        assertNotFound { store.deleteDocument(missingDirId) }
        assertNotFound { store.rename(missingDirId, "Other") }
        assertNotFound { store.path(null, missingDirId) }

        val createdDirId = store.create("C:/users/Player/AppData/Roaming", directory = true, displayName = "Backup")
        assertEquals(missingDirId, createdDirId)
        val dirEntry = store.entry(createdDirId)
        assertTrue(dirEntry.isDirectory)
        assertEquals("Backup", dirEntry.displayName)
        assertTrue(File(roaming, "Backup").isDirectory)

        assertNotFound { store.entry(missingFileId) }
        assertNotFound { store.openFile(missingFileId, reading = false) }

        val createdFileId = store.create(createdDirId, directory = false, displayName = "save.dat")
        assertEquals(missingFileId, createdFileId)
        val fileEntry = store.entry(createdFileId)
        assertFalse(fileEntry.isDirectory)
        assertEquals("dat", fileEntry.extension)
        assertEquals(File(roaming, "Backup/save.dat"), store.openFile(createdFileId, reading = false))
    }

    @Test fun directoryAndFileOperationsEnforceKindAndRejectInvalidPaths() = withStore { dataDir, store ->
        val rootEntry = store.entry("C:")
        assertTrue(rootEntry.isDirectory)
        assertEquals("C:", rootEntry.displayName)
        assertEquals(Document.FLAG_DIR_SUPPORTS_CREATE, rootEntry.flags)

        val fileId = store.create("C:", directory = false, displayName = "notes.txt")
        assertNotFound { store.children(fileId) }
        assertNotFound { store.create(fileId, directory = false, displayName = "child.txt") }
        assertNotFound { store.openFile("C:", reading = true) }
        assertNotFound { store.openFile("C:", reading = false) }

        assertNotFound { store.entry("C:/../outside") }
        assertNotFound { store.entry("C:/./notes.txt") }
        assertNotFound { store.entry("C://notes.txt") }
        assertNotFound { store.entry("C:/notes\u0000.txt") }
        assertNotFound { store.entry("Other:/notes.txt") }
        assertNotFound { store.create("C:", directory = false, displayName = "bad/name") }
        assertNotFound { store.create("C:", directory = false, displayName = "..") }
        assertNotFound { store.create("C:", directory = false, displayName = "bad\u0000name") }

        assertTrue(File(dataDir, "wine/drive_c/notes.txt").isFile)
    }

    @Test fun symlinksPreserveReadOnlyWineLinksAndBrokenLinkCleanup() = withStore { dataDir, store ->
        val drive = store.drive.apply { mkdirs() }
        val outside = File(dataDir, "wine_dist/kernel32.dll").apply {
            parentFile!!.mkdirs()
            writeText("dll")
        }
        val externalLink = File(drive, "windows/system32/kernel32.dll").apply { parentFile!!.mkdirs() }
        Files.createSymbolicLink(externalLink.toPath(), outside.toPath())

        val externalEntry = store.entry("C:/windows/system32/kernel32.dll")
        assertEquals(0, externalEntry.flags)
        assertEquals(externalLink, store.openFile("C:/windows/system32/kernel32.dll", reading = true))
        assertNotFound { store.openFile("C:/windows/system32/kernel32.dll", reading = false) }
        assertNotFound { store.deleteDocument("C:/windows/system32/kernel32.dll") }
        assertTrue(outside.exists())

        val brokenLink = File(drive, "stale.lnk")
        Files.createSymbolicLink(brokenLink.toPath(), File(drive, "missing-target").toPath())
        assertTrue(Files.exists(brokenLink.toPath(), LinkOption.NOFOLLOW_LINKS))

        val brokenEntry = store.entry("C:/stale.lnk")
        assertEquals("C:/stale.lnk", brokenEntry.id)
        val dedupId = store.create("C:", directory = false, displayName = "stale.lnk")
        assertEquals("C:/stale.lnk (1)", dedupId)

        store.deleteDocument("C:/stale.lnk")
        assertFalse(Files.exists(brokenLink.toPath(), LinkOption.NOFOLLOW_LINKS))
    }

    // spec: AND-APP-17
    @Test fun managedGamesRootProtectsTopLevelCopiesAndReturnsDocumentPath() = withStore(
        isGameRunning = { false },
    ) { dataDir, store ->
        val save = File(dataDir, "imports/game1/Title/save.dat").apply {
            parentFile!!.mkdirs()
            writeText("save")
        }

        val gamesEntry = store.entry("Games:")
        assertTrue(gamesEntry.isDirectory)
        assertEquals(0, gamesEntry.flags)
        assertNotFound { store.create("Games:", directory = true, displayName = "manual") }
        assertNotFound { store.entry("Games:/missing") }

        val wrapperEntry = store.entry("Games:/game1")
        assertEquals(Document.FLAG_DIR_SUPPORTS_CREATE, wrapperEntry.flags)
        assertNotFound { store.deleteDocument("Games:/game1") }
        assertNotFound { store.rename("Games:/game1", "renamed") }

        val payloadEntry = store.entry("Games:/game1/Title")
        assertEquals(Document.FLAG_DIR_SUPPORTS_CREATE, payloadEntry.flags)
        assertNotFound { store.deleteDocument("Games:/game1/Title") }
        assertNotFound { store.rename("Games:/game1/Title", "renamed") }

        val saveEntry = store.entry("Games:/game1/Title/save.dat")
        assertEquals(
            Document.FLAG_SUPPORTS_WRITE or Document.FLAG_SUPPORTS_DELETE or Document.FLAG_SUPPORTS_RENAME,
            saveEntry.flags,
        )
        assertEquals(save, store.openFile("Games:/game1/Title/save.dat", reading = false))

        assertEquals(
            "imports" to listOf("Games:", "Games:/game1", "Games:/game1/Title", "Games:/game1/Title/save.dat"),
            store.path(null, "Games:/game1/Title/save.dat"),
        )
        assertEquals(
            null to listOf("Games:/game1", "Games:/game1/Title"),
            store.path("Games:/game1", "Games:/game1/Title"),
        )

        val renamed = store.rename("Games:/game1/Title/save.dat", "save2.dat")
        assertEquals("Games:/game1/Title/save2.dat", renamed)
        store.deleteDocument(renamed)
        assertNotFound { store.entry(renamed) }
    }

    // spec: AND-APP-17
    @Test fun managedGamesRootBecomesReadOnlyWhileGameRuns() = withStore(
        isGameRunning = { true },
    ) { dataDir, store ->
        File(dataDir, "imports/game1/Title/save.dat").apply {
            parentFile!!.mkdirs()
            writeText("save")
        }

        val saveEntry = store.entry("Games:/game1/Title/save.dat")
        assertEquals(0, saveEntry.flags)
        assertNotFound { store.openFile("Games:/game1/Title/save.dat", reading = false) }
        assertNotFound { store.create("Games:/game1/Title", directory = false, displayName = "new.dat") }
        assertNotFound { store.deleteDocument("Games:/game1/Title/save.dat") }
        assertEquals(
            File(dataDir, "imports/game1/Title/save.dat"),
            store.openFile("Games:/game1/Title/save.dat", reading = true),
        )
        assertEquals(0, store.entry("Games:game1/Title/save.dat").flags)
        assertNotFound { store.openFile("Games:game1/Title/save.dat", reading = false) }
        assertNotFound { store.create("Games:game1/Title", directory = false, displayName = "new.dat") }
        assertNotFound { store.deleteDocument("Games:game1/Title/save.dat") }
        assertEquals(
            File(dataDir, "imports/game1/Title/save.dat"),
            store.openFile("Games:game1/Title/save.dat", reading = true),
        )
    }

    // spec: AND-APP-17
    @Test fun screenshotsRootListsAndDeletesShotsUnderItsOwnKey() = withStore { dataDir, store ->
        val shot = File(dataDir, "screenshots/g1/Title 2026-12-14 11.36.05.png").apply {
            parentFile!!.mkdirs()
            writeText("png")
        }
        assertEquals(listOf("Shots:/g1"), store.children("Shots:").map { it.id })
        assertEquals(
            "screenshots" to listOf("Shots:", "Shots:/g1", "Shots:/g1/${shot.name}"),
            store.path(null, "Shots:/g1/${shot.name}"),
        )
        store.deleteDocument("Shots:/g1/${shot.name}")
        assertFalse(shot.exists())
        assertNotFound { store.entry("Shots:/../imports") }
    }

    @Test fun isChildDocumentAcceptsBothSlashFormsAndRejectsInvalidIds() {
        assertTrue(DriveDocuments.isChildDocument("C:", "C:ProgramData/Archive/save.rar"))
        assertTrue(DriveDocuments.isChildDocument("C:", "C:/ProgramData/Archive/save.rar"))
        assertTrue(DriveDocuments.isChildDocument("C:", "C:notes.txt"))
        assertTrue(DriveDocuments.isChildDocument("Games:", "Games:game1/Title/save.dat"))
        assertTrue(DriveDocuments.isChildDocument("Games:", "Games:/game1/Title/save.dat"))

        assertTrue(DriveDocuments.isChildDocument("C:ProgramData", "C:ProgramData/Archive/save.rar"))
        assertTrue(DriveDocuments.isChildDocument("C:/ProgramData", "C:ProgramData/Archive/save.rar"))
        assertTrue(DriveDocuments.isChildDocument("C:ProgramData", "C:/ProgramData/Archive/save.rar"))
        assertTrue(DriveDocuments.isChildDocument("Games:game1", "Games:/game1/Title/save.dat"))
        assertTrue(DriveDocuments.isChildDocument("Games:/game1", "Games:game1/Title/save.dat"))

        assertTrue(DriveDocuments.isChildDocument("C:", "C:"))
        assertTrue(DriveDocuments.isChildDocument("C:/ProgramData", "C:ProgramData"))
        assertTrue(DriveDocuments.isChildDocument("C:ProgramData", "C:/ProgramData"))

        assertFalse(DriveDocuments.isChildDocument("C:Program", "C:ProgramData"))
        assertFalse(DriveDocuments.isChildDocument("C:/Program", "C:/ProgramData/save.rar"))
        assertFalse(DriveDocuments.isChildDocument("C:Program", "C:/ProgramData/save.rar"))
        assertFalse(DriveDocuments.isChildDocument("Games:game1", "Games:game10/Title"))

        assertFalse(DriveDocuments.isChildDocument("C:ProgramData/Archive", "C:ProgramData"))
        assertFalse(DriveDocuments.isChildDocument("C:ProgramData", "C:"))
        assertFalse(DriveDocuments.isChildDocument("C:", "Games:game1"))
        assertFalse(DriveDocuments.isChildDocument("Games:", "C:ProgramData"))

        assertFalse(DriveDocuments.isChildDocument("C:", "C:/"))
        assertFalse(DriveDocuments.isChildDocument("C:/", "C:/ProgramData"))
        assertFalse(DriveDocuments.isChildDocument("Games:", "Games:/"))
        assertFalse(DriveDocuments.isChildDocument("C:", "C:../outside"))
        assertFalse(DriveDocuments.isChildDocument("C:", "C:/../outside"))
        assertFalse(DriveDocuments.isChildDocument("C:", "C:./foo"))
        assertFalse(DriveDocuments.isChildDocument("C:", "C:a//b"))
        assertFalse(DriveDocuments.isChildDocument("C:", "C:a/"))
        assertFalse(DriveDocuments.isChildDocument("C:", "C://a"))
        assertFalse(DriveDocuments.isChildDocument("C:", "C:foo\u0000bar"))
        assertFalse(DriveDocuments.isChildDocument("Other:", "Other:foo"))
    }

    // spec: AND-APP-17
    @Test fun slashlessDocumentIdsWorkAcrossDriveAndGamesOperations() = withStore { dataDir, store ->
        assertNotFound { store.entry("C:/") }
        assertNotFound { store.entry("Games:/") }
        assertNotFound { store.entry("C:../outside") }
        assertNotFound { store.entry("C:./foo") }
        assertNotFound { store.entry("C:a//b") }
        assertNotFound { store.entry("C:a/") }
        assertNotFound { store.entry("C:foo\u0000bar") }
        assertNotFound { store.entry("Other:foo") }
        assertNotFound { store.entry("C") }

        val missingId = "C:ProgramData/Saves/pack.rar"
        assertNotFound { store.entry(missingId) }
        assertNotFound { store.children(missingId) }
        assertNotFound { store.openFile(missingId, reading = true) }
        assertNotFound { store.openFile(missingId, reading = false) }
        assertNotFound { store.create(missingId, directory = false, displayName = "x.dat") }
        assertNotFound { store.deleteDocument(missingId) }
        assertNotFound { store.rename(missingId, "other.rar") }
        assertNotFound { store.path(null, missingId) }

        assertEquals("C:/ProgramData", store.create("C:", directory = true, displayName = "ProgramData"))
        assertEquals(
            "C:/ProgramData/Saves",
            store.create("C:ProgramData", directory = true, displayName = "Saves"),
        )
        assertEquals(
            "C:/ProgramData/Saves/pack.rar",
            store.create("C:ProgramData/Saves", directory = false, displayName = "pack.rar"),
        )

        val expectedFile = File(dataDir, "wine/drive_c/ProgramData/Saves/pack.rar")
        val fileEntry = store.entry("C:ProgramData/Saves/pack.rar")
        assertEquals("C:/ProgramData/Saves/pack.rar", fileEntry.id)
        assertEquals("pack.rar", fileEntry.displayName)
        assertEquals("rar", fileEntry.extension)
        assertEquals(
            Document.FLAG_SUPPORTS_WRITE or Document.FLAG_SUPPORTS_DELETE or Document.FLAG_SUPPORTS_RENAME,
            fileEntry.flags,
        )
        assertEquals(listOf("pack.rar"), store.children("C:ProgramData/Saves").map { it.displayName })
        assertEquals(expectedFile, store.openFile("C:ProgramData/Saves/pack.rar", reading = true))
        assertEquals(expectedFile, store.openFile("C:ProgramData/Saves/pack.rar", reading = false))

        assertEquals(
            "drive" to listOf("C:", "C:/ProgramData", "C:/ProgramData/Saves", "C:/ProgramData/Saves/pack.rar"),
            store.path(null, "C:ProgramData/Saves/pack.rar"),
        )
        assertEquals(
            null to listOf("C:/ProgramData", "C:/ProgramData/Saves", "C:/ProgramData/Saves/pack.rar"),
            store.path("C:ProgramData", "C:ProgramData/Saves/pack.rar"),
        )
        assertEquals(
            null to listOf("C:/ProgramData", "C:/ProgramData/Saves", "C:/ProgramData/Saves/pack.rar"),
            store.path("C:/ProgramData", "C:ProgramData/Saves/pack.rar"),
        )
        assertEquals(
            null to listOf("C:/ProgramData"),
            store.path("C:ProgramData", "C:/ProgramData"),
        )
        assertNotFound { store.path("C:Program", "C:ProgramData/Saves/pack.rar") }
        assertNotFound { store.path("C:/", "C:/ProgramData/Saves/pack.rar") }

        assertEquals(
            "C:/ProgramData/Saves/pack2.rar",
            store.rename("C:ProgramData/Saves/pack.rar", "pack2.rar"),
        )
        store.deleteDocument("C:ProgramData/Saves/pack2.rar")
        assertNotFound { store.entry("C:ProgramData/Saves/pack2.rar") }

        val save = File(dataDir, "imports/game1/Title/save.dat").apply {
            parentFile!!.mkdirs()
            writeText("save")
        }
        assertEquals(Document.FLAG_DIR_SUPPORTS_CREATE, store.entry("Games:game1").flags)
        assertNotFound { store.deleteDocument("Games:game1") }
        assertNotFound { store.rename("Games:game1", "renamed") }
        assertEquals(Document.FLAG_DIR_SUPPORTS_CREATE, store.entry("Games:game1/Title").flags)
        assertNotFound { store.deleteDocument("Games:game1/Title") }
        assertNotFound { store.rename("Games:game1/Title", "renamed") }

        val saveEntry = store.entry("Games:game1/Title/save.dat")
        assertEquals("Games:/game1/Title/save.dat", saveEntry.id)
        assertEquals(
            Document.FLAG_SUPPORTS_WRITE or Document.FLAG_SUPPORTS_DELETE or Document.FLAG_SUPPORTS_RENAME,
            saveEntry.flags,
        )
        assertEquals(save, store.openFile("Games:game1/Title/save.dat", reading = false))
        assertEquals(listOf("save.dat"), store.children("Games:game1/Title").map { it.displayName })
        assertEquals(
            "imports" to listOf("Games:", "Games:/game1", "Games:/game1/Title", "Games:/game1/Title/save.dat"),
            store.path(null, "Games:game1/Title/save.dat"),
        )
        assertEquals(
            null to listOf("Games:/game1", "Games:/game1/Title", "Games:/game1/Title/save.dat"),
            store.path("Games:game1", "Games:/game1/Title/save.dat"),
        )
        assertEquals(
            "Games:/game1/Title/save2.dat",
            store.rename("Games:game1/Title/save.dat", "save2.dat"),
        )
        store.deleteDocument("Games:game1/Title/save2.dat")
        assertNotFound { store.entry("Games:game1/Title/save2.dat") }
    }

    // spec: HOST-NET-9
    @Test fun filesOnAServerAreNeitherOpenedNorMoved() =
        withStore(isRemote = { it.name == "voice.pak" }) { dataDir, store ->
            val title = File(dataDir, "imports/game1/Title")
            File(title, "data/sub").mkdirs()
            File(title, "saves").mkdirs()
            val remote = File(title, "data/sub/voice.pak").apply { writeText("zeros") }
            val save = File(title, "saves/save.dat").apply { writeText("save") }

            val id = "Games:/game1/Title/data/sub/voice.pak"
            assertEquals(Document.FLAG_SUPPORTS_DELETE, store.entry(id).flags)
            assertNotFound { store.openFile(id, reading = true) }
            assertNotFound { store.openFile(id, reading = false) }
            assertNotFound { store.rename(id, "other.pak") }
            assertNotFound { store.rename("Games:/game1/Title/data", "old") }
            assertTrue(remote.exists())

            // The player's own files in the same game stay usable.
            assertEquals(save, store.openFile("Games:/game1/Title/saves/save.dat", reading = false))
            store.rename("Games:/game1/Title/saves", "old")
            assertTrue(File(title, "old/save.dat").exists())
        }
}
