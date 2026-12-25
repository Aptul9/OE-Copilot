package io.github.aptul9.teamsrelay.push

import android.Manifest
import android.app.Activity
import android.app.AlertDialog
import android.app.DownloadManager
import android.app.NotificationManager
import android.content.ActivityNotFoundException
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.util.Log
import android.view.View
import android.view.ViewGroup
import android.webkit.CookieManager
import android.webkit.URLUtil
import android.webkit.WebView
import android.widget.Toast
import androidx.appcompat.app.AppCompatActivity
import androidx.lifecycle.Lifecycle
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.io.File
import java.util.concurrent.CompletableFuture

// the account a tapped notification opens, in the intent that starts the app
const val EXTRA_ACC = "io.github.aptul9.teamsrelay.acc"

// the launcher shortcut Change server (Shortcuts.kt): the start page shows its form instead of opening the server
const val ACTION_CHANGE_SERVER = "io.github.aptul9.teamsrelay.CHANGE_SERVER"

// Answer on the notification of a ringing call (Notices.kt): the call to take, by its account (EXTRA_ACC) and when it
// started ringing (EXTRA_SINCE, ms, as the relay sends it)
const val ACTION_ANSWER = "io.github.aptul9.teamsrelay.ANSWER"
const val EXTRA_SINCE = "io.github.aptul9.teamsrelay.since"

@InvokeArg
class RelayArgs {
    lateinit var origin: String
    // the address of the start page itself, where the shortcut Change server brings the window back
    var page: String? = null
}

// The window's side of the notifications. The bundled start page, the only page allowed to call it, hands over the
// address of the relay (relay) and asks what started the app (opened): the account of a tapped notification, or the
// launcher shortcut Change server. While the app runs, a tapped notification opens its account in the window at once,
// and the shortcut brings back the start page with its form. Answer on a ringing call stops the ringtone, has the
// relay take the call, and opens its account on the sound of the call once the relay took it (call=1). While the app
// is on screen, a sign-in or a sign-out in its web page registers the phone or has it forgotten within WATCH_MS: a
// page of the server cannot call the app. Asked at first start: the notification permission (Android 13 and later)
// and the microphone, which the WebView asks Android for when a call answered in the app takes it; once, on Android 14
// and later, the full-screen notifications a call rings with over the lock screen.
@TauriPlugin
class PushPlugin(private val activity: Activity) : Plugin(activity) {
    private var webView: WebView? = null
    private var opened = 0
    private var change = false
    private var startPage = ""
    private val main = Handler(Looper.getMainLooper())
    // the activity on screen: Android may create it again (a change of font or display size), with a WebView of its own
    private var shown: Activity? = null
    // the session cookie of the web page as last seen: a new value is a sign-in, even under the same name
    private var session = ""
    // Answer on a call notification started the app: whether the relay took the answer, which the start page waits for
    private var answering: CompletableFuture<Boolean>? = null

    private val watch = object : Runnable {
        override fun run() {
            val now = Registration.session()
            if (now != session) Registration.sync()
            session = now
            main.postDelayed(this, WATCH_MS)
        }
    }

    override fun load(webView: WebView) {
        this.webView = webView
        Core.load(activity)
        // The web app reads the open chat only while its window has the focus (app/src/lib/in-use.ts), as a page in
        // Chrome has it once shown; a WebView has none until it is touched
        webView.requestFocus()
        webView.setDownloadListener { url, agent, disposition, type, _ -> download(url, agent, disposition, type) }
        Notices.channels(activity)
        Shortcuts.publish(activity)
        // Tauri registers the plugin once the activity has resumed, and calls no onResume for it then
        if ((activity as? AppCompatActivity)?.lifecycle?.currentState?.isAtLeast(Lifecycle.State.RESUMED) == true) startWatch()
        // a task Android brings back from the recent apps comes with the intent that first started it: not asked again
        val intent = activity.intent?.takeIf { (it.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) == 0 }
        opened = accountOf(intent)
        change = intent?.action == ACTION_CHANGE_SERVER
        if (intent != null && intent.action == ACTION_ANSWER && opened > 0) answering = answer(opened, intent.getLongExtra(EXTRA_SINCE, 0L))
        // asked now, so that the first call answered in the app does not wait for the microphone prompt
        val wanted = listOfNotNull(if (Build.VERSION.SDK_INT >= 33) Manifest.permission.POST_NOTIFICATIONS else null, Manifest.permission.RECORD_AUDIO)
            .filter { activity.checkSelfPermission(it) != PackageManager.PERMISSION_GRANTED }
        if (wanted.isNotEmpty()) activity.requestPermissions(wanted.toTypedArray(), 7301)
        askFullScreen()
        Registration.sync()
    }

    // A file of the relay the web page downloads: the WebView hands it over and does nothing by itself. Android saves it
    // among the downloads, with the session of the page, and says so in a notification of its own that opens it.
    private fun download(url: String, agent: String?, disposition: String?, type: String?) {
        val origin = Core.relay()
        if (origin.isEmpty() || !url.startsWith("$origin/")) return
        val uri = Uri.parse(url)
        val name = (uri.getQueryParameter("name") ?: URLUtil.guessFileName(url, disposition, type)).replace(Regex("[/\\\\:*?\"<>|\\p{Cntrl}]"), "_")
        try {
            val request = DownloadManager.Request(uri)
                .setTitle(name)
                .setNotificationVisibility(DownloadManager.Request.VISIBILITY_VISIBLE_NOTIFY_COMPLETED)
            CookieManager.getInstance().getCookie(url)?.let { request.addRequestHeader("Cookie", it) }
            agent?.let { request.addRequestHeader("User-Agent", it) }
            // before Android 10 the shared folder asks for a permission the app does not have
            if (Build.VERSION.SDK_INT >= 29) request.setDestinationInExternalPublicDir(Environment.DIRECTORY_DOWNLOADS, name)
            else request.setDestinationInExternalFilesDir(activity, Environment.DIRECTORY_DOWNLOADS, name)
            activity.getSystemService(DownloadManager::class.java).enqueue(request)
            Toast.makeText(activity, "Downloading $name", Toast.LENGTH_SHORT).show()
        } catch (e: RuntimeException) {
            Log.w(TAG, "download not started: ${e.javaClass.simpleName}")
            Toast.makeText(activity, "The file could not be downloaded", Toast.LENGTH_LONG).show()
        }
    }

    // Android 14 and later let only calling and alarm apps ring full screen over the lock screen (CallActivity) unless
    // the user allows it on its settings screen: asked once, a call rings as a heads-up notification meanwhile
    private fun askFullScreen() {
        if (Build.VERSION.SDK_INT < 34) return
        val allowed = activity.getSystemService(NotificationManager::class.java).canUseFullScreenIntent()
        Log.i(TAG, "full-screen calls ${if (allowed) "allowed" else "not allowed"}")
        if (allowed || !File(activity.noBackupFilesDir, "asked-full-screen").createNewFile()) return
        val app = Uri.parse("package:${activity.packageName}")
        AlertDialog.Builder(activity)
            .setTitle("Calls on the lock screen")
            .setMessage("A Teams call rings full screen, over the lock screen too, once TeamsRelay may show full-screen notifications.")
            .setPositiveButton("Allow") { _, _ ->
                try {
                    activity.startActivity(Intent(Settings.ACTION_MANAGE_APP_USE_FULL_SCREEN_INTENT, app))
                } catch (e: ActivityNotFoundException) {
                    activity.startActivity(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, app))
                }
            }
            .setNegativeButton("Not now", null)
            .show()
    }

    override fun onNewIntent(intent: Intent) {
        if (intent.action == ACTION_CHANGE_SERVER) {
            change = true
            // a load of its own each time, not a jump to #change on the same page: an open still under way (a server
            // that does not answer) stops, and the form shows
            val page = "$startPage?change=${System.currentTimeMillis()}#change"
            if (startPage.isNotEmpty()) liveWebView()?.let { w -> w.post { w.loadUrl(page) } }
            return
        }
        val acc = accountOf(intent)
        val origin = Core.relay()
        if (acc <= 0 || origin.isEmpty()) return
        if (intent.action == ACTION_ANSWER) {
            answer(acc, intent.getLongExtra(EXTRA_SINCE, 0L)).whenComplete { took, _ ->
                main.post { liveWebView()?.loadUrl("$origin/?a=$acc" + if (took == true) "&call=1" else "") }
            }
            return
        }
        liveWebView()?.let { w -> w.post { w.loadUrl("$origin/?a=$acc") } }
    }

    override fun onResume(activity: AppCompatActivity) {
        shown = activity
        CallService.stop(activity)
        Registration.sync()
        startWatch()
    }

    override fun onPause(activity: AppCompatActivity) {
        main.removeCallbacks(watch)
        CallService.start(activity)
    }

    @Command
    fun relay(invoke: Invoke) {
        val args = invoke.parseArgs(RelayArgs::class.java)
        if (!args.page.isNullOrEmpty()) startPage = args.page ?: ""
        // another server: the previous one forgets this phone
        Core.useRelay(args.origin)
        Registration.sync()
        invoke.resolve()
    }

    @Command
    fun opened(invoke: Invoke) {
        val ret = JSObject()
        ret.put("acc", opened)
        ret.put("change", change)
        opened = 0
        change = false
        val pending = answering
        answering = null
        if (pending == null) {
            invoke.resolve(ret)
            return
        }
        // started by Answer: the start page opens the account once the relay answered, on the sound of the call when
        // the relay took it
        pending.whenComplete { took, _ ->
            ret.put("call", took == true)
            invoke.resolve(ret)
        }
    }

    private fun accountOf(intent: Intent?): Int = intent?.getIntExtra(EXTRA_ACC, 0) ?: 0

    // Answer on the notification of a ringing call, as Answer on the notification of the web app (public/sw.js): the
    // ringtone stops, and the relay gets the answer with the session cookie of the web page, off the main thread; its
    // agent clicks Accept in Teams
    private fun answer(acc: Int, since: Long): CompletableFuture<Boolean> {
        Notices.stopRing(activity, acc, since)
        val origin = Core.relay()
        val cookies = Registration.cookies(origin)
        return CompletableFuture.supplyAsync { Core.answer(origin, cookies, acc, since) }
    }

    private fun startWatch() {
        session = Registration.session()
        main.removeCallbacks(watch)
        main.postDelayed(watch, WATCH_MS)
    }

    // The WebView of the activity on screen, looked up when used: the one of an activity created again appears only
    // after its first onResume
    private fun liveWebView(): WebView? = shown?.window?.decorView?.let { webViewIn(it) } ?: webView

    private fun webViewIn(v: View): WebView? =
        when (v) {
            is WebView -> v
            is ViewGroup -> (0 until v.childCount).firstNotNullOfOrNull { webViewIn(v.getChildAt(it)) }
            else -> null
        }

    companion object {
        private const val WATCH_MS = 10_000L
    }
}
