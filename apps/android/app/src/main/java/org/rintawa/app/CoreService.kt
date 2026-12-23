package org.rintawa.app

import android.app.Service
import android.content.Intent
import android.net.Uri
import android.os.*
import org.json.JSONObject
import java.io.File
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit

internal object Native {
    init { System.loadLibrary("rintawa_android") }
    external fun call(root: String, request: String): String
}

internal fun command(op: String) = JSONObject().put("op", op)

internal fun Messenger.post(data: JSONObject, receiver: Messenger? = null) {
    send(Message.obtain().also {
        it.data = Bundle().apply { putString("json", data.toString()) }
        it.replyTo = receiver
    })
}

internal fun Message.payload() = JSONObject(data.getString("json")!!)

// Bound only by the app. The UI can be recreated without moving a Wasmtime
// store between threads, exposing paths to web content, or rerunning setup.
class CoreService : Service() {
    private val home by lazy { File(dataDir, "home") }
    private val options by lazy { getSharedPreferences("launcher", MODE_PRIVATE) }
    private val inbox = LinkedBlockingQueue<Pair<Messenger?, JSONObject>>()
    private val binder = Messenger(Handler(Looper.getMainLooper()) {
        inbox.offer(it.replyTo to it.payload())
    })
    private var client: Messenger? = null
    private var running = false
    private var current = defaultEntry
    private val selected: String
        get() = options.getString("entry", null)?.takeIf { it in entryNames } ?: defaultEntry

    override fun onBind(intent: Intent) = binder.binder

    override fun onCreate() {
        super.onCreate()
        android.system.Os.setenv("TMPDIR", cacheDir.path, true)
        android.system.Os.setenv("HOME", dataDir.canonicalPath, true)
        Thread(null, { loop() }, "Rintawa", 8L * 1024 * 1024).start()
    }

    override fun onDestroy() {
        inbox.offer(null to command("dispose"))
        super.onDestroy()
    }

    private fun emit(data: JSONObject) {
        try { client?.post(data) } catch (_: RemoteException) { client = null }
    }

    private fun status(text: String, busy: Boolean = false, launcher: Boolean = false) {
        emit(JSONObject().put("status", text).put("busy", busy).put("launcher", launcher).put("running", running))
    }

    private fun invoke(request: JSONObject): JSONObject {
        val reply = JSONObject(Native.call(home.path, request.toString()))
        if (reply.has("log")) emit(JSONObject().put("log", reply.getJSONArray("log")))
        if (reply.optBoolean("fatal")) android.os.Process.killProcess(android.os.Process.myPid())
        if (reply.has("error")) throw IllegalStateException(reply.getString("error"))
        return reply
    }

    private fun loop() {
        var delay = 0L
        while (true) {
            val item = if (running) inbox.poll(delay, TimeUnit.MILLISECONDS) else inbox.take()
            try {
                if (item == null) {
                    val poll = invoke(command("poll"))
                    delay = poll.getLong("delay")
                    val events = poll.getJSONArray("events")
                    for (i in 0 until events.length()) event(events.getJSONObject(i))
                    continue
                }
                if (item.second.getString("op") == "dispose") {
                    if (running) runCatching { invoke(command("stop")) }
                    return
                }
                client = item.first
                handle(item.second)
                delay = 0
            } catch (failure: Exception) {
                if (item == null && running) {
                    runCatching { invoke(command("stop")) }.onSuccess { running = false }
                    delay = 250
                }
                if (!home.exists()) emit(JSONObject().put("canSetup", !assets.list("kit").isNullOrEmpty()))
                val detail = failure.message.orEmpty().take(2048)
                emit(JSONObject().put("error", detail).put("running", running))
            }
        }
    }

    private fun event(event: JSONObject) {
        when {
            event.has("port") -> {
                val endpoint = Uri.Builder().scheme("http").encodedAuthority("127.0.0.1:" + event.getInt("port"))
                    .path("/").fragment(if (event.isNull("fragment")) null else event.getString("fragment")).build()
                status("Interface ready")
                emit(JSONObject().put("address", endpoint.toString()).put("frontend", current))
            }
            event.has("entry") -> {
                choose(event.getString("entry"))
                if (event.getBoolean("restart")) { stop(); start() }
            }
            event.has("stop") -> stop()
        }
    }

    private fun choose(entry: String) {
        require(entry in entryNames)
        check(options.edit().putString("entry", entry).commit())
        emit(JSONObject().put("entry", entry))
    }

    private fun start() {
        if (running) return
        current = selected
        status("Starting Core", true)
        val started = invoke(command("start").put("entry", current).put("entries", JSONObject(entryNames)))
        running = true
        val hasShell = started.getBoolean("shell")
        val visible = hasShell && current in frontends
        status(if (visible) "Waiting for interface" else "Core running", launcher = !visible)
    }

    private fun stop() {
        status("Stopping Core", true)
        invoke(command("stop"))
        running = false
        status("Core stopped", launcher = true)
        emit(invoke(command("list")))
    }

    private fun setup() {
        if (home.exists() || assets.list("kit").isNullOrEmpty()) return
        status("Installing bundled extensions", true)
        val kit = File(cacheDir, "bundled")
        check(kit.isDirectory || kit.mkdir())
        try {
            for (name in assets.list("kit")!!) {
                assets.open("kit/$name").use { input ->
                    File(kit, name).outputStream().use { input.copyTo(it) }
                }
            }
            invoke(command("provision").put("kit", kit.path))
        } finally {
            kit.deleteRecursively()
        }
    }

    private fun handle(request: JSONObject) {
        when (request.getString("op")) {
            "connect" -> {
                emit(JSONObject().put("entry", selected))
                if (running) {
                    status("Core running", launcher = true)
                    invoke(command("reopen"))
                    return
                }
                if (!request.getBoolean("recovery")) setup()
                if (home.exists()) {
                    val list = invoke(command("list"))
                    emit(list)
                    if (!request.getBoolean("recovery") && list.getJSONArray("items").length() > 0) {
                        start()
                        return
                    }
                }
                status("Core stopped", launcher = true)
                emit(JSONObject().put("canSetup", !home.exists() && !assets.list("kit").isNullOrEmpty()))
            }
            "empty" -> {
                emit(invoke(command("list")))
                emit(JSONObject().put("canSetup", false))
                status("Core stopped", launcher = true)
            }
            "setup" -> { setup(); emit(JSONObject().put("canSetup", false)); emit(invoke(command("list"))); start() }
            "choose" -> choose(request.getString("entry"))
            "start" -> start()
            "stop" -> stop()
            "reopen" -> {
                if (current !in frontends) current = defaultEntry
                invoke(command("reopen"))
            }
            "file" -> {
                check(!running)
                val uri = Uri.parse(request.getString("uri"))
                require(uri.scheme == "content")
                status("Checking RTW", true)
                val file = File.createTempFile("import-", ".rtw", cacheDir)
                try {
                    contentResolver.openInputStream(uri)!!.use { input ->
                        file.outputStream().use { input.copyTo(it) }
                    }
                    val result = invoke(command("import").put("path", file.path))
                    emit(JSONObject().put("canSetup", false))
                    status("Added to library")
                    emit(result)
                } finally { file.delete() }
            }
            "select", "enable", "permission" -> {
                status("Saving changes", true)
                emit(invoke(request))
                status("Changes saved")
            }
        }
    }
}
