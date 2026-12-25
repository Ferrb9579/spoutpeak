package io.github.ferrb9579.spoutpeak

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.ColorFilter
import android.graphics.Paint
import android.graphics.Path
import android.graphics.PixelFormat
import android.graphics.RectF
import android.graphics.drawable.Drawable
import android.view.MotionEvent
import android.view.View
import androidx.core.graphics.PathParser
import org.json.JSONObject

/** The app's own icons (`assets/icons/glyphs.json`), which Rust sends. */
internal object Icons {
    private class Layer(val path: Path, val stroke: Float)

    private var all: Map<String, List<Layer>> = emptyMap()

    fun load(source: JSONObject) {
        all = source.keys().asSequence().associateWith { name ->
            val paths = source.getJSONObject(name).getJSONArray("paths")
            (0 until paths.length()).map(paths::getJSONObject).map { part ->
                val path = PathParser.createPathFromPathData(part.getString("d"))
                path.fillType = if (part.getBoolean("even_odd")) Path.FillType.EVEN_ODD else Path.FillType.WINDING
                Layer(path, part.optDouble("stroke_width", 0.0).toFloat())
            }
        }
    }

    /** Draws an icon, made on a 24 by 24 grid, in the middle of its bounds; a dot marks a changed setting. */
    class Picture(private val size: Float, private val density: Float) : Drawable() {
        var name = ""
            set(value) {
                if (field != value) invalidateSelf()
                field = value
            }
        var isMarked = false
            set(value) {
                if (field != value) invalidateSelf()
                field = value
            }
        private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = Color.WHITE
            strokeCap = Paint.Cap.ROUND
            strokeJoin = Paint.Join.ROUND
        }

        override fun draw(canvas: Canvas) {
            val (x, y) = bounds.exactCenterX() to bounds.exactCenterY()
            canvas.save()
            canvas.translate(x - size / 2, y - size / 2)
            canvas.scale(size / 24, size / 24)
            for (layer in all[name].orEmpty()) {
                paint.style = if (layer.stroke > 0) Paint.Style.STROKE else Paint.Style.FILL
                paint.strokeWidth = layer.stroke
                canvas.drawPath(layer.path, paint)
            }
            canvas.restore()
            paint.style = Paint.Style.FILL
            if (isMarked) canvas.drawCircle(x, y + size / 2 + 4 * density, 2 * density, paint)
        }

        override fun setAlpha(alpha: Int) = Unit
        override fun setColorFilter(filter: ColorFilter?) = Unit

        @Deprecated("Deprecated in Java")
        override fun getOpacity() = PixelFormat.TRANSLUCENT
    }
}

/** The desktop player's track (`track` in `src/ui/player.rs`): a flat rail with a rectangular thumb. */
@SuppressLint("ViewConstructor")
internal class RailView(
    context: Context,
    rail: Int,
    thumb: Int,
    /** The place it was dragged to, and whether the finger is up again. */
    private val change: (fraction: Float, isCommitted: Boolean) -> Unit,
) : View(context) {
    private val density = resources.displayMetrics.density
    private val rail = rail * density
    private val thumb = thumb * density
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val box = RectF()

    var isDragging = false
        private set
    var fraction = 0f
        set(value) {
            field = value.coerceIn(0f, 1f)
            invalidate()
        }
    /** Parts that are loaded, as fractions. */
    var loaded: List<Pair<Float, Float>> = emptyList()
        set(value) {
            if (field != value) invalidate()
            field = value
        }

    private fun part(canvas: Canvas, start: Float, end: Float, height: Float, color: Int) {
        box.set(start, (this.height - height) / 2, end, (this.height + height) / 2)
        paint.color = color
        canvas.drawRoundRect(box, 2 * density, 2 * density, paint)
    }

    override fun onDraw(canvas: Canvas) {
        val full = width.toFloat()
        part(canvas, 0f, full, rail, Color.argb(120, 120, 120, 120))
        for ((start, end) in loaded) {
            if ((end - start) * full >= 1) part(canvas, start * full, end * full, rail, Color.rgb(184, 184, 184))
        }
        if (fraction * full >= 1) part(canvas, 0f, fraction * full, rail, Color.rgb(244, 244, 244))
        val left = (fraction * full - thumb / 2).coerceIn(0f, maxOf(0f, full - thumb))
        part(canvas, left, left + thumb, rail + 4 * density, Color.WHITE)
    }

    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(event: MotionEvent): Boolean {
        val at = (event.x / maxOf(1, width)).coerceIn(0f, 1f)
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_MOVE -> {
                parent.requestDisallowInterceptTouchEvent(true)
                isDragging = true
                fraction = at
                change(at, false)
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                isDragging = false
                change(fraction, true)
            }
        }
        return true
    }
}
