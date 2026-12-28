package com.localdesk.android

import android.view.*
import com.localdesk.android.input.Point
import com.localdesk.android.input.TouchGestureController

class AndroidTouchAdapter(
    private val touch: TouchGestureController,
    private val changed: () -> Unit,
) : View.OnTouchListener {
    private val hold = Runnable { touch.longPress() }

    override fun onTouch(view: View, event: MotionEvent): Boolean {
        val points = List(event.pointerCount) { Point(event.getX(it), event.getY(it)) }
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> {
                view.removeCallbacks(hold)
                touch.down(points, event.eventTime)
                if (points.size == 1) view.postDelayed(hold, ViewConfiguration.getLongPressTimeout().toLong())
            }
            MotionEvent.ACTION_MOVE -> {
                touch.move(points)
                changed()
            }
            MotionEvent.ACTION_UP -> {
                view.removeCallbacks(hold)
                touch.move(points)
                touch.up(event.eventTime)
                view.performClick()
            }
            MotionEvent.ACTION_CANCEL -> {
                view.removeCallbacks(hold)
                touch.cancelAndRelease()
            }
        }
        return true
    }
}
