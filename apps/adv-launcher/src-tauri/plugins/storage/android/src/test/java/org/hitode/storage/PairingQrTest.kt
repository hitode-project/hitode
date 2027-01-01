package org.hitode.storage

import org.junit.Assert.*
import org.junit.Test

class PairingQrTest {
    // spec: HOST-SAVE-9
    @Test fun onlyPairingLinks() {
        val uri = "hitode-pair://v2?h=192.0.2.1&p=12345&k=AAAA-BBBB&fp=" + "ab".repeat(16)
        assertTrue(isPairingUri(uri))
        assertTrue(isPairingUri(uri.replace("192.0.2.1", "[2001:db8::1]")))
        for (bad in listOf(uri + "&h=other", uri.dropLast(1), uri + "\n", uri.replace("v2", "v1"),
            uri.replace("12345", "0"), uri.replace("12345", "65536"), uri.replace("AAAA", "UUUU"),
            uri.replace("192", "例"), uri.replace("192", "a".repeat(512)), "https://example.invalid")) {
            assertFalse(isPairingUri(bad))
        }
    }

    // spec: HOST-SAVE-9
    @Test fun selectsNearHd() {
        val hd = FrameSize(1280, 720)
        assertEquals(hd, chooseFrame(listOf(FrameSize(640, 480), hd, FrameSize(1920, 1080))))
        assertNull(chooseFrame(listOf(FrameSize(0, 0))))
    }

    // spec: HOST-SAVE-9
    @Test fun rotatesAndCropsWithoutStretching() {
        val hd = FrameSize(1280, 720)
        val portrait = previewTransform(hd, FrameSize(1080, 2400), 90, 0, false)
        assertEquals(1.25f, portrait.scaleX, 0.001f)
        assertEquals(1f, portrait.scaleY, 0.001f)
        assertEquals(PreviewTransform(0.5625f, 1280f / 720, -90),
            previewTransform(hd, hd, 270, 90, false))
        assertEquals(180, previewTransform(hd, hd, 0, 180, true).rotation)
    }
}
