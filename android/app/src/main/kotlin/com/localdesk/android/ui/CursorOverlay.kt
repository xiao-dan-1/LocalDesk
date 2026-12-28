package com.localdesk.android.ui

import android.graphics.Bitmap
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.unit.*
import com.localdesk.android.input.*
import uniffi.localdesk_ffi.FfiCursorSnapshot
import kotlin.math.roundToInt

@Composable
fun CursorOverlay(cursor: FfiCursorSnapshot, point: Point, scaleX: Float, scaleY: Float) {
    if (!cursor.visible || !cursor.active) return
    val shape = cursor.shape ?: return
    val w = shape.width.toInt()
    val h = shape.height.toInt()
    if (w !in 1..1024 || h !in 1..1024 || shape.rgba.size != w * h * 4) return
    val image = remember(cursor.shapeVersion, shape.shapeHash) {
        val pixels = IntArray(w * h) { i ->
            fun channel(offset: Int) = shape.rgba[4 * i + offset].toInt() and 255
            (channel(3) shl 24) or (channel(0) shl 16) or (channel(1) shl 8) or channel(2)
        }
        Bitmap.createBitmap(pixels, w, h, Bitmap.Config.ARGB_8888).asImageBitmap()
    }
    Canvas(Modifier.fillMaxSize()) {
        drawImage(image,
            dstOffset = IntOffset((point.x - shape.hotspotX * scaleX).roundToInt(),
                (point.y - shape.hotspotY * scaleY).roundToInt()),
            dstSize = IntSize((w * scaleX).roundToInt().coerceAtLeast(1), (h * scaleY).roundToInt().coerceAtLeast(1)))
    }
}
