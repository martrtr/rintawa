package org.rintawa.app

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Image
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import org.json.JSONObject

@Composable
internal fun LauncherScreen(model: LauncherModel) {
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        if (uri != null) model.send(command("file").put("uri", uri.toString()))
    }
    var stopping by remember { mutableStateOf(false) }
    var logs by remember { mutableStateOf(false) }
    var extensions by remember { mutableStateOf(false) }
    val offline = !model.running && !model.busy
    val colors = MaterialTheme.colorScheme
    Surface(Modifier.fillMaxSize()) {
        Column(Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(20.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Image(painterResource(R.drawable.ic_rintawa), null, Modifier.size(52.dp))
                Spacer(Modifier.width(14.dp))
                Column {
                    Text("Rintawa", style = MaterialTheme.typography.headlineMedium, fontWeight = FontWeight.SemiBold)
                    Text("Android launcher", color = colors.onSurfaceVariant)
                }
            }
            Card(Modifier.fillMaxWidth(), shape = RoundedCornerShape(22.dp)) {
                Column(Modifier.padding(18.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    Text(model.status, color = colors.primary, style = MaterialTheme.typography.titleMedium)
                    if (model.busy) LinearProgressIndicator(Modifier.fillMaxWidth())
                    model.error?.let { Text(it, color = colors.error) }
                    if (!model.busy) {
                        if (model.canSetup) {
                            Button({ model.send(command("setup")) }, Modifier.fillMaxWidth()) {
                                Text("Install recommended extensions")
                            }
                            OutlinedButton({ model.send(command("empty")) }, Modifier.fillMaxWidth()) {
                                Text("Start with an empty library")
                            }
                        }
                        if (model.running) {
                            if (model.endpoint != null && model.error == null) {
                                Button({ model.showLauncher = false }, Modifier.fillMaxWidth()) { Text("Return to Rintawa") }
                            } else {
                                Button({ model.send(command("reopen")) }, Modifier.fillMaxWidth()) { Text("Reopen interface") }
                            }
                            OutlinedButton({ stopping = true }, Modifier.fillMaxWidth()) { Text("Stop Core") }
                        } else {
                            Button({ model.send(command("start")) }, Modifier.fillMaxWidth(), enabled = !model.canSetup) {
                                Text("Start Core")
                            }
                        }
                    }
                }
            }
            if (model.running || model.items.length() > 0) {
                Text("Interface on next launch", style = MaterialTheme.typography.titleMedium)
                var expanded by remember { mutableStateOf(false) }
                Column {
                    entryNames.entries.forEachIndexed { index, (id, title) ->
                        if (index < 2 || expanded || model.entry == id) {
                            Row(Modifier.fillMaxWidth().clickable(enabled = !model.busy) {
                                model.send(command("choose").put("entry", id))
                            }.padding(vertical = 12.dp), verticalAlignment = Alignment.CenterVertically) {
                                RadioButton(selected = model.entry == id, onClick = null)
                                Spacer(Modifier.width(12.dp))
                                Text(title)
                            }
                        }
                    }
                    if (entryNames.keys.drop(2).any { it != model.entry }) {
                        TextButton({ expanded = !expanded }) { Text(if (expanded) "Less" else "More options") }
                    }
                }
            }
            HorizontalDivider()
            if (model.running) Text("Stop Core to manage extensions and permissions.", color = colors.onSurfaceVariant)
            OutlinedButton({ picker.launch(arrayOf("*/*")) }, Modifier.fillMaxWidth(), enabled = offline && !model.canSetup) {
                Text("Import .rtw")
            }
            if (offline && model.items.length() > 0) {
                OutlinedButton({ extensions = !extensions }, Modifier.fillMaxWidth()) {
                    Text("Extensions and permissions · ${model.items.length()}")
                }
                if (extensions) repeat(model.items.length()) { index ->
                    val item = model.items.getJSONObject(index)
                    key(item.getString("digest")) { Extension(item, model::send) }
                }
            }
            TextButton({ logs = !logs }) { Text(if (logs) "Hide log" else "Show log") }
            if (logs) SelectionContainer {
                Text(model.log.joinToString("\n"), fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
            }
        }
    }
    model.imported?.let { digest ->
        AlertDialog(onDismissRequest = { model.imported = null }, title = { Text("Extension added to library") },
            text = { Text("Select this build in General? This replaces any current selection for the same ID. It stays disabled until you review permissions and enable it.\n\n$digest") },
            confirmButton = { TextButton({
                model.imported = null
                extensions = true
                model.send(command("select").put("digest", digest))
            }) { Text("Select build") } },
            dismissButton = { TextButton({ model.imported = null }) { Text("Library only") } })
    }
    if (stopping) AlertDialog(onDismissRequest = { stopping = false },
        title = { Text("Stop Core and all running worlds?") },
        confirmButton = { TextButton({ stopping = false; model.send(command("stop")) }) { Text("Stop") } },
        dismissButton = { TextButton({ stopping = false }) { Text("Cancel") } })
}

@Composable
private fun Extension(item: JSONObject, send: (JSONObject) -> Unit) {
    var open by remember { mutableStateOf(false) }
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(14.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text(item.getString("name"), Modifier.weight(1f).clickable { open = !open }.padding(vertical = 12.dp),
                    style = MaterialTheme.typography.titleMedium)
                Switch(checked = item.getBoolean("enabled"), onCheckedChange = {
                    send(command("enable").put("subject", item.getString("subject")).put("enabled", it))
                })
            }
            TextButton({ open = !open }) { Text(if (open) "Hide permissions" else "Review permissions") }
            if (open) {
                Text(item.getString("digest"), style = MaterialTheme.typography.bodySmall)
                val rights = item.getJSONArray("permissions")
                repeat(rights.length()) { i ->
                    val p = rights.getJSONObject(i)
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Checkbox(checked = p.getBoolean("grant"), onCheckedChange = {
                            send(command("permission").put("instance", item.getString("instance"))
                                .put("permission", p.getString("permission")).put("component", p.getString("component")).put("grant", it))
                        })
                        Text(p.getString("component") + " · " + p.getString("permission"), style = MaterialTheme.typography.bodySmall)
                    }
                }
            }
        }
    }
}
