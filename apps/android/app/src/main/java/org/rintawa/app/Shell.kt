package org.rintawa.app

import android.annotation.SuppressLint
import android.net.Uri
import android.view.ViewGroup.LayoutParams
import android.webkit.WebView
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.viewinterop.AndroidView

internal class Frontend(
    val id: String,
    val title: String,
    val external: Boolean = false,
    val open: @Composable (Uri, () -> Unit, (String) -> Unit) -> Unit
)

internal const val HEADLESS = "headless"
internal val frontends = webFrontends.associateBy { it.id }
internal val entryNames = frontends.mapValues { it.value.title } + (HEADLESS to "No window")
internal val defaultEntry = entryNames.keys.first()

// This document comes only from the APK. It has no network, filesystem or
// native bridge and never shares a navigation stack with a running shell.
@SuppressLint("SetJavaScriptEnabled")
@Composable
internal fun LoadingLogo() {
    AndroidView(
        modifier = Modifier.fillMaxSize(),
        factory = { context ->
            WebView(context).apply {
                layoutParams = LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT)
                setBackgroundColor(0xff100e19.toInt())
                settings.blockNetworkLoads = true
                settings.allowFileAccess = false
                settings.allowContentAccess = false
                settings.javaScriptEnabled = true
                val html = context.assets.open("loading.html").bufferedReader().use { it.readText() }
                loadDataWithBaseURL(null, html, "text/html", "utf-8", null)
            }
        },
        onRelease = { it.destroy() }
    )
}
