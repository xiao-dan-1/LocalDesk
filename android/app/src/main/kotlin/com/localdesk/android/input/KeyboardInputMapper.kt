package com.localdesk.android.input

import android.view.KeyEvent.*
import uniffi.localdesk_ffi.webCodeToHidScancode

class KeyboardInputMapper(
    private val dispatcher: InputDispatcher,
    private val lookup: (String) -> UInt? = ::webCodeToHidScancode,
) {
    private val latched = linkedSetOf<String>()
    private val pressed = mutableMapOf<String, List<UInt>>()
    val sticky get() = latched.toSet()

    fun toggle(code: String) {
        require(code in modifiers)
        if (!latched.add(code)) latched.remove(code)
    }

    fun hardware(keyCode: Int, down: Boolean): Boolean {
        val code = webCode(keyCode) ?: return false
        if (down && code !in pressed) {
            val keys = if (code in modifiers) listOf(code) else latched + code
            val ids = keys.map { lookup(it) ?: return false }
            pressed[code] = ids
            ids.forEach { dispatcher.key(it, true) }
        } else if (!down) {
            pressed.remove(code)?.asReversed()?.forEach { dispatcher.key(it, false) }
            if (code !in modifiers) latched.clear()
        }
        return true
    }

    fun tap(code: String, vararg extra: String) {
        val ids = (latched + extra + code).map { lookup(it) ?: return }
        ids.forEach { dispatcher.key(it, true) }
        ids.asReversed().forEach { dispatcher.key(it, false) }
        latched.clear()
    }

    /** True when the user should be offered Paste. */
    fun commit(text: String): Boolean {
        val mapped = text.map { c ->
            ascii[c] ?: run {
                latched.clear()
                dispatcher.clipboard(text)
                return true
            }
        }
        for ((code, shift) in mapped) {
            if (shift) tap(code, "ShiftLeft") else tap(code)
        }
        return false
    }

    fun onBackground() {
        latched.clear()
        pressed.clear()
        dispatcher.releaseAllInputs()
    }

    companion object {
        val modifiers = setOf("ControlLeft", "AltLeft", "ShiftLeft", "MetaLeft", "ControlRight", "AltRight", "ShiftRight", "MetaRight")
        private val ascii = buildMap {
            fun pair(code: String, plain: Char, shifted: Char) {
                put(plain, code to false)
                put(shifted, code to true)
            }
            for (c in 'A'..'Z') pair("Key$c", c.lowercaseChar(), c)
            for (i in 0..9) pair("Digit$i", '0' + i, ")!@#$%^&*("[i])
            val codes = "Minus Equal BracketLeft BracketRight Backslash Semicolon Quote Backquote Comma Period Slash".split(" ")
            codes.forEachIndexed { i, code -> pair(code, "-=[]\\;'`,./"[i], "_+{}|:\"~<>?"[i]) }
            put(' ', "Space" to false)
            put('\t', "Tab" to false)
            put('\n', "Enter" to false)
            put('\r', "Enter" to false)
            put('\b', "Backspace" to false)
        }

        fun webCode(key: Int): String? = when (key) {
            in KEYCODE_A..KEYCODE_Z -> "Key${'A' + (key - KEYCODE_A)}"
            in KEYCODE_0..KEYCODE_9 -> "Digit${key - KEYCODE_0}"
            in KEYCODE_F1..KEYCODE_F12 -> "F${key - KEYCODE_F1 + 1}"
            in KEYCODE_NUMPAD_0..KEYCODE_NUMPAD_9 -> "Numpad${key - KEYCODE_NUMPAD_0}"
            else -> special[key]
        }

        private val special = mapOf(
            KEYCODE_ESCAPE to "Escape", KEYCODE_TAB to "Tab", KEYCODE_DEL to "Backspace",
            KEYCODE_FORWARD_DEL to "Delete", KEYCODE_SPACE to "Space", KEYCODE_ENTER to "Enter",
            KEYCODE_CTRL_LEFT to "ControlLeft", KEYCODE_ALT_LEFT to "AltLeft",
            KEYCODE_META_LEFT to "MetaLeft", KEYCODE_SHIFT_LEFT to "ShiftLeft",
            KEYCODE_CTRL_RIGHT to "ControlRight", KEYCODE_ALT_RIGHT to "AltRight",
            KEYCODE_META_RIGHT to "MetaRight", KEYCODE_SHIFT_RIGHT to "ShiftRight",
            KEYCODE_DPAD_UP to "ArrowUp", KEYCODE_DPAD_DOWN to "ArrowDown",
            KEYCODE_DPAD_LEFT to "ArrowLeft", KEYCODE_DPAD_RIGHT to "ArrowRight",
            KEYCODE_MOVE_HOME to "Home", KEYCODE_MOVE_END to "End", KEYCODE_INSERT to "Insert",
            KEYCODE_PAGE_UP to "PageUp", KEYCODE_PAGE_DOWN to "PageDown", KEYCODE_CAPS_LOCK to "CapsLock",
            KEYCODE_MINUS to "Minus", KEYCODE_EQUALS to "Equal", KEYCODE_GRAVE to "Backquote",
            KEYCODE_LEFT_BRACKET to "BracketLeft", KEYCODE_RIGHT_BRACKET to "BracketRight",
            KEYCODE_BACKSLASH to "Backslash", KEYCODE_SEMICOLON to "Semicolon", KEYCODE_APOSTROPHE to "Quote",
            KEYCODE_COMMA to "Comma", KEYCODE_PERIOD to "Period", KEYCODE_SLASH to "Slash",
            KEYCODE_NUMPAD_ENTER to "NumpadEnter", KEYCODE_NUMPAD_ADD to "NumpadAdd",
            KEYCODE_NUMPAD_SUBTRACT to "NumpadSubtract", KEYCODE_NUMPAD_MULTIPLY to "NumpadMultiply",
            KEYCODE_NUMPAD_DIVIDE to "NumpadDivide", KEYCODE_NUMPAD_DOT to "NumpadDecimal",
        )
    }
}
