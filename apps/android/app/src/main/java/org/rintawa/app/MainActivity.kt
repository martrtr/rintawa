package org.rintawa.app

import android.app.Application
import android.content.*
import android.net.Uri
import android.os.*
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.SystemBarStyle
import androidx.activity.viewModels
import androidx.compose.foundation.layout.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.lifecycle.AndroidViewModel
import org.json.JSONArray
import org.json.JSONObject

private const val RECOVERY = "org.rintawa.LAUNCHER"

class MainActivity : ComponentActivity() {
    private val model by viewModels<LauncherModel>()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge(SystemBarStyle.dark(0), SystemBarStyle.dark(0))
        model.connect(intent.action == RECOVERY)
        setContent {
            MaterialTheme(colorScheme = darkColorScheme(
                primary = Color(0xffd8b4ed), onPrimary = Color(0xff321943),
                secondaryContainer = Color(0xff35293e), onSecondaryContainer = Color(0xffefdafa),
                surface = Color(0xff100f14), surfaceContainer = Color(0xff1d1a22),
            )) {
                Surface(Modifier.fillMaxSize()) {
                    Box(Modifier.windowInsetsPadding(WindowInsets.safeDrawing)) {
                        val endpoint = model.endpoint
                        if (endpoint != null) {
                            BackHandler(enabled = !model.showLauncher) { model.showLauncher = true }
                            model.activeFrontend?.let { frontend ->
                                frontend.open(endpoint, {
                                    model.loading = false
                                    if (frontend.external) model.endpoint = null
                                }, { reason -> model.endpoint = null; model.failed(reason) })
                            }
                        }
                        if (model.loading) {
                            LoadingLogo()
                            BackHandler { model.loading = false; model.showLauncher = true }
                            LaunchedEffect(Unit) {
                                kotlinx.coroutines.delay(30_000)
                                model.loading = false
                            }
                        } else if (endpoint == null || model.showLauncher) {
                            BackHandler(enabled = endpoint != null) { model.showLauncher = false }
                            LauncherScreen(model)
                        }
                    }
                }

            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        if (intent.action == RECOVERY) model.loading = false
        model.showLauncher = intent.action == RECOVERY || model.endpoint == null
    }
}

class LauncherModel(app: Application) : AndroidViewModel(app), ServiceConnection {
    var loading by mutableStateOf(false)
    var running by mutableStateOf(false)
    var busy by mutableStateOf(true)
    var showLauncher by mutableStateOf(false)
    var canSetup by mutableStateOf(false)
    var status by mutableStateOf("Connecting")
    var entry by mutableStateOf(defaultEntry)
    var endpoint by mutableStateOf<Uri?>(null)
    internal var activeFrontend by mutableStateOf<Frontend?>(null)
    var items by mutableStateOf(JSONArray())
    var imported by mutableStateOf<String?>(null)
    var error by mutableStateOf<String?>(null)
    val log = mutableStateListOf<String>()
    private var connected = false
    private var recovery = false
    private var service: Messenger? = null

    private val receiver = Messenger(Handler(Looper.getMainLooper()) {
        val data = it.payload()
        data.optJSONArray("log")?.let { lines -> repeat(lines.length()) { i -> record(lines.getString(i)) } }
        if (data.has("running")) {
            running = data.getBoolean("running")
            if (!running) endpoint = null
        }
        if (data.has("entry")) entry = data.getString("entry")
        if (data.has("canSetup")) canSetup = data.getBoolean("canSetup")
        if (data.has("items")) items = data.getJSONArray("items")
        if (data.has("status")) {
            busy = data.getBoolean("busy")
            status = data.getString("status")
            if (data.optBoolean("launcher")) loading = false
            record(status)
        }
        if (data.has("error")) failed(data.getString("error"))
        if (data.has("address")) {
            activeFrontend = frontends[data.getString("frontend")]
            if (activeFrontend != null) {
                endpoint = Uri.parse(data.getString("address"))
                showLauncher = false
            }
        }
        if (data.optString("content") == "rintawa.extension@1") imported = data.getString("digest")
        true
    })

    fun connect(recovery: Boolean) {
        if (connected) return
        this.recovery = recovery
        loading = !recovery
        val app = getApplication<Application>()
        connected = app.bindService(Intent(app, CoreService::class.java), this, Context.BIND_AUTO_CREATE)
        if (!connected) failed("Could not connect to Core")
    }

    override fun onServiceConnected(name: ComponentName, binder: IBinder) {
        service = Messenger(binder)
        send(command("connect").put("recovery", recovery))
    }

    override fun onServiceDisconnected(name: ComponentName) {
        service = null
        recovery = true
        endpoint = null
        running = false
        failed("Core process stopped unexpectedly")
    }

    override fun onCleared() {
        if (connected) getApplication<Application>().unbindService(this)
    }

    private fun record(text: String) {
        if (log.size >= 100) log.removeAt(0)
        log.add(text)
    }

    fun failed(reason: String) {
        showLauncher = true
        loading = false
        busy = false
        error = reason
        record(reason)
    }

    fun send(request: JSONObject) {
        error = null
        when (request.getString("op")) {
            "start", "setup" -> loading = true
            "reopen" -> { endpoint = null; loading = true }
        }
        try { service?.post(request, receiver) ?: failed("Core disconnected") }
        catch (_: RemoteException) { failed("Core disconnected") }
    }
}
