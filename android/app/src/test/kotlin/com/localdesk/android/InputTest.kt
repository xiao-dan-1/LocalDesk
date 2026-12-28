package com.localdesk.android

import android.view.KeyEvent
import com.localdesk.android.input.*
import org.junit.*
import org.junit.Assert.*
import uniffi.localdesk_ffi.*

class InputTest : InputDispatcher {
    private val view = ViewportTransform(100, 100, 200, 100)
    private val p = Point(20f, 40f)
    private val q = Point(80f, 40f)
    private val actions = mutableListOf<String>()
    private val positions = mutableListOf<Point>()
    private val keys = mutableListOf<Pair<UInt, Boolean>>()
    private val touch = TouchGestureController(view, this, 10f) { actions += "bar" }
    private val keyboard = KeyboardInputMapper(this)
    override fun move(point: Point) {
        actions += "move"
        positions += point
    }
    override fun button(button: FfiMouseButton, down: Boolean, point: Point) {
        actions += "$button $down"
        positions += point
    }
    override fun wheel(dx: Int, dy: Int) { actions += "wheel $dx,$dy" }
    override fun key(hid: UInt, down: Boolean) { keys += hid to down }
    override fun clipboard(text: String) { actions += text }
    override fun releaseAllInputs() { actions += "release" }

    private fun downPointers(points: List<Point>, time: Long) =
        touch.pointerDown(points.mapIndexed { i, point -> TouchPointer(i, point) }, time)
    private fun movePointers(points: List<Point>) =
        touch.pointerMove(points.mapIndexed { i, point -> TouchPointer(i, point) }, 120)

    @Test fun fitZoomAndPan() {
        assertEquals(25f, view.top)
        assertEquals(Point(.2f, .3f), view.directTouchToNormalized(p.x, p.y))
        view.zoom(10f, p, q)
        assertEquals(4f, view.scale)
        assertTrue(view.left <= 0 && view.top <= 0)
        assertEquals(Point(.5f, .5f), view.project(Point(.5f, .5f)).let { view.directTouchToNormalized(it.x, it.y) })
        view.zoom(.1f, q, p)
        assertEquals(1f, view.scale)
        assertEquals(25f, view.top)
    }

    @Test fun finiteAndClamped() {
        assertEquals(Point(0f, .99f), view.directTouchToNormalized(Float.NaN, 999f))
        assertEquals(Point(.995f, 0f), view.applyTrackpadDelta(.5f, .5f, 400f, -300f, 1f))
        val zero = ViewportTransform(0, 0, 0, 0)
        zero.zoom(Float.NaN, Point(Float.NaN, 1f), p)
        assertTrue(zero.left.isFinite() && zero.top.isFinite())
    }

    @Test fun trackpadMotionAndTap() {
        downPointers(listOf(p), 0)
        movePointers(listOf(q))
        touch.allUp(70)
        assertEquals(.995f, touch.cursor.x)
        downPointers(listOf(q), 100)
        touch.allUp(160)
        assertEquals(listOf("move", "LEFT true", "LEFT false"), actions)
    }

    @Test fun cancelDrag() {
        downPointers(listOf(p), 0)
        touch.allUp(50)
        downPointers(listOf(p), 100)
        movePointers(listOf(q))
        touch.cancelAndRelease()
        touch.allUp(300)
        assertEquals(listOf("LEFT true", "move", "LEFT false", "release"), actions.takeLast(4))
    }

    @Test fun directTapAndHold() {
        touch.mode = TouchMode.DIRECT_TOUCH
        downPointers(listOf(p), 0)
        touch.allUp(40)
        assertEquals(Point(.2f, .3f), touch.cursor)
        assertEquals(listOf("LEFT true", "LEFT false"), actions.takeLast(2))
        downPointers(listOf(q), 100)
        touch.allUp(800)
        assertEquals(listOf("RIGHT true", "RIGHT false"), actions.takeLast(2))
    }

    @Test fun directDragReleases() {
        touch.mode = TouchMode.DIRECT_TOUCH
        downPointers(listOf(p), 0)
        movePointers(listOf(q))
        touch.allUp(300)
        assertEquals(listOf("move", "LEFT true", "move", "LEFT false"), actions.takeLast(4))
    }

    @Test fun multiTap() {
        downPointers(listOf(p, q), 0)
        touch.allUp(40)
        downPointers(listOf(p, q, Point(50f, 20f)), 80)
        touch.allUp(120)
        assertEquals(listOf("RIGHT true", "RIGHT false", "bar"), actions)
    }

    private fun twoFingerTap(mode: TouchMode, initial: Point) {
        touch.mode = mode
        touch.cursor = initial
        actions.clear()
        val first = TouchPointer(7, Point(10f, 30f))
        val second = TouchPointer(3, Point(50f, 60f))
        touch.pointerDown(listOf(first), 0)
        touch.pointerDown(listOf(second, first), 10)
        touch.pointerUp(listOf(second.copy(point = Point(51f, 61f))), 30)
        assertTrue(actions.isEmpty())
        touch.allUp(40)
    }

    @Test fun directTwoFingerTapLocatesAnchorMidpointBeforeRightClick() {
        twoFingerTap(TouchMode.DIRECT_TOUCH, Point(.8f, .9f))
        // Midpoint (30, 45) in the fitted 100 by 50 desktop with a 25 px top inset.
        val midpoint = Point(.3f, .4f)
        assertEquals(listOf("move", "RIGHT true", "RIGHT false"), actions)
        assertEquals(listOf(midpoint, midpoint, midpoint), positions)
        assertEquals(midpoint, touch.cursor)
    }

    @Test fun trackpadTwoFingerTapRightClicksWithoutMoving() {
        val initial = Point(.8f, .9f)
        twoFingerTap(TouchMode.TRACKPAD, initial)
        assertEquals(listOf("RIGHT true", "RIGHT false"), actions)
        assertEquals(listOf(initial, initial), positions)
        assertEquals(initial, touch.cursor)
    }

    private fun scrollFourDirections(natural: Boolean) {
        val controller = TouchGestureController(view, this, slop = 10f, naturalScroll = natural) {}
        fun fingers(x: Float, y: Float) = listOf(
            TouchPointer(7, Point(40f + x, 50f + y)),
            TouchPointer(3, Point(60f + x, 50f + y)),
        )
        controller.pointerDown(fingers(0f, 0f), 0)
        // Up, down, left, right. Two 18 px samples per 36 px wheel step.
        controller.pointerMove(fingers(0f, -18f), 10)
        assertTrue(actions.isEmpty())
        controller.pointerMove(fingers(0f, -36f), 20)
        controller.pointerMove(fingers(0f, -18f), 30)
        controller.pointerMove(fingers(0f, 0f), 40)
        controller.pointerMove(fingers(-18f, 0f), 50)
        assertEquals(2, actions.size)
        controller.pointerMove(fingers(-36f, 0f), 60)
        controller.pointerMove(fingers(-18f, 0f), 70)
        controller.pointerMove(fingers(0f, 0f), 80)
        controller.allUp(90)
    }

    @Test fun naturalScrollFourDirections() {
        scrollFourDirections(natural = true)
        assertEquals(listOf("wheel 0,-1", "wheel 0,1", "wheel 1,0", "wheel -1,0"), actions)
    }

    @Test fun classicScrollFourDirections() {
        scrollFourDirections(natural = false)
        assertEquals(listOf("wheel 0,1", "wheel 0,-1", "wheel -1,0", "wheel 1,0"), actions)
    }

    @Test fun wheelDirection() {
        for (mode in TouchMode.entries) {
            touch.mode = mode
            downPointers(listOf(p, q), 0)
            movePointers(listOf(p.copy(y = -32f), q.copy(y = -32f)))
            movePointers(listOf(p, q))
            touch.allUp(90)
            assertEquals(listOf("wheel 0,-2", "wheel 0,2"), actions.takeLast(2))
        }
    }

    @Test fun pinchWithoutWheelLeak() {
        for (mode in TouchMode.entries) {
            touch.mode = mode
            downPointers(listOf(p, q), 0)
            movePointers(listOf(Point(0f, 10f), Point(100f, 10f)))
            movePointers(listOf(Point(0f, 80f), Point(100f, 80f)))
            touch.allUp(200)
            assertTrue(view.scale > 1)
            assertFalse(actions.any { it.startsWith("wheel") })
        }
    }

    @Test fun jnaHardwareMapping() {
        val mapped = (0..300).mapNotNull { key ->
            val web = KeyboardInputMapper.webCode(key) ?: return@mapNotNull null
            val hid = checkNotNull(webCodeToHidScancode(web)) { web }
            assertTrue(keyboard.hardware(key, true))
            assertTrue(keyboard.hardware(key, false))
            assertEquals(listOf(hid to true, hid to false), keys.takeLast(2))
            web
        }
        assertTrue(mapped.distinct().size >= 95)
        assertFalse(keyboard.hardware(-1, true))
    }

    @Test fun stickyAndBackground() {
        keyboard.toggle("ControlLeft")
        keyboard.hardware(KeyEvent.KEYCODE_C, true)
        keyboard.hardware(KeyEvent.KEYCODE_C, false)
        val ctrl = webCodeToHidScancode("ControlLeft")!!
        val c = webCodeToHidScancode("KeyC")!!
        assertEquals(listOf(ctrl to true, c to true, c to false, ctrl to false), keys)
        assertTrue(keyboard.sticky.isEmpty())
        keyboard.toggle("MetaLeft")
        keyboard.onBackground()
        assertTrue(keyboard.sticky.isEmpty())
        assertEquals("release", actions.last())
    }

    @Test fun asciiAndIme() {
        assertFalse(keyboard.commit("A!"))
        assertEquals(8, keys.size)
        assertEquals(webCodeToHidScancode("ShiftLeft"), keys.first().first)
        assertFalse(keyboard.commit((32..126).map { it.toChar() }.joinToString("")))
        val before = keys.size
        assertTrue(keyboard.commit("A中文"))
        assertEquals(before, keys.size)
        assertEquals(listOf("A中文"), actions)
    }

    @Test fun scrollRemainsLockedWhenSpanChangesAndIdsReorder() {
        downPointers(listOf(p, q), 0)
        movePointers(listOf(p.copy(y = 4f), q.copy(y = 4f)))
        touch.pointerMove(listOf(TouchPointer(1, Point(155f, -32f)), TouchPointer(0, Point(17f, -32f))), 140)
        assertEquals(Gesture.SCROLL, touch.gesture)
        assertEquals(1f, view.scale)
        assertEquals(listOf("wheel 0,-1", "wheel -1,-1"), actions)
        touch.pointerUp(listOf(TouchPointer(1, q)), 150)
        touch.pointerDown(listOf(TouchPointer(1, q), TouchPointer(4, p)), 160)
        touch.allUp(180)
        assertEquals(2, actions.size)
    }

    @Test fun partialLiftPreservesTapUntilAllUp() {
        downPointers(listOf(p), 0)
        downPointers(listOf(p, q), 10)
        touch.pointerUp(listOf(TouchPointer(1, q)), 30)
        assertTrue(actions.isEmpty())
        touch.allUp(45)
        assertEquals(listOf("RIGHT true", "RIGHT false"), actions)
    }

    @Test fun recontactCannotRearmMoveOrClick() {
        downPointers(listOf(p), 0)
        movePointers(listOf(q))
        downPointers(listOf(q, p), 130)
        touch.pointerUp(listOf(TouchPointer(1, p)), 140)
        downPointers(listOf(q, p), 150)
        touch.allUp(170)
        assertEquals(listOf("move"), actions)
    }

    @Test fun dragFollowsOriginalIdRelatively() {
        downPointers(listOf(p), 0)
        touch.allUp(30)
        val one = TouchPointer(42, Point(45f, 40f))
        val other = TouchPointer(7, q)
        touch.pointerDown(listOf(one), 330)
        touch.pointerDown(listOf(one, other), 340)
        touch.pointerMove(listOf(other, one.copy(point = Point(46f, 40f))), 360)
        assertEquals(.507f, touch.cursor.x, .00001f)
        touch.pointerUp(listOf(other), 370)
        touch.pointerMove(listOf(other.copy(point = p)), 390)
        touch.allUp(400)
        assertEquals(listOf("LEFT true", "LEFT false", "LEFT true", "move", "LEFT false"), actions)
    }

    @Test fun trackpadHoldExactlyOnce() {
        touch.onHaptic = { actions += "haptic" }
        downPointers(listOf(p), 10)
        touch.longPress(459)
        assertTrue(actions.isEmpty())
        touch.longPress(460)
        touch.allUp(510)
        assertEquals(listOf("RIGHT true", "RIGHT false", "haptic"), actions)
    }

    @Test fun directScrollLocatesBeforeWheel() {
        touch.mode = TouchMode.DIRECT_TOUCH
        actions.clear()
        downPointers(listOf(p, q), 0)
        movePointers(listOf(p.copy(y = 60f), q.copy(y = 60f)))
        assertEquals(listOf("move"), actions)
        assertEquals(Point(.5f, .7f), touch.cursor)
        movePointers(listOf(p.copy(y = 76f), q.copy(y = 76f)))
        assertEquals(listOf("move", "wheel 0,1"), actions)
    }

    @Test fun accelerationAndSensitivity() {
        assertEquals(.7f, TrackpadAcceleration.gain(60f))
        assertEquals(1.2f, TrackpadAcceleration.gain(200f))
        assertEquals(2.4f, TrackpadAcceleration.gain(650f))
        for (sensitivity in TrackpadSensitivity.entries) {
            assertEquals(2.4f * sensitivity.multiplier, TrackpadAcceleration.gain(1000f, sensitivity))
        }
    }

    @Test fun edgePixelAndZoomFollow() {
        val tiny = ViewportTransform(100, 100, 1, 1)
        assertEquals(Point(0f, 0f), tiny.directTouchToNormalized(100f, 100f))
        view.zoom(4f, p, p)
        val edge = view.directTouchToNormalized(900f, 900f)
        assertEquals(Point(.995f, .99f), edge)
        view.ensureVisible(edge)
        val visible = view.project(edge)
        assertTrue(visible.x in 0f..100f && visible.y in 0f..100f)
    }
}
