package com.localdesk.android.input

import kotlin.math.*

data class Point(val x: Float, val y: Float) {
    operator fun minus(other: Point) = Point(x - other.x, y - other.y)
    fun length() = hypot(x, y)
}

private fun Float.finite(default: Float = 0f) = if (isFinite()) this else default
private fun unit(value: Float) = value.finite().coerceIn(0f, 1f)

class ViewportTransform(viewW: Int, viewH: Int, videoW: Int, videoH: Int) {
    private val w = viewW.coerceAtLeast(1).toFloat()
    private val h = viewH.coerceAtLeast(1).toFloat()
    private val vw = videoW.coerceAtLeast(1).toFloat()
    private val vh = videoH.coerceAtLeast(1).toFloat()
    private val fit = min(w / vw, h / vh)
    var scale = 1f
        private set
    private var pan = Point(0f, 0f)
    val width get() = vw * fit * scale
    val height get() = vh * fit * scale
    val left get() = (w - width) / 2 + pan.x
    val top get() = (h - height) / 2 + pan.y

    fun zoom(factor: Float, previous: Point, next: Point) {
        val old = scale
        scale = (old * factor.finite(1f)).finite(1f).coerceIn(1f, 4f)
        fun axis(p: Float, from: Float, to: Float, view: Float, video: Float): Float {
            val limit = max(0f, (video - view) / 2)
            return (to - view / 2 - (from - view / 2 - p) * scale / old).finite().coerceIn(-limit, limit)
        }
        pan = Point(axis(pan.x, previous.x, next.x, w, width), axis(pan.y, previous.y, next.y, h, height))
    }

    fun directTouchToNormalized(px: Float, py: Float) = Point(unit((px - left) / width), unit((py - top) / height))
    fun project(point: Point) = Point(left + unit(point.x) * width, top + unit(point.y) * height)
    fun applyTrackpadDelta(cursorX: Float, cursorY: Float, dxPx: Float, dyPx: Float, sensitivity: Float) =
        Point(unit(cursorX + dxPx * sensitivity / width), unit(cursorY + dyPx * sensitivity / height))
}
