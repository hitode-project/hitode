package org.hitode.launcher

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Path
import android.os.Build
import android.util.SparseArray
import android.util.SparseIntArray
import android.view.ActionMode
import android.view.InputDevice
import android.view.MotionEvent
import android.view.RoundedCorner
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.WindowInsets
import android.webkit.WebView
import android.widget.FrameLayout
import androidx.core.graphics.Insets
import androidx.core.view.WindowInsetsCompat
import kotlin.math.hypot
import kotlin.math.roundToInt

private const val TARGET_OVERLAY = 0
private const val TARGET_GAME = 1
private const val TARGET_EDGE = 2
private const val TARGET_MOUSE = 3

/** `nativePen` actions beyond MotionEvent's own down, up, move and cancel. */
private const val PEN_HOVER = 7
private const val PEN_HOVER_EXIT = 10
private const val PEN_BUTTONS = 11

/** The stylus barrel buttons in `nativePen`'s button mask. */
private const val PEN_PRIMARY = 1
private const val PEN_SECONDARY = 2

/** `nativeMouse`'s button mask. */
private const val MOUSE_LEFT = 1
private const val MOUSE_RIGHT = 2
private const val MOUSE_MIDDLE = 4

private fun mouseButtons(event: MotionEvent): Int {
    val state = event.buttonState
    var buttons = 0
    if (state and MotionEvent.BUTTON_PRIMARY != 0) buttons = buttons or MOUSE_LEFT
    if (state and MotionEvent.BUTTON_SECONDARY != 0) buttons = buttons or MOUSE_RIGHT
    if (state and MotionEvent.BUTTON_TERTIARY != 0) buttons = buttons or MOUSE_MIDDLE
    return buttons
}

/**
 * A mouse or trackpad pointer. A trackpad's gestures, such as a two-finger
 * swipe, are fingers with no button, which the finger gestures read as such.
 */
private fun isMouse(event: MotionEvent, index: Int): Boolean =
    event.getToolType(index) == MotionEvent.TOOL_TYPE_MOUSE ||
        (!isPen(event, index) && event.isFromSource(InputDevice.SOURCE_MOUSE) && event.buttonState != 0)

private fun isPen(event: MotionEvent, index: Int): Boolean {
    val tool = event.getToolType(index)
    return tool == MotionEvent.TOOL_TYPE_STYLUS || tool == MotionEvent.TOOL_TYPE_ERASER
}

/** The pen's barrel buttons. Older stylus drivers report them as the mouse's secondary and tertiary. */
private fun penButtons(event: MotionEvent): Int {
    val state = event.buttonState
    var buttons = 0
    if (state and (MotionEvent.BUTTON_STYLUS_PRIMARY or MotionEvent.BUTTON_SECONDARY) != 0) buttons = buttons or PEN_PRIMARY
    if (state and (MotionEvent.BUTTON_STYLUS_SECONDARY or MotionEvent.BUTTON_TERTIARY) != 0) buttons = buttons or PEN_SECONDARY
    return buttons
}

/** Native game surface below the transparent overlay, with one target per pointer. */
class GameContainer(private val activity: MainActivity, val webView: WebView) :
    FrameLayout(activity), SurfaceHolder.Callback {
    private data class EdgeTouch(val x: Float, val y: Float, var moved: Boolean = false)

    private val surfaceView = SurfaceView(activity)
    internal val subtitleMenu = SubtitleMenu(activity::nativeSubtitleMenu)

    override fun startActionModeForChild(child: View, callback: ActionMode.Callback, type: Int): ActionMode? {
        val wrapped = if (child === webView && type == ActionMode.TYPE_FLOATING) {
            subtitleMenu.wrap(callback)
        } else callback
        return super.startActionModeForChild(child, wrapped, type)
    }

    private val cursor = Cursor(activity)
    private val pointerTargets = SparseIntArray()
    private val edgeTouches = SparseArray<EdgeTouch>()
    private var overlayDownTime = 0L
    private var gestureInsets = Insets.NONE
    private var imeVisible = false
    /** A pen hovers over the game rather than the overlay. */
    private var penHover = false

    init {
        setBackgroundColor(Color.BLACK)
        surfaceView.holder.addCallback(this)
        addView(surfaceView, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT))
        addView(webView, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT))
        addView(cursor, LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT))
    }

    override fun onApplyWindowInsets(insets: WindowInsets): WindowInsets {
        val compat = WindowInsetsCompat.toWindowInsetsCompat(insets, this)
        val imeNow = compat.isVisible(WindowInsetsCompat.Type.ime())
        if (imeVisible && !imeNow) {
            post { activity.reapplyGameBars() }
        }
        imeVisible = imeNow
        placeGame(insets, compat)
        return super.onApplyWindowInsets(insets)
    }

    override fun onSizeChanged(width: Int, height: Int, oldWidth: Int, oldHeight: Int) {
        super.onSizeChanged(width, height, oldWidth, oldHeight)
        post {
            rootWindowInsets?.let { insets ->
                placeGame(insets, WindowInsetsCompat.toWindowInsetsCompat(insets, this))
            }
        }
    }

    // AND-APP-16: report what hides the screen and keep the surface clear of cutouts.
    private fun placeGame(insets: WindowInsets, compat: WindowInsetsCompat) {
        if (width == 0 || height == 0) return
        val density = resources.displayMetrics.density
        val cutouts = insets.displayCutout?.boundingRects.orEmpty()
            .flatMap { listOf(it.left, it.top, it.width(), it.height()) }
            .map { it / density }
            .toFloatArray()
        val radius = if (Build.VERSION.SDK_INT >= 31) {
            listOf(
                RoundedCorner.POSITION_TOP_LEFT, RoundedCorner.POSITION_TOP_RIGHT,
                RoundedCorner.POSITION_BOTTOM_RIGHT, RoundedCorner.POSITION_BOTTOM_LEFT,
            ).maxOf { insets.getRoundedCorner(it)?.radius ?: 0 } / density
        } else 0f
        // Guard system gesture strips, any visible navigation bar, and the 20 dp
        // transient-swipe edge of a hidden navigation bar.
        val transientEdge = (20 * density).roundToInt()
        val hiddenNav = Insets.min(
            compat.getInsetsIgnoringVisibility(WindowInsetsCompat.Type.navigationBars()),
            Insets.of(transientEdge, transientEdge, transientEdge, transientEdge),
        )
        val types = WindowInsetsCompat.Type.systemGestures() or WindowInsetsCompat.Type.navigationBars()
        val gestures = Insets.max(compat.getInsets(types), hiddenNav)
        gestureInsets = gestures
        val area = activity.nativeScreen(
            width / density, height / density, cutouts, radius,
            listOf(gestures.top, gestures.right, gestures.bottom, gestures.left)
                .map { it / density }.toFloatArray(),
            density,
        ) ?: return
        // Symmetric margins keep the surface centred to the pixel.
        val left = (area[0] * density).roundToInt()
        val top = (area[1] * density).roundToInt()
        val params = surfaceView.layoutParams as LayoutParams
        if (params.leftMargin != left || params.topMargin != top) {
            params.setMargins(left, top, left, top)
            surfaceView.layoutParams = params
        }
    }

    /** Shows the trackpad or pen cursor at a point of the game surface, in pixels. */
    fun setCursor(shown: Boolean, x: Float, y: Float, context: Boolean) {
        cursor.visibility = if (shown) View.VISIBLE else View.GONE
        cursor.setContext(context)
        cursor.translationX = surfaceView.left + x - cursor.tip
        cursor.translationY = surfaceView.top + y - cursor.tip
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        val frame = holder.surfaceFrame
        activity.nativeSurfaceCreated(holder.surface, frame.width(), frame.height())
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        activity.nativeSurfaceChanged(holder.surface, width, height)
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        val frame = holder.surfaceFrame
        activity.nativeSurfaceDestroyed(holder.surface, frame.width(), frame.height())
    }

    private fun routePointer(x: Float, y: Float, precise: Boolean = false): Int {
        val density = resources.displayMetrics.density
        if (!activity.nativeRouteTouch(x / density, y / density)) return TARGET_OVERLAY
        // A stylus tip or a mouse is never a system edge-swipe gesture; route straight to the game.
        if (precise) return TARGET_GAME
        // Let a system gesture or transient bar swipe start without sending motion to Wine.
        val edge = x < gestureInsets.left || x >= width - gestureInsets.right ||
            y < gestureInsets.top || y >= height - gestureInsets.bottom
        return if (edge) TARGET_EDGE else TARGET_GAME
    }

    // AND-APP-12, HOST-OVL-4: each pointer keeps the target selected at press until lift.
    override fun dispatchTouchEvent(event: MotionEvent): Boolean {
        val action = event.actionMasked
        if (action == MotionEvent.ACTION_DOWN) {
            pointerTargets.clear()
            edgeTouches.clear()
        }
        if (action == MotionEvent.ACTION_DOWN || action == MotionEvent.ACTION_POINTER_DOWN) {
            val idx = event.actionIndex
            val mouse = isMouse(event, idx)
            val target = routePointer(event.getX(idx), event.getY(idx), mouse || isPen(event, idx))
            pointerTargets.put(
                event.getPointerId(idx),
                if (mouse && target == TARGET_GAME) TARGET_MOUSE else target,
            )
        }

        fun targetOf(index: Int): Int =
            pointerTargets.get(event.getPointerId(index), TARGET_OVERLAY)

        fun forwardGame(index: Int, pointerAction: Int) {
            val x = event.getX(index) - surfaceView.left
            val y = event.getY(index) - surfaceView.top
            if (isPen(event, index)) {
                activity.nativePen(
                    pointerAction, x, y,
                    event.getToolType(index) == MotionEvent.TOOL_TYPE_ERASER, penButtons(event),
                )
            } else {
                // AND-APP-14: a wide contact just after the pen is a palm.
                val radius = event.getTouchMajor(index) / 2f / resources.displayMetrics.density
                activity.nativeTouch(event.getPointerId(index), pointerAction, x, y, radius)
            }
        }

        fun forwardMouse(index: Int, held: Boolean) {
            // A press always holds something, even from a source that names no button.
            val buttons = if (held) mouseButtons(event).takeIf { it != 0 } ?: MOUSE_LEFT else 0
            activity.nativeMouse(
                event.getX(index) - surfaceView.left, event.getY(index) - surfaceView.top, buttons,
            )
        }

        // AND-APP-18: touches starting in system gesture or transient bar strips
        // never send motion to Wine, but a stationary completed tap still reaches
        // small buttons along the screen edges (such as the game's bottom toolbar).
        val edgeSlop = 10f * resources.displayMetrics.density
        fun forwardEdgeTap(pointerId: Int, x: Float, y: Float) {
            activity.nativeTouch(
                pointerId, MotionEvent.ACTION_DOWN,
                x - surfaceView.left, y - surfaceView.top, 0f,
            )
            activity.nativeTouch(
                pointerId, MotionEvent.ACTION_UP,
                x - surfaceView.left, y - surfaceView.top, 0f,
            )
        }

        when (action) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> {
                val idx = event.actionIndex
                when (targetOf(idx)) {
                    TARGET_GAME -> forwardGame(idx, MotionEvent.ACTION_DOWN)
                    TARGET_MOUSE -> forwardMouse(idx, true)
                    TARGET_EDGE -> {
                        val x = event.getX(idx)
                        val y = event.getY(idx)
                        // Only defer edge taps that land on the game surface itself;
                        // touches in outer letterbox margins remain ignored.
                        if (x >= surfaceView.left && x < surfaceView.right &&
                            y >= surfaceView.top && y < surfaceView.bottom
                        ) {
                            edgeTouches.put(event.getPointerId(idx), EdgeTouch(x, y))
                        }
                    }
                }
            }
            MotionEvent.ACTION_MOVE -> {
                for (index in 0 until event.pointerCount) {
                    when (targetOf(index)) {
                        TARGET_GAME -> forwardGame(index, MotionEvent.ACTION_MOVE)
                        TARGET_MOUSE -> forwardMouse(index, true)
                        TARGET_EDGE -> {
                            val edge = edgeTouches.get(event.getPointerId(index))
                            if (edge != null && !edge.moved &&
                                hypot(event.getX(index) - edge.x, event.getY(index) - edge.y) > edgeSlop
                            ) {
                                edge.moved = true
                            }
                        }
                    }
                }
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> {
                val idx = event.actionIndex
                // API 29+ reports single-pointer cancellation during multi-touch via
                // ACTION_POINTER_UP (and defensively ACTION_UP) with MotionEvent.FLAG_CANCELED (0x20).
                val canceled = (event.flags and 0x20) != 0
                when (targetOf(idx)) {
                    TARGET_GAME -> forwardGame(
                        idx,
                        if (canceled) MotionEvent.ACTION_CANCEL else MotionEvent.ACTION_UP,
                    )
                    TARGET_MOUSE -> forwardMouse(idx, false)
                    TARGET_EDGE -> {
                        val pointerId = event.getPointerId(idx)
                        val edge = edgeTouches.get(pointerId)
                        edgeTouches.remove(pointerId)
                        var otherGameActive = false
                        for (index in 0 until event.pointerCount) {
                            if (index != idx && targetOf(index) == TARGET_GAME) {
                                otherGameActive = true
                                break
                            }
                        }
                        if (!canceled && !otherGameActive && edge != null && !edge.moved &&
                            hypot(event.getX(idx) - edge.x, event.getY(idx) - edge.y) <= edgeSlop
                        ) {
                            forwardEdgeTap(pointerId, edge.x, edge.y)
                        }
                    }
                }
            }
            MotionEvent.ACTION_CANCEL -> {
                for (index in 0 until event.pointerCount) {
                    when (targetOf(index)) {
                        TARGET_GAME -> forwardGame(index, MotionEvent.ACTION_CANCEL)
                        TARGET_MOUSE -> forwardMouse(index, false)
                    }
                }
                edgeTouches.clear()
            }
        }

        var overlayCount = 0
        for (index in 0 until event.pointerCount) {
            if (targetOf(index) == TARGET_OVERLAY) overlayCount++
        }

        val handled = if (overlayCount == 0) {
            true
        } else if (action == MotionEvent.ACTION_DOWN && overlayCount == event.pointerCount) {
            overlayDownTime = event.downTime
            super.dispatchTouchEvent(event)
        } else if (overlayCount == event.pointerCount && overlayDownTime == event.downTime) {
            super.dispatchTouchEvent(event)
        } else {
            dispatchOverlaySubset(event, action, overlayCount)
        }

        if (action == MotionEvent.ACTION_POINTER_UP) {
            pointerTargets.delete(event.getPointerId(event.actionIndex))
        } else if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) {
            pointerTargets.clear()
            edgeTouches.clear()
        }
        return handled
    }

    /**
     * AND-APP-14: a pen or mouse hovering over the game moves its mouse; over
     * the overlay it reaches the webview, so the quick radial can light a slot.
     */
    override fun dispatchHoverEvent(event: MotionEvent): Boolean {
        if (!isPen(event, 0)) {
            // The exit before a press, or at the view's edge, moves nothing.
            if (event.isFromSource(InputDevice.SOURCE_MOUSE) &&
                event.actionMasked != MotionEvent.ACTION_HOVER_EXIT &&
                routePointer(event.x, event.y, true) == TARGET_GAME
            ) {
                activity.nativeMouse(event.x - surfaceView.left, event.y - surfaceView.top, 0)
                return true
            }
            return super.dispatchHoverEvent(event)
        }
        val over = event.actionMasked != MotionEvent.ACTION_HOVER_EXIT &&
            routePointer(event.x, event.y) != TARGET_OVERLAY
        if (over) {
            penHover = true
            activity.nativePen(
                PEN_HOVER, event.x - surfaceView.left, event.y - surfaceView.top, false, penButtons(event),
            )
            return true
        }
        if (penHover) {
            penHover = false
            activity.nativePen(PEN_HOVER_EXIT, 0f, 0f, false, 0)
        }
        return super.dispatchHoverEvent(event)
    }

    /**
     * The pen's barrel buttons, pressed or let go while hovering. Forwarded
     * even when the quick radial's modal layer ended `penHover`, so clicking
     * the side button again still dismisses the pen's open radial (`Pen::buttons`).
     */
    override fun dispatchGenericMotionEvent(event: MotionEvent): Boolean {
        val action = event.actionMasked
        if (isPen(event, 0) &&
            (action == MotionEvent.ACTION_BUTTON_PRESS || action == MotionEvent.ACTION_BUTTON_RELEASE)
        ) {
            activity.nativePen(PEN_BUTTONS, 0f, 0f, false, penButtons(event))
            if (penHover) return true
        }
        // AND-APP-14: a mouse wheel over the game turns the guest's.
        if (action == MotionEvent.ACTION_SCROLL && event.isFromSource(InputDevice.SOURCE_MOUSE) &&
            routePointer(event.x, event.y, true) == TARGET_GAME
        ) {
            activity.nativeWheel(event.getAxisValue(MotionEvent.AXIS_VSCROLL))
            return true
        }
        return super.dispatchGenericMotionEvent(event)
    }

    private fun dispatchOverlaySubset(event: MotionEvent, action: Int, overlayCount: Int): Boolean {
        val actionIdx = event.actionIndex
        val actionIsOverlay =
            pointerTargets.get(event.getPointerId(actionIdx), TARGET_OVERLAY) == TARGET_OVERLAY
        if ((action == MotionEvent.ACTION_POINTER_DOWN || action == MotionEvent.ACTION_POINTER_UP) &&
            !actionIsOverlay
        ) {
            return true
        }

        val properties = Array(overlayCount) { MotionEvent.PointerProperties() }
        val coords = Array(overlayCount) { MotionEvent.PointerCoords() }
        var mappedActionIdx = 0
        var out = 0
        for (index in 0 until event.pointerCount) {
            if (pointerTargets.get(event.getPointerId(index), TARGET_OVERLAY) != TARGET_OVERLAY) {
                continue
            }
            if (index == actionIdx) mappedActionIdx = out
            event.getPointerProperties(index, properties[out])
            event.getPointerCoords(index, coords[out])
            out++
        }

        val filteredAction = when (action) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> {
                if (overlayCount == 1) {
                    overlayDownTime = event.eventTime
                    MotionEvent.ACTION_DOWN
                } else {
                    MotionEvent.ACTION_POINTER_DOWN or
                        (mappedActionIdx shl MotionEvent.ACTION_POINTER_INDEX_SHIFT)
                }
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> {
                if (overlayCount == 1) {
                    MotionEvent.ACTION_UP
                } else {
                    MotionEvent.ACTION_POINTER_UP or
                        (mappedActionIdx shl MotionEvent.ACTION_POINTER_INDEX_SHIFT)
                }
            }
            MotionEvent.ACTION_MOVE -> MotionEvent.ACTION_MOVE
            MotionEvent.ACTION_CANCEL -> MotionEvent.ACTION_CANCEL
            else -> return true
        }

        val filtered = MotionEvent.obtain(
            overlayDownTime,
            event.eventTime,
            filteredAction,
            overlayCount,
            properties,
            coords,
            event.metaState,
            event.buttonState,
            event.xPrecision,
            event.yPrecision,
            event.deviceId,
            event.edgeFlags,
            event.source,
            event.flags,
        )
        return try {
            super.dispatchTouchEvent(filtered)
        } finally {
            filtered.recycle()
        }
    }
}

/** The trackpad cursor: a white arrow with a dark outline. */
private class Cursor(context: Context) : View(context) {
    private val scale = context.resources.displayMetrics.density
    /** The arrow's tip, inset on both axes so the outline is not clipped. */
    val tip = scale
    private val arrow = Path().apply {
        moveTo(0f, 0f)
        lineTo(0f, 17f)
        lineTo(4.5f, 12.5f)
        lineTo(7.5f, 19f)
        lineTo(10f, 18f)
        lineTo(7f, 11.5f)
        lineTo(13f, 11.5f)
        close()
    }
    /** A menu badge by the arrow: the pen's side button makes the tip click right. */
    private val badge = Path().apply {
        addRoundRect(9f, 13f, 19f, 21f, 1.5f, 1.5f, Path.Direction.CW)
    }
    private val badgeLines = Path().apply {
        for (y in floatArrayOf(15.5f, 17f, 18.5f)) {
            moveTo(11f, y)
            lineTo(17f, y)
        }
    }
    private var badged = false
    private val fill = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = Color.WHITE }
    private val outline = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        color = Color.BLACK
        style = Paint.Style.STROKE
        strokeWidth = 1.5f
        strokeJoin = Paint.Join.ROUND
    }

    init {
        visibility = GONE
    }

    fun setContext(shown: Boolean) {
        if (badged != shown) {
            badged = shown
            invalidate()
        }
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val size = (22 * scale).roundToInt()
        setMeasuredDimension(size, size)
    }

    override fun onDraw(canvas: Canvas) {
        canvas.translate(tip, tip)
        canvas.scale(scale, scale)
        canvas.drawPath(arrow, fill)
        canvas.drawPath(arrow, outline)
        if (badged) {
            canvas.drawPath(badge, fill)
            canvas.drawPath(badge, outline)
            canvas.drawPath(badgeLines, outline)
        }
    }
}
