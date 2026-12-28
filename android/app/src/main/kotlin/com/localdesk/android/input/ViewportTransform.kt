package com.localdesk.android.input

import kotlin.math.*

data class Point(val x: Float, val y: Float) {
    operator fun minus(other: Point) = Point(x - other.x, y - other.y)
    fun length() = hypot(x, y)
}

private fun Float.finite(default: Float = 0f) = if (isFinite()) this else default

class ViewportTransform(viewW: Int, viewH: Int, videoW: Int, videoH: Int) {
    private val w = viewW.coerceAtLeast(1).toFloat()
    private val h = viewH.coerceAtLeast(1).toFloat()
    private val vw = videoW.coerceAtLeast(1).toFloat()
    private val vh = videoH.coerceAtLeast(1).toFloat()
    private val fit = min(w / vw, h / vh)
    private val maxNormX = ((vw - 1f) / vw).coerceIn(0f, 1f)
    private val maxNormY = ((vh - 1f) / vh).coerceIn(0f, 1f)
    var scale = 1f
        private set
    private var pan = Point(0f, 0f)
    val width get() = vw * fit * scale
    val height get() = vh * fit * scale
    val left get() = (w - width) / 2 + pan.x
    val top get() = (h - height) / 2 + pan.y
    private fun clampPan(value: Point): Point {
        val xLimit = max(0f, (width - w) / 2)
        val yLimit = max(0f, (height - h) / 2)
        return Point(value.x.coerceIn(-xLimit, xLimit), value.y.coerceIn(-yLimit, yLimit))
    }
    fun zoom(factor: Float, previous: Point, next: Point) {
        val old = scale
        scale = (old * factor.finite(1f)).finite(1f).coerceIn(1f, 4f)
        fun axis(p: Float, from: Float, to: Float, view: Float, video: Float): Float {
            val limit = max(0f, (video - view) / 2)
            return (to - view / 2 - (from - view / 2 - p) * scale / old).finite().coerceIn(-limit, limit)
        }
        pan = clampPan(Point(axis(pan.x, previous.x, next.x, w, width), axis(pan.y, previous.y, next.y, h, height)))
    }
    fun directTouchToNormalized(px: Float, py: Float) = Point(
        ((px - left) / width).finite().coerceIn(0f, maxNormX),
        ((py - top) / height).finite().coerceIn(0f, maxNormY),
    )
    fun project(point: Point) = Point(
        left + point.x.finite().coerceIn(0f, maxNormX) * width,
        top + point.y.finite().coerceIn(0f, maxNormY) * height,
    )
    fun applyTrackpadDelta(cursorX: Float, cursorY: Float, dxPx: Float, dyPx: Float, sensitivity: Float) = Point(
        (cursorX + dxPx.finite() * sensitivity.finite() / width).finite().coerceIn(0f, maxNormX),
        (cursorY + dyPx.finite() * sensitivity.finite() / height).finite().coerceIn(0f, maxNormY),
    )
    fun ensureVisible(normalized: Point) {
        if (scale <= 1f) return
        val p = project(normalized)
        val margin = min(w, h) * .08f
        val dx = when { p.x < margin -> margin - p.x; p.x > w - margin -> w - margin - p.x; else -> 0f }
        val dy = when { p.y < margin -> margin - p.y; p.y > h - margin -> h - margin - p.y; else -> 0f }
        pan = clampPan(Point(pan.x + dx, pan.y + dy))
    }
}
