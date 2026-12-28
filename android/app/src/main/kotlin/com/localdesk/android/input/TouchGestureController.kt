package com.localdesk.android.input

import kotlin.math.abs
import uniffi.localdesk_ffi.FfiMouseButton

interface InputDispatcher {
    fun move(point: Point)
    fun button(button: FfiMouseButton, down: Boolean, point: Point)
    fun wheel(dy: Int)
    fun key(hid: UInt, down: Boolean)
    fun clipboard(text: String)
    fun releaseAllInputs()
}

enum class TouchMode { TRACKPAD, DIRECT_TOUCH }

class TouchGestureController(
    val viewport: ViewportTransform,
    private val out: InputDispatcher,
    private val slop: Float = 12f,
    private val toggleBar: () -> Unit,
) {
    var mode = TouchMode.TRACKPAD
        set(value) {
            if (field != value) cancelAndRelease(out)
            field = value
        }
    var cursor = Point(.5f, .5f)
    private enum class Gesture { IDLE, TAP, MOVE, DRAG, PINCH, SCROLL, CONSUMED }
    private var gesture = Gesture.IDLE
    private var first = emptyList<Point>()
    private var last = emptyList<Point>()
    private var start = 0L
    private var previousTap: Pair<Long, Point>? = null
    private var wheelRest = 0f

    private fun click(button: FfiMouseButton) {
        out.button(button, true, cursor)
        out.button(button, false, cursor)
    }

    private fun locate(p: Point) {
        cursor = viewport.directTouchToNormalized(p.x, p.y)
        out.move(cursor)
    }

    // Each pointer addition promotes the entire gesture. Ignore partial lifts.
    fun down(points: List<Point>, time: Long) {
        if (gesture == Gesture.DRAG) out.button(FfiMouseButton.LEFT, false, cursor)
        start = time
        first = points
        last = points
        wheelRest = 0f
        gesture = Gesture.TAP
        val prior = previousTap
        previousTap = null
        if (points.size == 1 && mode == TouchMode.TRACKPAD && prior != null &&
            time - prior.first in 0..300 && (points[0] - prior.second).length() <= slop * 2) {
            gesture = Gesture.DRAG
            out.button(FfiMouseButton.LEFT, true, cursor)
        }
    }

    fun move(points: List<Point>) {
        if (points.size != first.size || gesture == Gesture.IDLE || gesture == Gesture.CONSUMED) return
        val distance = points.indices.maxOf { (points[it] - first[it]).length() }
        if (gesture == Gesture.TAP && distance < slop) return
        when (points.size) {
            1 -> {
                if (mode == TouchMode.DIRECT_TOUCH) {
                    if (gesture != Gesture.DRAG) {
                        locate(first[0])
                        out.button(FfiMouseButton.LEFT, true, cursor)
                        gesture = Gesture.DRAG
                    }
                    locate(points[0])
                } else {
                    if (gesture == Gesture.TAP) gesture = Gesture.MOVE
                    val delta = points[0] - last[0]
                    cursor = viewport.applyTrackpadDelta(cursor.x, cursor.y, delta.x, delta.y, 1.25f)
                    out.move(cursor)
                }
            }
            2 -> {
                fun span(p: List<Point>) = (p[1] - p[0]).length().coerceAtLeast(1f)
                fun mid(p: List<Point>) = Point((p[0].x + p[1].x) / 2, (p[0].y + p[1].y) / 2)
                if (gesture == Gesture.PINCH || abs(span(points) - span(first)) >= slop) {
                    gesture = Gesture.PINCH
                    viewport.zoom(span(points) / span(last), mid(last), mid(points))
                } else if ((points[0].y - last[0].y) * (points[1].y - last[1].y) > 0) {
                    gesture = Gesture.SCROLL
                    wheelRest += (mid(last).y - mid(points).y) / slop
                    val steps = wheelRest.toInt()
                    wheelRest -= steps
                    if (steps != 0) out.wheel(steps)
                } else return
            }
            else -> gesture = Gesture.CONSUMED
        }
        last = points
    }

    fun longPress() {
        if (gesture == Gesture.TAP && first.size == 1 && mode == TouchMode.DIRECT_TOUCH) {
            locate(first[0])
            click(FfiMouseButton.RIGHT)
            gesture = Gesture.CONSUMED
        }
    }

    fun up(time: Long) {
        if (gesture == Gesture.DRAG) out.button(FfiMouseButton.LEFT, false, cursor)
        if (gesture == Gesture.TAP) {
            if (time - start >= 500) longPress()
            else when (first.size) {
                1 -> {
                    if (mode == TouchMode.DIRECT_TOUCH) locate(first[0])
                    else previousTap = time to first[0]
                    click(FfiMouseButton.LEFT)
                }
                2 -> click(FfiMouseButton.RIGHT)
                3 -> toggleBar()
            }
        }
        gesture = Gesture.IDLE
    }

    fun cancelAndRelease(dispatcher: InputDispatcher = out) {
        if (gesture == Gesture.DRAG) dispatcher.button(FfiMouseButton.LEFT, false, cursor)
        gesture = Gesture.IDLE
        previousTap = null
        dispatcher.releaseAllInputs()
    }
}
