package com.localdesk.android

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
        enableEdgeToEdge()
        setContent {
            LocalDeskTheme {
                val desktop by model.desktop.collectAsStateWithLifecycle()
                desktop?.let { ViewerScreen(it, window, model::disconnect) } ?: ConnectScreen(model)
            }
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
