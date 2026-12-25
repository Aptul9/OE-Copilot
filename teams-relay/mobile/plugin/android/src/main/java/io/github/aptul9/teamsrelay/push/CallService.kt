package io.github.aptul9.teamsrelay.push

import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.media.AudioManager
import android.media.AudioRecordingConfiguration
import android.os.Build
import android.os.IBinder
import android.util.Log
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat

// Keeps a call or a meeting of the web page going with the phone locked or another app on screen: Android silences the
// microphone of an app off the screen, and may freeze it, unless a service of this kind shows a notification. It starts
// as the app leaves the screen with the microphone in use, and ends when the app comes back or the microphone is let go.
class CallService : Service() {
    private val recording = object : AudioManager.AudioRecordingCallback() {
        override fun onRecordingConfigChanged(configs: List<AudioRecordingConfiguration>) {
            if (configs.isEmpty()) stopSelf()
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        getSystemService(AudioManager::class.java).registerAudioRecordingCallback(recording, null)
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        try {
            val type = if (Build.VERSION.SDK_INT >= 30) ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE else 0
            ServiceCompat.startForeground(this, Notices.ONGOING, Notices.ongoing(this), type)
        } catch (e: RuntimeException) {
            Log.w(TAG, "call not kept off the screen: ${e.javaClass.simpleName}")
            stopSelf()
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        getSystemService(AudioManager::class.java).unregisterAudioRecordingCallback(recording)
        super.onDestroy()
    }

    companion object {
        fun start(context: Context) {
            if (context.getSystemService(AudioManager::class.java).activeRecordingConfigurations.isEmpty()) return
            try {
                ContextCompat.startForegroundService(context, Intent(context, CallService::class.java))
            } catch (e: RuntimeException) {
                Log.w(TAG, "call not kept off the screen: ${e.javaClass.simpleName}")
            }
        }

        fun stop(context: Context) {
            context.stopService(Intent(context, CallService::class.java))
        }
    }
}
