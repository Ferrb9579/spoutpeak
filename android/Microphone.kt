package io.github.ferrb9579.spoutpeak

import android.Manifest
import android.app.Activity
import android.app.Application
import android.content.Context
import android.content.pm.PackageManager
import android.os.Bundle

/** Knows which activity is on screen; Incular's shell only hands out the application. */
class SpoutpeakApplication : Application() {
    override fun onCreate() {
        super.onCreate()
        registerActivityLifecycleCallbacks(Microphone)
    }
}

/** Asks for the microphone, for voice chat in a room. */
internal object Microphone : Application.ActivityLifecycleCallbacks {
    private var activity: Activity? = null
    private var answer: ((Boolean) -> Unit)? = null

    private fun isAllowed(context: Context) =
        context.checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED

    /** Calls [answer] at once when it is settled, else once Android's question is closed. */
    fun ask(context: Context, answer: (Boolean) -> Unit) {
        val activity = activity
        if (isAllowed(context) || activity == null) {
            answer(isAllowed(context))
            return
        }
        this.answer = answer
        activity.requestPermissions(arrayOf(Manifest.permission.RECORD_AUDIO), 1)
    }

    /** The question is an activity over this one, so its end brings this one back. */
    override fun onActivityResumed(activity: Activity) {
        this.activity = activity
        val answer = answer ?: return
        this.answer = null
        answer(isAllowed(activity))
    }

    override fun onActivityDestroyed(activity: Activity) {
        if (this.activity === activity) this.activity = null
    }

    override fun onActivityCreated(activity: Activity, state: Bundle?) {}
    override fun onActivityStarted(activity: Activity) {}
    override fun onActivityPaused(activity: Activity) {}
    override fun onActivityStopped(activity: Activity) {}
    override fun onActivitySaveInstanceState(activity: Activity, state: Bundle) {}
}
