package com.localdesk.android

import android.os.SystemClock
import android.view.*
import com.localdesk.android.input.*

class AndroidTouchAdapter(
    private val touch: TouchGestureController,
    private val changed: () -> Unit,
) : View.OnTouchListener {
    private val hold = Runnable { touch.longPress(SystemClock.uptimeMillis()) }

    override fun onTouch(view: View, event: MotionEvent): Boolean {
        val pointers = List(event.pointerCount) { i ->
            TouchPointer(event.getPointerId(i), Point(event.getX(i), event.getY(i)))
        }
        if (event.actionMasked != MotionEvent.ACTION_MOVE) view.removeCallbacks(hold)
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> {
                touch.onHaptic = { view.performHapticFeedback(HapticFeedbackConstants.LONG_PRESS) }
                touch.pointerDown(pointers, event.eventTime)
                if (pointers.size == 1) view.postDelayed(hold, 450L)
            }
            MotionEvent.ACTION_MOVE -> {
                touch.pointerMove(pointers, event.eventTime)
                changed()
            }
            MotionEvent.ACTION_POINTER_UP -> {
                val lifted = event.getPointerId(event.actionIndex)
                touch.pointerUp(pointers.filterNot { it.id == lifted }, event.eventTime)
            }
            MotionEvent.ACTION_UP -> {
                touch.allUp(event.eventTime)
                view.performClick()
            }
            MotionEvent.ACTION_CANCEL -> touch.cancelAndRelease()
        }
        return true
    }
}
