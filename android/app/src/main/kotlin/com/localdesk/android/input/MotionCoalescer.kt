package com.localdesk.android.input

/** Main thread only. offer returns the delay before the pending sample is due. */
class MotionCoalescer(private val minIntervalMs: Long = 6L, private val send: (Point) -> Unit) {
    private var pending: Point? = null
    private var lastSentMs: Long? = null

    fun offer(point: Point, nowMs: Long): Long {
        pending = point
        val wait = lastSentMs?.let { minIntervalMs - (nowMs - it) } ?: 0L
        if (wait <= 0) flush(nowMs)
        return wait.coerceAtLeast(0)
    }

    fun flush(nowMs: Long) {
        val point = pending ?: return
        pending = null
        lastSentMs = nowMs
        send(point)
    }

    fun barrier(nowMs: Long) = flush(nowMs)
}
