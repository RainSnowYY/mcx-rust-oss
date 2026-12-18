package com.mcx.mobile

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.viewModels
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.core.content.ContextCompat
import com.mcx.mobile.ui.MainScreen
import com.mcx.mobile.ui.MainViewModel
import com.mcx.mobile.ui.SettingsScreen
import com.mcx.mobile.ui.theme.McxTheme

class MainActivity : ComponentActivity() {
    private val vm: MainViewModel by viewModels()

    private val notifPermLauncher = registerForActivityResult(
        ActivityResultContracts.RequestPermission()
    ) { /* Optional keep-alive notification permission */ }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            val granted = ContextCompat.checkSelfPermission(
                this,
                Manifest.permission.POST_NOTIFICATIONS
            ) == PackageManager.PERMISSION_GRANTED
            if (!granted) {
                notifPermLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
            }
        }
        setContent {
            McxTheme {
                val ui by vm.ui.collectAsState()
                if (ui.showSettings) {
                    SettingsScreen(
                        settings = ui.settings,
                        testingHealth = ui.testingHealth,
                        healthResult = ui.healthResult,
                        onTestHealth = vm::testRemoteHealth,
                        onSave = vm::saveSettings,
                        onBack = vm::closeSettings
                    )
                } else {
                    MainScreen(
                        ui = ui,
                        onSwitchMode = vm::switchMode,
                        onOpenSessions = vm::openSessions,
                        onDismissSessions = vm::dismissSessions,
                        onResumeSession = vm::resumeSession,
                        onStartNewSession = vm::startNewSession,
                        onOpenSettings = vm::openSettings,
                        onAddAttachments = vm::addAttachments,
                        onRemoveAttachment = vm::removeAttachment,
                        onSendInput = vm::sendInput,
                        onCancel = vm::cancel,
                        onRespondApproval = vm::respondApproval,
                        onRespondAskUser = vm::respondAskUser
                    )
                }
            }
        }
    }
}
