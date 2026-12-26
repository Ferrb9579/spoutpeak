package io.github.ferrb9579.spoutpeak

import android.app.Activity
import android.app.Application
import android.content.Context
import android.media.audiofx.LoudnessEnhancer
import android.net.Uri
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.widget.Toast
import androidx.media3.common.AudioAttributes
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.MimeTypes
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player as MediaPlayer
import androidx.media3.common.TrackSelectionOverride
import androidx.media3.common.Tracks
import androidx.media3.common.text.CueGroup
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.DefaultDataSource
import androidx.media3.datasource.HttpDataSource
import androidx.media3.exoplayer.DefaultRenderersFactory
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.DefaultMediaSourceFactory
import kotlin.math.abs
import kotlin.math.log10
import org.json.JSONArray
import org.json.JSONObject

/**
 * Plays video with Media3 for `src/player/native.rs`, which decides everything else: what to play,
 * where to resume, which subtitle to show. Both sides talk in small JSON messages.
 */
@UnstableApi
object Player {
    private const val TAG = "Spoutpeak"
    private const val TICK_MS = 200L

    private val main = Handler(Looper.getMainLooper())
    private var media: ExoPlayer? = null
    private var session = 0L

    /** Raised by every seek, so Rust can tell positions from before it. */
    private var generation = 0L
    private var isInfoSent = false
    private var booster: LoudnessEnhancer? = null
    private var speed = 1f
    private var observesApp = false

    /** What the controls show besides the video itself; see `Overlay` in Rust. */
    internal var overlay = JSONObject()
        private set
    internal var view: PlayerView? = null
        private set
    internal val current: ExoPlayer? get() = media

    /** Hands an event to Rust, which registers this method. */
    @JvmStatic private external fun nativeEvent(message: String)

    /** Called by Rust, from any thread. */
    @JvmStatic fun command(context: Context, message: String) {
        main.post {
            try {
                run(context.applicationContext, JSONObject(message))
            } catch (error: Exception) {
                Log.e(TAG, "a player command failed", error)
                send("error") { put("reason", error.toString()) }
            }
        }
    }

    private fun run(context: Context, message: JSONObject) {
        when (val kind = message.getString("do")) {
            "open" -> open(context, message)
            "overlay" -> {
                overlay = message
                view?.refresh()
            }
            "icons" -> Icons.load(message.getJSONObject("icons"))
            "cue" -> view?.showLine(message.getString("text"))
            "microphone" -> Microphone.ask(context) { allowed ->
                send("microphone") { put("allowed", allowed) }
            }
            "toast" -> Toast.makeText(context, message.getString("text"), Toast.LENGTH_LONG).show()
            else -> {
                // A command for a video that was replaced meanwhile.
                val player = media ?: return
                if (message.getLong("session") != session) return
                when (kind) {
                    "stop" -> close()
                    "pause" -> player.playWhenReady = !message.getBoolean("paused")
                    "seek" -> {
                        generation = message.getLong("generation")
                        player.seekTo((message.getDouble("seconds") * 1000).toLong())
                        if (player.playbackState == MediaPlayer.STATE_IDLE) player.prepare()
                    }
                    "live" -> player.seekToDefaultPosition()
                    "speed" -> {
                        speed = message.getDouble("speed").toFloat()
                        main.removeCallbacks(resumeSpeed)
                        player.setPlaybackSpeed(speed)
                    }
                    "volume" -> setVolume(player, message.getDouble("volume").toFloat())
                    "nudge" -> nudge(player, message.getDouble("seconds"))
                    "audio" -> select(player, C.TRACK_TYPE_AUDIO, message.getInt("index"))
                    "subtitle" -> select(player, C.TRACK_TYPE_TEXT, message.getInt("index"))
                }
            }
        }
    }

    private fun open(context: Context, message: JSONObject) {
        observe(context)
        close()
        session = message.getLong("session")
        generation = 0
        isInfoSent = false
        speed = message.getDouble("speed").toFloat()
        val headers = message.getJSONObject("headers").let { all ->
            all.keys().asSequence().associateWith(all::getString)
        }
        val sources = DefaultDataSource.Factory(context, WebSource.Factory(headers))
        val player = ExoPlayer.Builder(
            context,
            DefaultRenderersFactory(context)
                .setEnableDecoderFallback(true)
                // Try Android first. For codecs missing from MediaCodec (often
                // AC-3, E-AC-3 or DTS), Media3 can now decode to PCM with FFmpeg.
                .setExtensionRendererMode(DefaultRenderersFactory.EXTENSION_RENDERER_MODE_ON),
        )
            .setMediaSourceFactory(DefaultMediaSourceFactory(sources))
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(C.USAGE_MEDIA)
                    .setContentType(C.AUDIO_CONTENT_TYPE_MOVIE)
                    .build(),
                true,
            )
            .setHandleAudioBecomingNoisy(true)
            .build()
        media = player
        val tallest = message.getInt("maxHeight")
        player.trackSelectionParameters = player.trackSelectionParameters.buildUpon()
            // Rust picks the subtitle.
            .setTrackTypeDisabled(C.TRACK_TYPE_TEXT, true)
            .setMaxVideoSize(Int.MAX_VALUE, if (tallest > 0) tallest else Int.MAX_VALUE)
            .build()
        val uri = Uri.parse(message.getString("url"))
        player.addListener(Listener(player, uri))
        player.setPlaybackSpeed(speed)
        setVolume(player, message.getDouble("volume").toFloat())
        player.setMediaItem(
            MediaItem.fromUri(uri),
            (message.getDouble("start") * 1000).toLong().takeIf { it > 0 } ?: C.TIME_UNSET,
        )
        player.playWhenReady = true
        player.prepare()
        view?.attach(player)
        main.post(tick)
    }

    private fun close() {
        main.removeCallbacks(tick)
        main.removeCallbacks(resumeSpeed)
        val player = media ?: return
        media = null
        view?.detach()
        booster?.release()
        booster = null
        player.release()
    }

    /** Up to twice as loud as the video: a player only goes to 1, an effect does the rest. */
    private fun setVolume(player: ExoPlayer, volume: Float) {
        player.volume = volume.coerceIn(0f, 1f)
        if (volume <= 1 && booster == null) return
        try {
            val effect = booster ?: LoudnessEnhancer(player.audioSessionId).also { booster = it }
            effect.setTargetGain((2000 * log10(volume.coerceAtLeast(1f))).toInt())
            effect.enabled = volume > 1
        } catch (error: RuntimeException) {
            Log.w(TAG, "this phone can't boost the volume", error)
        }
    }

    private val tick = object : Runnable {
        override fun run() {
            val player = media ?: return
            if (isInfoSent) {
                send("position") {
                    put("seconds", player.currentPosition / 1000.0)
                    put("stalled", player.playbackState == MediaPlayer.STATE_BUFFERING)
                    put("playing", player.isPlaying)
                }
            }
            view?.updateTime()
            main.postDelayed(this, TICK_MS)
        }
    }

    private val resumeSpeed = Runnable { media?.setPlaybackSpeed(speed) }

    /** Catches up with a room without a jump: a little fast or slow until [seconds] are made up. */
    private fun nudge(player: ExoPlayer, seconds: Double) {
        val change = 0.05
        main.removeCallbacks(resumeSpeed)
        player.setPlaybackSpeed(speed * (1 + if (seconds > 0) change else -change).toFloat())
        main.postDelayed(resumeSpeed, (abs(seconds) / speed / change * 1000).toLong())
    }

    /** Rust uses the same indices for language preference, the menu and selection. */
    private fun trackGroups(groups: List<Tracks.Group>, type: Int): List<Tracks.Group> {
        val matching = groups.filter { it.type == type }
        if (type != C.TRACK_TYPE_AUDIO) return matching
        // Don't let a preferred but unplayable track displace a working one.
        // If none play, keep the list so Rust can distinguish this from silent media.
        return matching.filter { it.isSupported }.ifEmpty { matching }
    }

    /** Selects the [index]th track of a type, or turns subtitles off. */
    private fun select(player: ExoPlayer, type: Int, index: Int) {
        val group = trackGroups(player.currentTracks.groups, type).getOrNull(index)
        // An empty override disables playback, even if another audio track works.
        if (type == C.TRACK_TYPE_AUDIO && group?.isSupported != true) return
        val parameters = player.trackSelectionParameters.buildUpon()
            .clearOverridesOfType(type)
            .setTrackTypeDisabled(type, group == null)
        if (group != null) {
            val tracks = (0 until group.length).filter(group::isTrackSupported)
            parameters.setOverrideForType(TrackSelectionOverride(group.mediaTrackGroup, tracks))
        }
        player.trackSelectionParameters = parameters.build()
        if (type == C.TRACK_TYPE_TEXT && group == null) view?.showCues(emptyList())
    }

    private class Listener(val player: ExoPlayer, val uri: Uri) : MediaPlayer.Listener {
        private var firstError: PlaybackException? = null
        private val isCurrent get() = media === player

        override fun onPlaybackStateChanged(state: Int) {
            if (!isCurrent) return
            if (state == MediaPlayer.STATE_READY) sendInfo(player)
            if (state == MediaPlayer.STATE_ENDED) send("ended")
            view?.refresh()
        }

        override fun onPlayWhenReadyChanged(playWhenReady: Boolean, reason: Int) {
            if (!isCurrent) return
            val bySystem = reason == MediaPlayer.PLAY_WHEN_READY_CHANGE_REASON_AUDIO_FOCUS_LOSS ||
                reason == MediaPlayer.PLAY_WHEN_READY_CHANGE_REASON_AUDIO_BECOMING_NOISY
            if (bySystem && !playWhenReady) send("paused")
            view?.refresh()
        }

        override fun onCues(cues: CueGroup) {
            if (isCurrent) view?.showCues(cues.cues)
        }

        override fun onPlayerError(error: PlaybackException) {
            if (!isCurrent) return
            Log.w(TAG, "playback failed", error)
            if (error.errorCode == PlaybackException.ERROR_CODE_BEHIND_LIVE_WINDOW) {
                player.seekToDefaultPosition()
                player.prepare()
                return
            }
            // Addons often link to playlists whose address does not say so.
            if (error.errorCode == PlaybackException.ERROR_CODE_PARSING_CONTAINER_UNSUPPORTED &&
                firstError == null
            ) {
                firstError = error
                val playlist = MediaItem.Builder().setUri(uri).setMimeType(MimeTypes.APPLICATION_M3U8)
                player.setMediaItem(playlist.build())
                player.prepare()
                return
            }
            send("error") { put("reason", describe(firstError ?: error)) }
        }
    }

    private fun sendInfo(player: ExoPlayer) {
        if (isInfoSent) return
        val groups = player.currentTracks.groups
        val videos = groups.filter { it.type == C.TRACK_TYPE_VIDEO }
        if (videos.isNotEmpty() && videos.none(Tracks.Group::isSupported)) {
            val codec = videos.first().getTrackFormat(0).let { it.codecs ?: it.sampleMimeType }
            send("error") { put("reason", "this phone can't decode its video ($codec). Try another source") }
            return
        }
        isInfoSent = true
        val live = player.isCurrentMediaItemLive || player.duration == C.TIME_UNSET
        val size = player.videoSize
        send("info") {
            put("duration", if (live) 0.0 else player.duration / 1000.0)
            put("live", live)
            put("hasVideo", videos.isNotEmpty())
            put("width", size.width)
            put("height", size.height)
            put("audio", tracks(groups, C.TRACK_TYPE_AUDIO))
            put("subtitles", tracks(groups, C.TRACK_TYPE_TEXT))
        }
    }

    private fun tracks(groups: List<Tracks.Group>, type: Int) = JSONArray().apply {
        for (group in trackGroups(groups, type)) {
            val format = group.getTrackFormat(0)
            put(
                JSONObject()
                    .put("language", format.language.takeIf { it != C.LANGUAGE_UNDETERMINED } ?: "")
                    .put("title", format.label ?: "")
                    .put("codec", format.sampleMimeType ?: "")
                    .put("supported", group.isSupported),
            )
        }
    }

    private fun describe(error: PlaybackException): String {
        val status = generateSequence<Throwable>(error) { it.cause }
            .filterIsInstance<HttpDataSource.InvalidResponseCodeException>()
            .firstOrNull()
        return when {
            status != null -> "the server answered with error ${status.responseCode}"
            error.errorCode == PlaybackException.ERROR_CODE_PARSING_CONTAINER_UNSUPPORTED ->
                "this is not a video format Android can play"
            error.errorCode == PlaybackException.ERROR_CODE_IO_FILE_NOT_FOUND -> "the file is missing"
            error.errorCode in 2000..2999 -> "the server could not be reached"
            error.errorCode in 4000..4999 -> "this phone can't decode the video. Try another source"
            else -> error.cause?.message ?: error.errorCodeName
        }
    }

    /** A video must not go on where nobody sees it. */
    private fun observe(context: Context) {
        if (observesApp) return
        observesApp = true
        (context as Application).registerActivityLifecycleCallbacks(
            object : Application.ActivityLifecycleCallbacks {
                override fun onActivityStopped(activity: Activity) {
                    val player = media ?: return
                    if (activity.isChangingConfigurations || !player.playWhenReady) return
                    player.pause()
                    send("paused")
                }

                override fun onActivityCreated(activity: Activity, state: Bundle?) {}
                override fun onActivityStarted(activity: Activity) {}
                override fun onActivityResumed(activity: Activity) {}
                override fun onActivityPaused(activity: Activity) {}
                override fun onActivitySaveInstanceState(activity: Activity, state: Bundle) {}
                override fun onActivityDestroyed(activity: Activity) {}
            },
        )
    }

    /** Asks Rust for something a control stands for. */
    internal fun act(action: String, seconds: Double = 0.0) =
        send("act") { put("action", action).put("seconds", seconds) }

    private fun send(event: String, fill: JSONObject.() -> Unit = {}) {
        val message = JSONObject()
            .put("event", event)
            .put("session", session)
            .put("generation", generation)
        message.fill()
        nativeEvent(message.toString())
    }

    internal fun shown(view: PlayerView) {
        this.view = view
        media?.let(view::attach)
        view.refresh()
    }

    internal fun gone(view: PlayerView) {
        if (this.view !== view) return
        view.detach()
        this.view = null
    }
}
