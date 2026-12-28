package com.localdesk.android.input

import kotlin.math.abs
import kotlin.math.max
import uniffi.localdesk_ffi.FfiMouseButton

interface InputDispatcher {
    fun move(point: Point)
    fun button(button: FfiMouseButton, down: Boolean, point: Point)
    fun wheel(dx: Int, dy: Int)
    fun key(hid: UInt, down: Boolean)
    fun clipboard(text: String)
    fun releaseAllInputs()
}
enum class TouchMode { TRACKPAD, DIRECT_TOUCH }
enum class Gesture { IDLE, PENDING_TAP, MOVE, DRAG, PINCH, SCROLL, CONSUMED }
data class TouchPointer(val id: Int, val point: Point)
enum class TrackpadSensitivity(val label: String, val multiplier: Float) { SLOW("慢", .75f), MEDIUM("中", 1f), FAST("快", 1.5f) }

object TrackpadAcceleration {
    fun gain(speed: Float, sensitivity: TrackpadSensitivity = TrackpadSensitivity.MEDIUM): Float {
        fun smooth(t: Float) = t * t * (3f - 2f * t)
        val base = when {
            speed <= 60f -> .70f
            speed < 200f -> .70f + .50f * smooth((speed - 60f) / 140f)
            speed < 650f -> 1.20f + 1.20f * smooth((speed - 200f) / 450f)
            else -> 2.40f
        }
        return base * sensitivity.multiplier
    }
}

class TouchGestureController(
    val viewport: ViewportTransform,
    private val out: InputDispatcher,
    private val slop: Float = 12f,
    private val density: Float = 1f,
    private val naturalScroll: Boolean = true,
    private val onGesture: (Boolean) -> Unit = {},
    private val toggleBar: () -> Unit,
) {
    var onHaptic: () -> Unit = {}
    var mode = TouchMode.TRACKPAD
        set(value) {
            if (field != value) cancelAndRelease()
            field = value
        }
    var sensitivity = TrackpadSensitivity.MEDIUM
    var cursor = Point(.5f, .5f)
        set(value) { field = viewport.applyTrackpadDelta(value.x, value.y, 0f, 0f, 1f) }
    var gesture = Gesture.IDLE
        private set
    private var anchors = emptyMap<Int, Point>()
    private var last = emptyMap<Int, Point>()
    private var primary = 0
    private var startMs = 0L
    private var lastMoveMs = 0L
    private var maxPointers = 0
    private var wheelX = 0f
    private var wheelY = 0f
    private var previousTap: Pair<Long, Point>? = null
    private val pinchSlop = max(slop * 1.6f, 20f * density)
    private val scrollStepPx = max(slop * 3f, 36f * density)

    private fun click(button: FfiMouseButton) {
        out.button(button, true, cursor)
        out.button(button, false, cursor)
    }

    private fun locate(point: Point) {
        cursor = viewport.directTouchToNormalized(point.x, point.y)
        out.move(cursor)
    }

    fun pointerDown(pointers: List<TouchPointer>, timeMs: Long) {
        if (pointers.isEmpty()) return
        last = pointers.associate { it.id to it.point }
        lastMoveMs = timeMs
        if (gesture == Gesture.IDLE) {
            primary = pointers.first().id
            anchors = last
            startMs = timeMs
            maxPointers = 0
            wheelX = 0f
            wheelY = 0f
            onGesture(true)
            gesture = Gesture.PENDING_TAP
            val prior = previousTap
            previousTap = null
            if (pointers.size == 1 && mode == TouchMode.TRACKPAD && prior != null &&
                timeMs - prior.first in 0..300 && (pointers.first().point - prior.second).length() <= slop * 2.5f) {
                gesture = Gesture.DRAG
                out.button(FfiMouseButton.LEFT, true, cursor)
            }
        }
        maxPointers = max(maxPointers, last.size)
        if (gesture == Gesture.PENDING_TAP) anchors = last
    }

    fun pointerMove(pointers: List<TouchPointer>, timeMs: Long) {
        if (gesture == Gesture.IDLE || gesture == Gesture.CONSUMED) return
        val current = pointers.associate { it.id to it.point }
        if (current.keys != last.keys) return
        when {
            gesture == Gesture.DRAG || gesture == Gesture.MOVE || maxPointers == 1 -> {
                val point = current[primary] ?: return
                val anchor = anchors.getValue(primary)
                if (gesture == Gesture.PENDING_TAP && (point - anchor).length() < slop) return
                if (mode == TouchMode.DIRECT_TOUCH) {
                    if (gesture != Gesture.DRAG) {
                        locate(anchor)
                        out.button(FfiMouseButton.LEFT, true, cursor)
                        gesture = Gesture.DRAG
                    }
                    locate(point)
                } else {
                    if (gesture != Gesture.DRAG) gesture = Gesture.MOVE
                    val delta = point - last.getValue(primary)
                    val dt = (timeMs - lastMoveMs).coerceIn(4L, 100L)
                    val gain = TrackpadAcceleration.gain(delta.length() * 1000f / dt / density, sensitivity)
                    cursor = viewport.applyTrackpadDelta(cursor.x, cursor.y, delta.x, delta.y, gain)
                    viewport.ensureVisible(cursor)
                    out.move(cursor)
                }
            }
            current.size == 2 && maxPointers == 2 -> if (!twoFinger(current)) return
            gesture == Gesture.PENDING_TAP && current.any { (id, p) ->
                (p - anchors.getValue(id)).length() >= slop
            } -> gesture = Gesture.CONSUMED
            else -> return
        }
        last = current
        lastMoveMs = timeMs
    }

    private fun midpoint(a: Point, b: Point) = Point((a.x + b.x) / 2f, (a.y + b.y) / 2f)

    private fun twoFinger(current: Map<Int, Point>): Boolean {
        val (a, b) = current.keys.toList()
        fun span(p: Map<Int, Point>) = (p.getValue(a) - p.getValue(b)).length().coerceAtLeast(1f)
        fun mid(p: Map<Int, Point>) = midpoint(p.getValue(a), p.getValue(b))
        val center = mid(current)
        if (gesture == Gesture.PENDING_TAP) {
            val spanDelta = abs(span(current) - span(anchors))
            val midDelta = (center - mid(anchors)).length()
            if (spanDelta >= pinchSlop && spanDelta > midDelta * .65f) {
                gesture = Gesture.PINCH
            } else if (midDelta >= slop) {
                gesture = Gesture.SCROLL
                if (mode == TouchMode.DIRECT_TOUCH) locate(center)
            } else return false
        }
        if (gesture == Gesture.PINCH) {
            viewport.zoom(span(current) / span(last), mid(last), center)
        } else {
            val delta = center - mid(last)
            val step = if (naturalScroll) scrollStepPx else -scrollStepPx
            // The host scrolls right for +dx and up for +dy.
            wheelX -= delta.x / step
            wheelY += delta.y / step
            val dx = wheelX.toInt()
            val dy = wheelY.toInt()
            wheelX -= dx
            wheelY -= dy
            if (dx != 0 || dy != 0) out.wheel(dx, dy)
        }
        return true
    }

    fun pointerUp(remaining: List<TouchPointer>, timeMs: Long) {
        last = remaining.associate { it.id to it.point }
        lastMoveMs = timeMs
        if (primary !in last && (gesture == Gesture.DRAG || gesture == Gesture.MOVE)) {
            if (gesture == Gesture.DRAG) out.button(FfiMouseButton.LEFT, false, cursor)
            gesture = Gesture.CONSUMED
        }
    }

    fun allUp(timeMs: Long) {
        longPress(timeMs)
        when (gesture) {
            Gesture.DRAG -> out.button(FfiMouseButton.LEFT, false, cursor)
            Gesture.PENDING_TAP -> when (maxPointers) {
                1 -> {
                    val point = anchors.getValue(primary)
                    if (mode == TouchMode.DIRECT_TOUCH) locate(point) else previousTap = timeMs to point
                    click(FfiMouseButton.LEFT)
                }
                2 -> {
                    if (mode == TouchMode.DIRECT_TOUCH && anchors.size >= 2) {
                        val (a, b) = anchors.values.take(2)
                        locate(midpoint(a, b))
                    }
                    click(FfiMouseButton.RIGHT)
                }
                3 -> toggleBar()
            }
            else -> Unit
        }
        finish()
    }

    fun longPress(timeMs: Long) {
        if (gesture != Gesture.PENDING_TAP || maxPointers != 1 || timeMs - startMs < 450L) return
        if (mode == TouchMode.DIRECT_TOUCH) locate(anchors.getValue(primary))
        click(FfiMouseButton.RIGHT)
        gesture = Gesture.CONSUMED
        onHaptic()
    }

    private fun finish() {
        if (gesture != Gesture.IDLE) onGesture(false)
        gesture = Gesture.IDLE
        anchors = emptyMap()
        last = emptyMap()
    }

    fun cancelAndRelease() {
        if (gesture == Gesture.DRAG) out.button(FfiMouseButton.LEFT, false, cursor)
        previousTap = null
        finish()
        out.releaseAllInputs()
    }
}
