package com.localdesk.android

import com.localdesk.android.input.*
import org.junit.Test
import org.junit.Assert.*
import uniffi.localdesk_ffi.FfiCursorSnapshot

class CursorReconcilerTest {
    private fun cursor(x: Float? = .2f, y: Float? = .3f) = FfiCursorSnapshot(true, true, x, y, null, 1uL)
    @Test fun localMoveIsImmediate() {
        val r = CursorReconciler()
        r.onLocalMove(Point(.1f, .2f), 10)
        assertEquals(Point(.1f, .2f), r.localPos)
    }

    @Test fun activeGestureBlocksRemote() {
        val r = CursorReconciler()
        r.onLocalMove(Point(.1f, .2f), 10)
        r.onLocalGestureActive(true, 20)
        r.onRemoteCursor(cursor(.8f, .9f), 1000)
        assertEquals(Point(.1f, .2f), r.localPos)
    }

    @Test fun recentLocalInputBlocksRemoteFor250ms() {
        val r = CursorReconciler()
        r.onLocalMove(Point(.1f, .2f), 100)
        r.onRemoteCursor(cursor(.8f, .9f), 349)
        assertEquals(Point(.1f, .2f), r.localPos)
    }

    @Test fun idleRemoteSynchronizes() {
        val r = CursorReconciler()
        r.onLocalMove(Point(.1f, .2f), 100)
        r.onRemoteCursor(cursor(.8f, .9f), 350)
        assertEquals(Point(.8f, .9f), r.localPos)
    }

    @Test fun remoteShapeIsRetainedDuringGesture() {
        val r = CursorReconciler()
        r.onLocalGestureActive(true, 1)
        val c = cursor()
        r.onRemoteCursor(c, 2)
        assertSame(c, r.remoteCursor)
    }

    @Test fun nullRemotePositionDoesNotSynchronize() {
        val r = CursorReconciler()
        r.onLocalMove(Point(.1f, .2f), 1)
        r.onRemoteCursor(cursor(null, null), 500)
        assertEquals(Point(.1f, .2f), r.localPos)
    }

    @Test fun syncCallbackFiresAfterIdle() {
        var seen: Point? = null
        val r = CursorReconciler { seen = it }
        r.onRemoteCursor(cursor(.8f, .9f), 500)
        assertEquals(Point(.8f, .9f), seen)
    }

    @Test fun placementUsesOneScaleForHotspot() {
        val p = computeCursorPlacement(Point(20f, 30f), 10, 20, 2, 4, .4f, .5f, 22f)
        assertEquals(22f, p.height, .001f)
        assertEquals(11f, p.width, .001f)
        assertEquals(17.8f, p.left, .001f)
        assertEquals(25.6f, p.top, .001f)
    }

    @Test fun placementKeepsFiniteValues() {
        val p = computeCursorPlacement(Point(1f, 2f), 1, 1, 0, 0, 0f, 0f, 22f)
        assertTrue(p.width.isFinite() && p.height.isFinite())
    }

    @Test fun motionSendsImmediatelyWhenIdle() {
        val sent = mutableListOf<Point>()
        val c = MotionCoalescer(6) { sent += it }
        c.offer(Point(1f, 2f), 10)
        assertEquals(1, sent.size)
    }

    @Test fun motionCoalescesWithinWindow() {
        val sent = mutableListOf<Point>()
        val c = MotionCoalescer(6) { sent += it }
        c.offer(Point(1f, 2f), 10)
        c.offer(Point(3f, 4f), 12)
        c.flush(16)
        assertEquals(listOf(Point(1f, 2f), Point(3f, 4f)), sent)
    }

    @Test fun motionBarrierFlushesLastPoint() {
        val sent = mutableListOf<Point>()
        val c = MotionCoalescer(6) { sent += it }
        c.offer(Point(1f, 2f), 10)
        c.offer(Point(3f, 4f), 11)
        c.barrier(11)
        assertEquals(Point(3f, 4f), sent.last())
    }

    @Test fun invalidCoordinatesCannotReplacePosition() {
        val r = CursorReconciler()
        r.onLocalMove(Point(.1f, .2f), 1)
        for (x in listOf(Float.NaN, Float.POSITIVE_INFINITY, -1f, 1.1f)) {
            r.onRemoteCursor(cursor(x), 500)
            assertEquals(Point(.1f, .2f), r.localPos)
        }
    }

    private fun invalidScale(x: Float, y: Float) {
        val placement = computeCursorPlacement(Point(1f, 2f), 10, 10, 0, 0, x, y, 22f)
        assertEquals(CursorPlacement(0f, 0f, 0f, 0f), placement)
    }
    @Test fun zeroScale() = invalidScale(0f, 1f)
    @Test fun nonFiniteScale() = invalidScale(1f, Float.NaN)
    @Test fun infiniteScale() = invalidScale(Float.POSITIVE_INFINITY, 1f)
}
