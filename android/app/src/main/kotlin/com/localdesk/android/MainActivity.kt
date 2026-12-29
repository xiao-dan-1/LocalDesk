package com.localdesk.android

import android.content.Intent
import android.os.Bundle
import android.view.KeyEvent
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.viewModels
import androidx.compose.runtime.getValue
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.initializer
import androidx.lifecycle.viewmodel.viewModelFactory
import com.localdesk.android.storage.*
import com.localdesk.android.ui.*
import java.io.File

class MainActivity : ComponentActivity() {
    private val model by viewModels<LocalDeskViewModel> {
        viewModelFactory {
            initializer {
                val store = EncryptedKnownHostStore(
                    AtomicFileByteStore(File(noBackupFilesDir, "known_hosts.enc")),
                    AndroidKeystoreSecretBox(),
                )
                LocalDeskViewModel(store)
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        consumeLink(intent, savedInstanceState == null)
        enableEdgeToEdge()
        setContent {
            LocalDeskTheme {
                val desktop by model.desktop.collectAsStateWithLifecycle()
                desktop?.let { ViewerScreen(it, window, model::disconnect) } ?: ConnectScreen(model)
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        consumeLink(intent, true)
    }

    private fun consumeLink(intent: Intent, fresh: Boolean) {
        if (intent.action != Intent.ACTION_VIEW) return
        try {
            if (fresh && intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY == 0) {
                intent.dataString?.let { model.importPairingUri(it) }
            }
        } finally {
            intent.data = null
            setIntent(Intent(Intent.ACTION_MAIN))
        }
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        if (event.deviceId != -1 && model.desktop.value?.hardware(keyCode, true) == true) return true
        return super.onKeyDown(keyCode, event)
    }

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean {
        if (event.deviceId != -1 && model.desktop.value?.hardware(keyCode, false) == true) return true
        return super.onKeyUp(keyCode, event)
    }

    override fun onStart() {
        super.onStart()
        model.start()
    }

    override fun onStop() {
        model.stop(isChangingConfigurations)
        super.onStop()
    }
}
