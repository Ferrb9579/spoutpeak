package io.github.ferrb9579.spoutpeak

import android.annotation.SuppressLint
import android.app.Activity
import android.content.Context
import android.content.ContextWrapper
import android.content.res.ColorStateList
import android.graphics.Color
import android.graphics.ColorMatrix
import android.graphics.ColorMatrixColorFilter
import android.graphics.Paint
import android.graphics.Rect
import android.graphics.RenderEffect
import android.graphics.RuntimeShader
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.RippleDrawable
import android.os.Build
import android.text.TextUtils
import android.util.TypedValue
import android.view.GestureDetector
import android.view.Gravity
import android.view.MotionEvent
import android.view.SurfaceView
import android.view.TextureView
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.view.WindowInsets
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.ImageButton
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.TextView
import androidx.media3.common.C
import androidx.media3.common.ColorInfo
import androidx.media3.common.Format
import androidx.media3.common.MimeTypes
import androidx.media3.common.Player as MediaPlayer
import androidx.media3.common.VideoSize
import androidx.media3.common.text.Cue
import androidx.media3.common.util.UnstableApi
import androidx.media3.exoplayer.DecoderReuseEvaluation
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.analytics.AnalyticsListener
import androidx.media3.ui.AspectRatioFrameLayout
import androidx.media3.ui.CaptionStyleCompat
import androidx.media3.ui.SubtitleView
import dev.incular.PlatformView
import dev.incular.PlatformViewFactory

/** Makes the picture and its controls for the `AndroidView` in `src/ui/player.rs`. */
@UnstableApi
class PlayerViewFactory : PlatformViewFactory {
    override fun create(context: Context, viewId: Long, params: ByteArray): PlatformView {
        val made = PlayerView(context)
        Player.shown(made)
        return object : PlatformView {
            override val view = made
            override fun dispose() = Player.gone(made)
        }
    }
}

/**
 * Lifts converted HDR to the brightness the desktop's conversion has (`HDR_TO_SDR` in
 * `src/player/engine.rs`). Above `KNEE` it flattens out, so highlights keep their detail.
 */
private const val HDR_LIFT = """
    uniform shader picture;
    const float LIFT = 1.6;
    const float KNEE = 0.75;
    half4 main(float2 at) {
        half4 color = picture.eval(at);
        float most = max(color.r, max(color.g, color.b));
        float lifted = most * LIFT;
        if (lifted > KNEE) {
            float over = (lifted - KNEE) / (1.0 - KNEE);
            float limit = (LIFT - KNEE) / (1.0 - KNEE);
            lifted = KNEE + (1.0 - KNEE) * over * (1.0 + over / (limit * limit)) / (1.0 + over);
        }
        return half4(color.rgb * (lifted / max(most, 0.0001)), color.a);
    }
"""

/**
 * The picture, its subtitles and the controls over them. The controls are native because nothing
 * Incular draws can cover a native view. A control only asks Rust, which answers with commands.
 */
@SuppressLint("ViewConstructor", "SetTextI18n")
@UnstableApi
internal class PlayerView(context: Context) : FrameLayout(context) {
    private val surface = SurfaceView(context).apply { setZOrderMediaOverlay(true) }
    private val frame = AspectRatioFrameLayout(context).apply { addView(surface, MATCH_PARENT, MATCH_PARENT) }
    /**
     * Shows the picture while it is brighter than the video, or HDR: only this kind of view can be
     * recoloured, and Android converts HDR to the app's standard colours in it.
     */
    private var drawn: TextureView? = null
    private val hdrScreen = HdrScreen(context)
    /** The view the player draws in now. */
    private var output: View? = null
    /** Darkens the picture. */
    private val shade = View(context).apply { setBackgroundColor(Color.BLACK); alpha = 0f }
    private val subtitles = SubtitleView(context)
    private val controls = FrameLayout(context)

    private val title = label(16f, bold = true)
    private val episode = label(13f).apply { setTextColor(MUTED) }
    // The same bar as `bottom_bar` in `src/ui/player.rs`, with the same icons in the same order.
    private val back = button("arrow_left", "Back") { Player.act("back") }
    private val play = button("play", "Play", 16) { togglePlay() }
    private val rewind = button("rewind", "Rewind 10 seconds") { seekBy(-10.0) }
    private val forward = button("fast_forward", "Forward 10 seconds") { seekBy(10.0) }
    private val next = button("skip_forward", "Next episode") { Player.act("next") }
    private val volume = button("volume_2", "Mute") { changeVolume() }
    private val volumeRail: RailView = RailView(context, 8, 6) { fraction, isCommitted ->
        Player.act("volume", (fraction * MAX_VOLUME).toDouble())
        if (isCommitted) showVolume() else removeCallbacks(hideVolume)
        showControls(true)
    }.apply { contentDescription = "Volume" }
    private val hideVolume: Runnable = Runnable {
        volumeRail.visibility = GONE
        clock.visibility = VISIBLE
    }
    private val clock = label(12.5f).apply {
        // Its room beside the buttons does not grow with the text size.
        setTextSize(TypedValue.COMPLEX_UNIT_DIP, 12.5f)
        gravity = Gravity.CENTER
        minHeight = dp(TOUCH)
        setPadding(dp(12), 0, dp(12), 0)
        background = rounded(TINT, TOUCH / 2)
    }
    private val room = pill { Player.act("room") }
    private val peers = pill { Player.act("peers") }
    private val picture = button("sun", "Picture") { Player.act("picture") }
    private val speed = button("gauge", "Playback speed") { Player.act("speed") }
    private val audio = button("audio_lines", "Audio") { Player.act("audio") }
    private val captions = button("captions", "Subtitles") { Player.act("subtitles") }
    private val together = button("users", "Watch together") { Player.act("room") }
    private val more = button("more_horizontal", "More video actions") { Player.act("more") }
    private val full = button("minimize", "Exit fullscreen") { Player.act("fullscreen") }
    private val bar: RailView = RailView(context, 12, 7) { fraction, isCommitted -> scrub(fraction, isCommitted) }
        .apply { contentDescription = "Position" }

    private val playing = row(play, rewind, forward, next, volume, volumeRail, clock)
    /** Takes the room between both ends, and keeps its texts at the right. */
    private val network = row(room, peers).apply { gravity = Gravity.CENTER_VERTICAL or Gravity.END }
    private val menus = row(together, picture, speed, audio, captions, more, full)
    private val firstRow = row(playing)
    private val secondRow = row()
    private var isNarrow: Boolean? = null

    private val waiting = LinearLayout(context).apply {
        orientation = LinearLayout.VERTICAL
        gravity = Gravity.CENTER
        addView(ProgressBar(context).apply { indeterminateTintList = ColorStateList.valueOf(Color.WHITE) })
    }
    private val waitingFor = label(13f).apply { gravity = Gravity.CENTER }
    private val upNextLabel = label(12f, bold = true)
    private val upNextTitle = label(15f, bold = true).apply { maxLines = 2; isSingleLine = false }
    private val upNext = LinearLayout(context).apply {
        orientation = LinearLayout.VERTICAL
        setPadding(dp(16), dp(12), dp(16), dp(12))
        background = rounded(Color.argb(240, 24, 24, 24), 14)
    }

    private var player: ExoPlayer? = null
    /** A line from Rust: subtitles of an addon. The video's own come from Media3. */
    private var line = ""
    /** Where a finished drag went, shown until the player is there. */
    private var target: Long? = null
    private var areControlsShown = true
    private val hide = Runnable { if (player?.isPlaying == true) showControls(false) }

    private val gestures = GestureDetector(
        context,
        object : GestureDetector.SimpleOnGestureListener() {
            override fun onDown(event: MotionEvent) = true

            override fun onSingleTapConfirmed(event: MotionEvent): Boolean {
                if (hasPanel) Player.act("close") else showControls(!areControlsShown)
                return true
            }

            override fun onDoubleTap(event: MotionEvent): Boolean {
                when {
                    event.x < width / 3f -> seekBy(-10.0)
                    event.x > width * 2 / 3f -> seekBy(10.0)
                    else -> togglePlay()
                }
                return true
            }
        },
    )

    private val listener = object : MediaPlayer.Listener {
        override fun onIsPlayingChanged(isPlaying: Boolean) {
            if (isPlaying && areControlsShown) showControls(true)
        }

        override fun onVideoSizeChanged(size: VideoSize) = resize(size)
    }

    /** Knows the colours of a video as soon as its decoder does. */
    private val formats = object : AnalyticsListener {
        override fun onVideoInputFormatChanged(
            time: AnalyticsListener.EventTime,
            format: Format,
            reuse: DecoderReuseEvaluation?,
        ) {
            player?.let { show(it, format) }
        }
    }

    private val hasPanel get() = Player.overlay.optBoolean("panel")

    init {
        setBackgroundColor(Color.BLACK)
        addView(frame, LayoutParams(MATCH_PARENT, MATCH_PARENT, Gravity.CENTER))
        addView(shade, MATCH_PARENT, MATCH_PARENT)

        val titles = LinearLayout(context).apply {
            orientation = LinearLayout.VERTICAL
            addView(title)
            addView(episode)
            setPadding(dp(16), dp(8), dp(16), dp(8))
            background = rounded(TINT, 24)
        }
        // Only as wide as the title, and never wider than the screen.
        val top = row(back, titles)
        (titles.layoutParams as LinearLayout.LayoutParams).setMargins(dp(8), 0, 0, 0)
        controls.addView(top, LayoutParams(MATCH_PARENT, WRAP_CONTENT, Gravity.TOP))

        volumeRail.layoutParams = LinearLayout.LayoutParams(dp(84), dp(TOUCH))
        volumeRail.visibility = GONE
        val bottom = LinearLayout(context).apply {
            orientation = LinearLayout.VERTICAL
            addView(bar, LinearLayout.LayoutParams(MATCH_PARENT, dp(32)).apply { setMargins(dp(8), 0, dp(8), 0) })
            addView(firstRow, MATCH_PARENT, WRAP_CONTENT)
            addView(secondRow, MATCH_PARENT, WRAP_CONTENT)
        }
        controls.addView(bottom, LayoutParams(MATCH_PARENT, WRAP_CONTENT, Gravity.BOTTOM))
        addView(controls, MATCH_PARENT, MATCH_PARENT)
        addView(subtitles, MATCH_PARENT, MATCH_PARENT)

        waiting.addView(waitingFor)
        addView(waiting, LayoutParams(WRAP_CONTENT, WRAP_CONTENT, Gravity.CENTER))

        upNext.addView(upNextLabel)
        upNext.addView(upNextTitle)
        upNext.addView(row(pill("Play now") { Player.act("next") }, pill("Cancel") { Player.act("cancelNext") }))
        addView(upNext, LayoutParams(dp(300), WRAP_CONTENT, Gravity.BOTTOM or Gravity.END))

        arrange(false)
        refresh()
        showControls(true)
    }

    fun attach(player: ExoPlayer) {
        detach()
        this.player = player
        player.addListener(listener)
        player.addAnalyticsListener(formats)
        show(player)
        resize(player.videoSize)
        showCues(player.currentCues.cues)
        refresh()
    }

    fun detach() {
        player?.removeListener(listener)
        player?.removeAnalyticsListener(formats)
        player?.clearVideoSurface()
        output = null
        player = null
        keepScreenOn = false
    }

    private fun resize(size: VideoSize) {
        if (size.width <= 0 || size.height <= 0) return
        val ratio = size.width * size.pixelWidthHeightRatio / size.height
        frame.setAspectRatio(ratio)
        // Beside a menu the cut off edges would show, and on a phone held the other way most of
        // the picture would be cut off.
        val fills = Player.overlay.optString("fit") == "fill" && !hasPanel && (ratio > 1) == (width > height)
        frame.resizeMode =
            if (fills) AspectRatioFrameLayout.RESIZE_MODE_ZOOM else AspectRatioFrameLayout.RESIZE_MODE_FIT
    }

    /** Up to Android 14 a window only goes behind a notch when it asks to. */
    private fun useNotch(isWanted: Boolean) {
        if (Build.VERSION.SDK_INT < 28) return
        val window = generateSequence(context) { (it as? ContextWrapper)?.baseContext }
            .filterIsInstance<Activity>().firstOrNull()?.window ?: return
        val mode = when {
            !isWanted -> WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_DEFAULT
            Build.VERSION.SDK_INT >= 30 -> WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
            else -> WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
        }
        if (window.attributes.layoutInDisplayCutoutMode == mode) return
        window.attributes = window.attributes.apply { layoutInDisplayCutoutMode = mode }
    }

    override fun onDetachedFromWindow() {
        super.onDetachedFromWindow()
        useNotch(false)
    }

    /** Gives the player the view that can show the wanted brightness and the colours of [format]. */
    private fun show(player: ExoPlayer, format: Format? = player.videoFormat) {
        val brightness = Player.overlay.optDouble("brightness", 1.0).toFloat()
        shade.alpha = (1 - brightness).coerceIn(0f, 1f)
        // Only the converted picture can be brightened.
        val isConverted = isHdr(format) && (brightness > 1 || when (Player.overlay.optString("hdr", "auto")) {
            "off" -> true
            "on" -> false
            else -> !hdrScreen.isWorthTrying(format)
        })
        if (brightness <= 1 && !isConverted) {
            surface.visibility = VISIBLE
            if (output !== surface) player.setVideoSurfaceView(surface)
            output = surface
            drawn?.let(frame::removeView)
            drawn = null
            return
        }
        val view = drawn ?: TextureView(context).also {
            drawn = it
            frame.addView(it, MATCH_PARENT, MATCH_PARENT)
            surface.visibility = GONE
        }
        recolour(view, brightness.coerceAtLeast(1f), isConverted) // `shade` does the darkening.
        // Setting it again would replace the decoder's surface in the middle of the video.
        if (output !== view) player.setVideoTextureView(view)
        output = view
    }

    /**
     * Brightens [view]. Android's conversion of HDR leaves room for the brightest highlights, which
     * makes the rest too dark, so that is made up for here.
     */
    private fun recolour(view: TextureView, brightness: Float, isConverted: Boolean) {
        val look = brightness to isConverted
        if (view.tag == look) return
        view.tag = look
        val hasShader = Build.VERSION.SDK_INT >= 33
        if (hasShader) {
            view.setRenderEffect(
                if (isConverted) RenderEffect.createRuntimeShaderEffect(RuntimeShader(HDR_LIFT), "picture") else null,
            )
        }
        val scale = if (isConverted && !hasShader) brightness * 1.5f else brightness
        val matrix = ColorMatrix().apply { setScale(scale, scale, scale, 1f) }
        view.setLayerPaint(Paint().apply { colorFilter = ColorMatrixColorFilter(matrix) })
    }

    private fun isHdr(format: Format?) =
        ColorInfo.isTransferHdr(format?.colorInfo) || format?.sampleMimeType == MimeTypes.VIDEO_DOLBY_VISION

    fun showLine(text: String) {
        line = text
        if (text.isEmpty()) {
            subtitles.setCues(player?.currentCues?.cues ?: emptyList())
        } else {
            subtitles.setCues(listOf(Cue.Builder().setText(text).build()))
        }
    }

    fun showCues(cues: List<Cue>) {
        if (line.isEmpty()) subtitles.setCues(cues)
    }

    /** Shows what Rust last said, and whether the player waits. */
    fun refresh() {
        val state = Player.overlay
        title.text = state.optString("title")
        episode.text = state.optString("subtitle")
        episode.visibility = if (episode.text.isEmpty()) GONE else VISIBLE
        show(room, state.optString("room"))
        show(peers, state.optString("network"))
        player?.let(::show)

        val player = player
        val isLive = state.optBoolean("live")
        val isPlaying = player?.playWhenReady == true && player.playbackState != MediaPlayer.STATE_ENDED
        set(play, if (isPlaying) "pause" else "play", if (isPlaying) "Pause" else "Play")
        keepScreenOn = isPlaying
        for (view in listOf(rewind, forward, speed, bar)) view.visibility = if (isLive) GONE else VISIBLE
        if (isLive) clock.text = "● LIVE"
        next.visibility = if (state.optBoolean("hasNext")) VISIBLE else GONE
        together.visibility = if (state.optBoolean("inRoom")) VISIBLE else GONE
        val loudness = state.optDouble("volume", 1.0).toFloat()
        set(volume, if (loudness > 0) "volume_2" else "volume_x", if (loudness > 0) "Mute" else "Unmute")
        if (!volumeRail.isDragging) volumeRail.fraction = loudness / MAX_VOLUME
        val isFull = state.optBoolean("fullscreen")
        set(full, if (isFull) "minimize" else "maximize", if (isFull) "Exit fullscreen" else "Enter fullscreen")
        mark(together, state.optBoolean("unread"))
        mark(picture, state.optBoolean("isPictureChanged"))
        mark(speed, state.optBoolean("isSpeedChanged"))
        mark(captions, state.optBoolean("captions"))

        val reason = state.optString("waitingFor")
        val isStalled = player?.playbackState == MediaPlayer.STATE_BUFFERING
        waiting.visibility = if (isStalled || reason.isNotEmpty()) VISIBLE else GONE
        waitingFor.text = reason

        val seconds = state.optInt("upNext", 0)
        upNext.visibility = if (seconds > 0 && !hasPanel) VISIBLE else GONE
        upNextLabel.text = "UP NEXT IN ${seconds}s"
        upNextTitle.text = state.optString("nextTitle")

        useNotch(state.optString("fit", "avoid") != "avoid")
        player?.let { resize(it.videoSize) }
        keepControlsClear()
        style(state)
        if (hasPanel) showControls(false)
        updateTime()
    }

    private fun style(state: org.json.JSONObject) {
        val edge = when (state.optString("edge")) {
            "outline" -> CaptionStyleCompat.EDGE_TYPE_OUTLINE
            "shadow" -> CaptionStyleCompat.EDGE_TYPE_DROP_SHADOW
            "raised" -> CaptionStyleCompat.EDGE_TYPE_RAISED
            "depressed" -> CaptionStyleCompat.EDGE_TYPE_DEPRESSED
            else -> CaptionStyleCompat.EDGE_TYPE_NONE
        }
        subtitles.setStyle(
            CaptionStyleCompat(
                state.optLong("textColor", 0xffffffff).toInt(),
                state.optLong("backColor", 0).toInt(),
                Color.TRANSPARENT,
                edge,
                Color.BLACK,
                if (state.optBoolean("bold")) Typeface.DEFAULT_BOLD else Typeface.DEFAULT,
            ),
        )
        // By the shorter side, so that turning the phone keeps the size.
        val side = minOf(width, height).toFloat()
        subtitles.setFixedTextSize(TypedValue.COMPLEX_UNIT_PX, side * state.optDouble("textSize", 0.05).toFloat())
    }

    fun updateTime() {
        val player = player ?: return
        val isTried = output === surface && isHdr(player.videoFormat) && Player.overlay.optString("hdr") == "auto"
        if (isTried && player.isPlaying && hdrScreen.hasFailed()) show(player)
        val duration = player.duration.takeIf { it != C.TIME_UNSET && it > 0 } ?: return
        if (Player.overlay.optBoolean("live")) return
        val position = player.currentPosition
        target?.let { if (kotlin.math.abs(position - it) < 3000) target = null }
        val ranges = Player.overlay.optJSONArray("loaded")
        bar.loaded = if (ranges != null) {
            // A torrent arrives in pieces from anywhere.
            (0 until ranges.length() / 2).map {
                ranges.getDouble(it * 2).toFloat() to ranges.getDouble(it * 2 + 1).toFloat()
            }
        } else {
            listOf(position.toFloat() / duration to player.bufferedPosition.toFloat() / duration)
        }
        if (bar.isDragging) return
        bar.fraction = (target ?: position).toFloat() / duration
        clock.text = "${time(target ?: position)} / ${time(duration)}"
    }

    private fun scrub(fraction: Float, isCommitted: Boolean) {
        val duration = player?.duration?.takeIf { it != C.TIME_UNSET } ?: return
        val position = (fraction * duration).toLong()
        clock.text = "${time(position)} / ${time(duration)}"
        if (isCommitted) {
            target = position
            Player.act("seek", position / 1000.0)
        }
        showControls(true)
    }

    /** The first tap shows the slider, as pointing at it does on a computer; the next ones mute. */
    private fun changeVolume() {
        if (volumeRail.visibility == VISIBLE) Player.act("mute")
        showVolume()
        showControls(true)
    }

    private fun showVolume() {
        volumeRail.visibility = VISIBLE
        // An upright phone has no room for both.
        if (isNarrow == true) clock.visibility = GONE
        removeCallbacks(hideVolume)
        postDelayed(hideVolume, 4000)
    }

    /** One row of controls, or two where it would not fit. */
    private fun arrange(narrow: Boolean) {
        if (narrow == isNarrow) return
        isNarrow = narrow
        for (view in listOf(network, menus)) (view.parent as? LinearLayout)?.removeView(view)
        val row = if (narrow) secondRow else firstRow
        row.addView(network, LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f))
        row.addView(menus)
        val side = dp(if (narrow) 4 else 12)
        clock.setPadding(side, 0, side, 0)
        showControls(areControlsShown)
    }

    private fun togglePlay() {
        Player.act("toggle")
        showControls(true)
    }

    private fun seekBy(seconds: Double) {
        target = null
        Player.act("seekBy", seconds)
        if (areControlsShown) showControls(true)
    }

    private fun showControls(shown: Boolean) {
        removeCallbacks(hide)
        val visible = shown && !hasPanel
        val barHeight = dp(if (isNarrow == true) 136 else 92) + controls.paddingBottom
        if (visible) postDelayed(hide, Player.overlay.optLong("hideAfter", 4) * 1000)
        subtitles.setBottomPaddingFraction(if (visible) barHeight / maxOf(1f, height.toFloat()) else SubtitleView.DEFAULT_BOTTOM_PADDING_FRACTION)
        (upNext.layoutParams as LayoutParams).setMargins(0, 0, dp(24), if (visible) barHeight else dp(24))
        upNext.requestLayout()
        if (visible == areControlsShown) return
        areControlsShown = visible
        controls.animate().cancel()
        if (visible) controls.visibility = VISIBLE
        controls.animate().alpha(if (visible) 1f else 0f).setDuration(if (visible) 180 else 120)
            .withEndAction { if (!areControlsShown) controls.visibility = GONE }
    }

    override fun onSizeChanged(width: Int, height: Int, oldWidth: Int, oldHeight: Int) {
        super.onSizeChanged(width, height, oldWidth, oldHeight)
        // Views must not change while they are being laid out.
        post {
            arrange(width < dp(600))
            refresh()
        }
    }

    override fun onApplyWindowInsets(insets: WindowInsets): WindowInsets {
        // Turning the phone around moves the notch to the other side, and nothing else.
        post { keepControlsClear() }
        return super.onApplyWindowInsets(insets)
    }

    /** Keeps the controls off the notch and Android's own bars, where this view reaches under them. */
    @Suppress("DEPRECATION")
    private fun keepControlsClear() {
        val insets = rootWindowInsets ?: return
        val notch = Rect()
        if (Build.VERSION.SDK_INT >= 28 && Player.overlay.optBoolean("controlsAvoidNotch", true)) {
            insets.displayCutout?.run { notch.set(safeInsetLeft, safeInsetTop, safeInsetRight, safeInsetBottom) }
        }
        if (!Player.overlay.optBoolean("fullscreen")) {
            notch.set(
                maxOf(notch.left, insets.systemWindowInsetLeft),
                maxOf(notch.top, insets.systemWindowInsetTop),
                maxOf(notch.right, insets.systemWindowInsetRight),
                maxOf(notch.bottom, insets.systemWindowInsetBottom),
            )
        }
        val (x, y) = IntArray(2).also(::getLocationInWindow)
        controls.setPadding(
            maxOf(dp(12), notch.left - x),
            dp(8) + maxOf(0, notch.top - y),
            maxOf(dp(12), notch.right - (rootView.width - x - width)),
            maxOf(dp(8), notch.bottom - (rootView.height - y - height)),
        )
    }

    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(event: MotionEvent): Boolean = gestures.onTouchEvent(event)

    // ------------------------------------------------------------- pieces

    private fun dp(value: Int) = (value * resources.displayMetrics.density).toInt()

    private fun rounded(color: Int, radius: Int) = GradientDrawable().apply {
        setColor(color)
        cornerRadius = dp(radius).toFloat()
    }

    private fun label(size: Float, bold: Boolean = false) = TextView(context).apply {
        textSize = size
        setTextColor(Color.WHITE)
        isSingleLine = true
        ellipsize = TextUtils.TruncateAt.END
        if (bold) typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
    }

    private fun button(icon: String, name: String, size: Int = 18, act: () -> Unit) = ImageButton(context).apply {
        val density = resources.displayMetrics.density
        setImageDrawable(Icons.Picture(size * density, density).apply { this.name = icon })
        scaleType = android.widget.ImageView.ScaleType.FIT_XY
        setPadding(0, 0, 0, 0)
        contentDescription = name
        background = RippleDrawable(ColorStateList.valueOf(RIPPLE), rounded(TINT, TOUCH / 2), rounded(Color.WHITE, TOUCH / 2))
        layoutParams = LinearLayout.LayoutParams(dp(TOUCH), dp(TOUCH)).apply { setMargins(dp(1), 0, dp(1), 0) }
        setOnClickListener { act() }
    }

    private fun set(button: ImageButton, icon: String, name: String) {
        (button.drawable as Icons.Picture).name = icon
        button.contentDescription = name
    }

    private fun mark(button: ImageButton, marked: Boolean) {
        (button.drawable as Icons.Picture).isMarked = marked
    }

    private fun show(pill: TextView, text: String) {
        pill.text = text
        pill.visibility = if (text.isEmpty()) GONE else VISIBLE
    }

    private fun pill(text: String = "", act: () -> Unit) = label(12f, bold = true).apply {
        this.text = text
        gravity = Gravity.CENTER
        minHeight = dp(TOUCH)
        setPadding(dp(12), 0, dp(12), 0)
        background = RippleDrawable(ColorStateList.valueOf(RIPPLE), rounded(TINT, TOUCH / 2), rounded(Color.WHITE, TOUCH / 2))
        layoutParams = LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT)
        setOnClickListener { act() }
    }

    private fun row(vararg views: View) = LinearLayout(context).apply {
        gravity = Gravity.CENTER_VERTICAL
        for (view in views) {
            addView(view, view.layoutParams ?: LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT))
        }
    }

    private fun time(milliseconds: Long): String {
        val seconds = milliseconds / 1000
        val rest = "%02d".format(seconds % 60)
        return if (seconds >= 3600) {
            "${seconds / 3600}:${"%02d".format(seconds / 60 % 60)}:$rest"
        } else {
            "${seconds / 60}:$rest"
        }
    }

    private companion object {
        val MUTED = Color.argb(200, 255, 255, 255)
        val RIPPLE = Color.argb(70, 255, 255, 255)
        /** A finger needs more room than the desktop's 30 units. */
        const val TOUCH = 42
        /** `CONTROL_TINT` in `src/theme.rs`. */
        val TINT = Color.argb(77, 0, 0, 0)
        /** `MAX_VOLUME` in `src/player/engine.rs`. */
        const val MAX_VOLUME = 2f
    }
}
