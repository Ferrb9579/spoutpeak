package io.github.ferrb9579.spoutpeak

import android.content.Context
import android.hardware.display.DisplayManager
import android.os.Build
import android.os.PowerManager
import android.os.SystemClock
import android.provider.Settings
import android.util.Log
import android.view.Display
import androidx.media3.common.C
import androidx.media3.common.Format
import androidx.media3.common.MimeTypes
import androidx.media3.common.util.UnstableApi

/**
 * Finds out whether the screen really shows HDR, which means going brighter than white for it.
 *
 * Asking is not enough: a OnePlus CPH2717 names HDR10 and a range of 8 times white, yet never gets
 * brighter, and HDR looks dark on it. So the first HDR video goes straight to the screen, and if
 * that does not react the app converts HDR from then on.
 */
@UnstableApi
internal class HdrScreen(context: Context) {
    private val context = context.applicationContext
    private val display = context.getSystemService(DisplayManager::class.java).getDisplay(Display.DEFAULT_DISPLAY)
    private val memory = this.context.getSharedPreferences("hdr", Context.MODE_PRIVATE)
    private var since = 0L

    init {
        // An update of the phone may change how its screen behaves.
        if (memory.getString(SYSTEM, null) != Build.FINGERPRINT) {
            memory.edit().clear().putString(SYSTEM, Build.FINGERPRINT).apply()
        }
    }

    /** Whether [format] may go straight to the screen. Before Android 14 there is no way to tell. */
    fun isWorthTrying(format: Format?): Boolean {
        if (Build.VERSION.SDK_INT < 34 || display == null || hasFailedNow || !memory.getBoolean(WORKS, true)) return false
        val kind = when {
            format?.sampleMimeType == MimeTypes.VIDEO_DOLBY_VISION -> Display.HdrCapabilities.HDR_TYPE_DOLBY_VISION
            format?.colorInfo?.colorTransfer == C.COLOR_TRANSFER_HLG -> Display.HdrCapabilities.HDR_TYPE_HLG
            else -> Display.HdrCapabilities.HDR_TYPE_HDR10
        }
        return kind in display.mode.supportedHdrTypes && display.isHdrSdrRatioAvailable
    }

    /** Call this regularly while HDR goes straight to the screen. True once the screen did not react. */
    fun hasFailed(): Boolean {
        if (Build.VERSION.SDK_INT < 34 || display == null || memory.getBoolean(WORKS, false)) return false
        if (display.hdrSdrRatio > 1.1f) {
            Log.i(TAG, "the screen shows HDR")
            memory.edit().putBoolean(WORKS, true).apply()
            return false
        }
        val now = SystemClock.elapsedRealtime()
        if (since == 0L) since = now
        if (now - since < PATIENCE_MS) return false
        Log.i(TAG, "the screen does not get brighter for HDR, so it is converted")
        hasFailedNow = true
        if (!hasNoRoom()) memory.edit().putBoolean(WORKS, false).apply()
        return true
    }

    /** A screen that saves power or is already near its brightest can't show what it is able to. */
    private fun hasNoRoom() = context.getSystemService(PowerManager::class.java).isPowerSaveMode ||
        Settings.System.getInt(context.contentResolver, Settings.System.SCREEN_BRIGHTNESS, 0) > 200

    private companion object {
        const val TAG = "Spoutpeak"
        const val SYSTEM = "system"
        const val WORKS = "works"
        const val PATIENCE_MS = 3000L

        /** Until the app is started again. */
        var hasFailedNow = false
    }
}
