package org.hitode.storage

import kotlin.math.abs
import kotlin.math.max

private val host = Regex("[a-zA-Z0-9.:\\[\\]-]+")
private val code = Regex("[0-9a-tA-Tv-zV-Z]{4}-?[0-9a-tA-Tv-zV-Z]{4}")
private val fingerprint = Regex("[a-fA-F0-9]{32}")

fun isPairingUri(uri: String): Boolean {
    val prefix = "hitode-pair://v2?"
    if (uri.length > 512 || !uri.startsWith(prefix) || uri.any { it !in '!'..'~' }) return false
    val parts = uri.drop(prefix.length).split('&')
    if (parts.size != 4) return false
    val fields = parts.associate { it.substringBefore('=') to it.substringAfter('=', "") }
    val port = fields["p"].orEmpty()
    return host.matches(fields["h"].orEmpty()) && port.all { it in '0'..'9' } &&
        (port.toIntOrNull() ?: 0) in 1..65535 && code.matches(fields["k"].orEmpty()) &&
        fingerprint.matches(fields["fp"].orEmpty())
}

internal data class FrameSize(val width: Int, val height: Int)

internal fun chooseFrame(sizes: List<FrameSize>): FrameSize? =
    sizes.filter { it.width > 0 && it.height > 0 }.minByOrNull {
        abs(maxOf(it.width, it.height) - 1280) + abs(minOf(it.width, it.height) - 720)
    }

internal data class PreviewTransform(val scaleX: Float, val scaleY: Float, val rotation: Int)

// Camera2 already applies the sensor transform to TextureView, stretching it
// to the view. Undo that stretch, fill around the center and correct display rotation.
internal fun previewTransform(
    frame: FrameSize, view: FrameSize, sensor: Int, display: Int, front: Boolean
): PreviewTransform {
    val swapped = sensor % 180 != 0
    val w = if (swapped) frame.height else frame.width
    val h = if (swapped) frame.width else frame.height
    val rotated = display % 180 != 0
    val scale = max(
        view.width.toFloat() / (if (rotated) h else w),
        view.height.toFloat() / (if (rotated) w else h)
    )
    return PreviewTransform(w * scale / view.width, h * scale / view.height,
        if (front) display else -display)
}
