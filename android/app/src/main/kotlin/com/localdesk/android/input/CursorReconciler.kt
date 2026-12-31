package com.localdesk.android.input

import uniffi.localdesk_ffi.FfiCursorSnapshot
import kotlin.math.max

data class CursorPlacement(val width: Float, val height: Float, val left: Float, val top: Float)

fun computeCursorPlacement(
    point: Point, shapeW: Int, shapeH: Int, hotspotX: Int, hotspotY: Int,
    scaleX: Float, scaleY: Float, minCursorPx: Float,
): CursorPlacement {
    if (shapeW <= 0 || shapeH <= 0 || !scaleX.isFinite() || !scaleY.isFinite() ||
        scaleX <= 0f || scaleY <= 0f || !point.x.isFinite() || !point.y.isFinite() ||
        !minCursorPx.isFinite()) return CursorPlacement(0f, 0f, 0f, 0f)
    val effectiveScale = max(max(scaleX, scaleY), minCursorPx / max(shapeW, shapeH).toFloat())
    return CursorPlacement(shapeW * effectiveScale, shapeH * effectiveScale,
        point.x - hotspotX * effectiveScale, point.y - hotspotY * effectiveScale)
}

class CursorReconciler(private val syncLocal: (Point) -> Unit = {}) {
    var localPos: Point? = null
        private set
    var lastLocalInputMs = Long.MIN_VALUE
        private set
    var localGestureActive = false
        private set
    var remoteCursor: FfiCursorSnapshot? = null
        private set

    fun onLocalMove(pos: Point, nowMs: Long) {
        localPos = pos
        lastLocalInputMs = nowMs
    }

    fun onLocalGestureActive(active: Boolean, nowMs: Long) {
        localGestureActive = active
        lastLocalInputMs = nowMs
    }

    fun onRemoteCursor(snapshot: FfiCursorSnapshot, nowMs: Long) {
        remoteCursor = snapshot
        val recent = lastLocalInputMs != Long.MIN_VALUE && nowMs - lastLocalInputMs < 250L
        if (localGestureActive || recent) return
        val x = snapshot.x ?: return
        val y = snapshot.y ?: return
        if (x !in 0f..1f || y !in 0f..1f) return
        val point = Point(x, y)
        localPos = point
        syncLocal(point)
    }
}
