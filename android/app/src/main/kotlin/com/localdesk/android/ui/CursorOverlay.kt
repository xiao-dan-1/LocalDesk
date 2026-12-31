package com.localdesk.android.ui

import androidx.compose.foundation.Canvas
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.*
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.unit.*
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.localdesk.android.CursorUiState
import com.localdesk.android.input.*
import kotlinx.coroutines.flow.StateFlow
import kotlin.math.roundToInt

@Composable
fun CursorOverlay(cursor: StateFlow<CursorUiState>, mode: TouchMode, bounds: IntRect, videoW: Int, videoH: Int) {
    val state = cursor.collectAsStateWithLifecycle()
    // Observe local motion only from the draw pass. Shape changes rebuild the bitmap separately.
    val remote by remember(state) { derivedStateOf { state.value.remote } }
    val shape = remote?.takeIf { it.active && it.visible }?.shape?.takeIf {
        it.width in 1u..1024u && it.height in 1u..1024u &&
            it.rgba.size == it.width.toInt() * it.height.toInt() * 4
    }
    if (shape == null && mode != TouchMode.TRACKPAD) return
    val image = remember(remote?.shapeVersion, shape?.shapeHash, shape?.width, shape?.height) {
        shape?.let {
            val w = it.width.toInt()
            val h = it.height.toInt()
            val pixels = IntArray(w * h) { i ->
                fun channel(offset: Int) = it.rgba[4 * i + offset].toInt() and 255
                (channel(3) shl 24) or (channel(0) shl 16) or (channel(1) shl 8) or channel(2)
            }
            android.graphics.Bitmap.createBitmap(pixels, w, h, android.graphics.Bitmap.Config.ARGB_8888).asImageBitmap()
        }
    }
    Canvas(Modifier.fillMaxSize()) {
        val pos = state.value.point
        val point = Point(bounds.left + pos.x * bounds.width, bounds.top + pos.y * bounds.height)
        val minSize = 22.dp.toPx()
        if (shape != null && image != null) {
            val placement = computeCursorPlacement(point, image.width, image.height, shape.hotspotX, shape.hotspotY,
                bounds.width.toFloat() / videoW, bounds.height.toFloat() / videoH, minSize)
            if (placement.width <= 0f || placement.height <= 0f) return@Canvas
            drawImage(image, dstOffset = IntOffset(placement.left.roundToInt(), placement.top.roundToInt()),
                dstSize = IntSize(placement.width.roundToInt().coerceAtLeast(1),
                    placement.height.roundToInt().coerceAtLeast(1)))
        } else {
            val arrow = Path().apply {
                moveTo(point.x, point.y)
                relativeLineTo(0f, .86f * minSize)
                relativeLineTo(.22f * minSize, -.20f * minSize)
                relativeLineTo(.19f * minSize, .34f * minSize)
                relativeLineTo(.17f * minSize, -.09f * minSize)
                relativeLineTo(-.19f * minSize, -.34f * minSize)
                relativeLineTo(.30f * minSize, 0f)
                close()
            }
            drawPath(arrow, Color.White)
            drawPath(arrow, Color.Black, style = Stroke(width = 1.4.dp.toPx(), join = StrokeJoin.Round))
        }
    }
}
