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
    private val keys = mutableListOf<Pair<UInt, Boolean>>()
    private val touch = TouchGestureController(view, this, 10f) { actions += "bar" }
    private val keyboard = KeyboardInputMapper(this)
    override fun move(point: Point) { actions += "move" }
    override fun button(button: FfiMouseButton, down: Boolean, point: Point) { actions += "$button $down" }
    override fun wheel(dy: Int) { actions += "wheel $dy" }
    override fun key(hid: UInt, down: Boolean) { keys += hid to down }
    override fun clipboard(text: String) { actions += text }
    override fun releaseAllInputs() { actions += "release" }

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
        assertEquals(Point(0f, 1f), view.directTouchToNormalized(Float.NaN, 999f))
        assertEquals(Point(1f, 0f), view.applyTrackpadDelta(.5f, .5f, 400f, -300f, 1f))
        val zero = ViewportTransform(0, 0, 0, 0)
        zero.zoom(Float.NaN, Point(Float.NaN, 1f), p)
        assertTrue(zero.left.isFinite() && zero.top.isFinite())
    }

    @Test fun trackpadMotionAndTap() {
        touch.down(listOf(p), 0)
        touch.move(listOf(q))
        touch.up(70)
        assertEquals(1f, touch.cursor.x)
        touch.down(listOf(q), 100)
        touch.up(160)
        assertEquals(listOf("move", "LEFT true", "LEFT false"), actions)
    }

    @Test fun cancelDrag() {
        touch.down(listOf(p), 0)
        touch.up(50)
        touch.down(listOf(p), 100)
        touch.move(listOf(q))
        touch.cancelAndRelease()
        touch.up(300)
        assertEquals(listOf("LEFT true", "move", "LEFT false", "release"), actions.takeLast(4))
    }

    @Test fun directTapAndHold() {
        touch.mode = TouchMode.DIRECT_TOUCH
        touch.down(listOf(p), 0)
        touch.up(40)
        assertEquals(Point(.2f, .3f), touch.cursor)
        assertEquals(listOf("LEFT true", "LEFT false"), actions.takeLast(2))
        touch.down(listOf(q), 100)
        touch.up(800)
        assertEquals(listOf("RIGHT true", "RIGHT false"), actions.takeLast(2))
    }

    @Test fun directDragReleases() {
        touch.mode = TouchMode.DIRECT_TOUCH
        touch.down(listOf(p), 0)
        touch.move(listOf(q))
        touch.up(300)
        assertEquals(listOf("move", "LEFT true", "move", "LEFT false"), actions.takeLast(4))
    }

    @Test fun multiTap() {
        touch.down(listOf(p, q), 0)
        touch.up(40)
        touch.down(listOf(p, q, Point(50f, 20f)), 80)
        touch.up(120)
        assertEquals(listOf("RIGHT true", "RIGHT false", "bar"), actions)
    }

    @Test fun wheelDirection() {
        for (mode in TouchMode.entries) {
            touch.mode = mode
            touch.down(listOf(p, q), 0)
            touch.move(listOf(p.copy(y = 20f), q.copy(y = 20f)))
            touch.move(listOf(p, q))
            touch.up(90)
            assertEquals(listOf("wheel 2", "wheel -2"), actions.takeLast(2))
        }
    }

    @Test fun pinchWithoutWheelLeak() {
        for (mode in TouchMode.entries) {
            touch.mode = mode
            touch.down(listOf(p, q), 0)
            touch.move(listOf(Point(0f, 10f), Point(100f, 10f)))
            touch.move(listOf(Point(0f, 80f), Point(100f, 80f)))
            touch.up(200)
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
}
