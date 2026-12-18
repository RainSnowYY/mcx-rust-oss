package com.mcx.mobile.ui

import android.net.Uri
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.ArrowBack
import androidx.compose.material.icons.rounded.Visibility
import androidx.compose.material.icons.rounded.VisibilityOff
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.mcx.mobile.model.AppSettings
import com.mcx.mobile.model.HealthCheckResult
import com.mcx.mobile.ui.theme.McxColors

@Composable
fun SettingsScreen(
    settings: AppSettings,
    testingHealth: Boolean,
    healthResult: HealthCheckResult?,
    onTestHealth: (String, String) -> Unit,
    onSave: (AppSettings) -> Unit,
    onBack: () -> Unit
) {
    var baseUrl by remember(settings) { mutableStateOf(settings.baseUrl) }
    var apiKey by remember(settings) { mutableStateOf(settings.apiKey) }
    var model by remember(settings) { mutableStateOf(settings.model) }
    var apiMode by remember(settings) { mutableStateOf(settings.apiMode) }
    var approvalMode by remember(settings) { mutableStateOf(settings.approvalMode) }

    var serverUrl by remember(settings) { mutableStateOf(settings.serverUrl) }
    var bearerToken by remember(settings) { mutableStateOf(settings.bearerToken) }

    var showApiKey by remember { mutableStateOf(false) }
    var showToken by remember { mutableStateOf(false) }
    var pairHint by remember { mutableStateOf<String?>(null) }

    val clipboard = LocalClipboardManager.current

    Column(
        modifier = Modifier
            .fillMaxSize()
            .background(McxColors.BgDark)
            .statusBarsPadding()
            .navigationBarsPadding()
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .background(McxColors.CardDark)
                .padding(horizontal = 8.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween
        ) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                IconButton(onClick = onBack) {
                    Icon(
                        imageVector = Icons.AutoMirrored.Rounded.ArrowBack,
                        contentDescription = "Back",
                        tint = McxColors.TextPrimary
                    )
                }
                Text(
                    text = "设置",
                    color = McxColors.TextPrimary,
                    fontSize = 18.sp,
                    fontWeight = FontWeight.Bold
                )
            }
            Button(
                onClick = {
                    onSave(
                        settings.copy(
                            baseUrl = baseUrl.trim(),
                            apiKey = apiKey.trim(),
                            model = model.trim(),
                            apiMode = apiMode,
                            approvalMode = approvalMode,
                            serverUrl = serverUrl.trim().trimEnd('/'),
                            bearerToken = bearerToken.trim()
                        )
                    )
                },
                colors = ButtonDefaults.buttonColors(containerColor = McxColors.IceBlue)
            ) {
                Text("保存", color = Color(0xFF081421), fontWeight = FontWeight.Bold)
            }
        }

        Column(
            modifier = Modifier
                .weight(1f)
                .verticalScroll(rememberScrollState())
                .padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(16.dp)
        ) {
            // Section 1: Phone Local
            SectionCard(title = "Phone Local（手机独立模式）") {
                OutlinedTextField(
                    value = baseUrl,
                    onValueChange = { baseUrl = it },
                    label = { Text("Base URL") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth()
                )
                OutlinedTextField(
                    value = apiKey,
                    onValueChange = { apiKey = it },
                    label = { Text("API Key") },
                    singleLine = true,
                    visualTransformation = if (showApiKey) VisualTransformation.None else PasswordVisualTransformation(),
                    trailingIcon = {
                        IconButton(onClick = { showApiKey = !showApiKey }) {
                            Icon(
                                imageVector = if (showApiKey) Icons.Rounded.VisibilityOff else Icons.Rounded.Visibility,
                                contentDescription = null
                            )
                        }
                    },
                    modifier = Modifier.fillMaxWidth()
                )
                OutlinedTextField(
                    value = model,
                    onValueChange = { model = it },
                    label = { Text("Model") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth()
                )
                ToggleRow(
                    label = "API Mode",
                    options = listOf("chat", "responses"),
                    selected = apiMode,
                    onSelect = { apiMode = it }
                )
                ToggleRow(
                    label = "Approval",
                    options = listOf("ask", "yolo"),
                    selected = approvalMode,
                    onSelect = { approvalMode = it }
                )
            }

            // Section 2: PC Remote
            SectionCard(title = "PC Remote（遥控电脑 mcx --serve）") {
                OutlinedTextField(
                    value = serverUrl,
                    onValueChange = { serverUrl = it },
                    label = { Text("PC Server URL (如 http://100.x.y.z:3426)") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth()
                )
                OutlinedTextField(
                    value = bearerToken,
                    onValueChange = { bearerToken = it },
                    label = { Text("Bearer Token") },
                    singleLine = true,
                    visualTransformation = if (showToken) VisualTransformation.None else PasswordVisualTransformation(),
                    trailingIcon = {
                        IconButton(onClick = { showToken = !showToken }) {
                            Icon(
                                imageVector = if (showToken) Icons.Rounded.VisibilityOff else Icons.Rounded.Visibility,
                                contentDescription = null
                            )
                        }
                    },
                    modifier = Modifier.fillMaxWidth()
                )
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp)
                ) {
                    OutlinedButton(
                        onClick = {
                            val clip = clipboard.getText()?.text?.trim().orEmpty()
                            if (clip.startsWith("mcx://remote")) {
                                val uri = runCatching { Uri.parse(clip) }.getOrNull()
                                val u = uri?.getQueryParameter("url").orEmpty()
                                val t = uri?.getQueryParameter("token").orEmpty()
                                if (u.isNotBlank()) serverUrl = u
                                if (t.isNotBlank()) bearerToken = t
                                pairHint = "已从剪贴板解析配对串"
                            } else {
                                pairHint = "剪贴板未检测到 mcx://remote?... 配对串"
                            }
                        },
                        modifier = Modifier.weight(1f)
                    ) {
                        Text("粘贴配对串", color = McxColors.TextPrimary, fontSize = 12.5.sp)
                    }
                    Button(
                        onClick = { onTestHealth(serverUrl, bearerToken) },
                        enabled = !testingHealth,
                        modifier = Modifier.weight(1f),
                        colors = ButtonDefaults.buttonColors(containerColor = McxColors.IceBlueDim)
                    ) {
                        if (testingHealth) {
                            CircularProgressIndicator(
                                modifier = Modifier.size(16.dp),
                                strokeWidth = 2.dp,
                                color = McxColors.IceBlue
                            )
                        } else {
                            Text("测试连接", color = McxColors.IceBlue, fontSize = 12.5.sp)
                        }
                    }
                }
                pairHint?.let {
                    Text(it, color = McxColors.TextSecondary, fontSize = 12.sp)
                }
                healthResult?.let { res ->
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(8.dp))
                            .background(McxColors.BgDark)
                            .border(
                                1.dp,
                                if (res.ok) McxColors.SuccessGreen else McxColors.ErrorRed,
                                RoundedCornerShape(8.dp)
                            )
                            .padding(10.dp),
                        verticalArrangement = Arrangement.spacedBy(3.dp)
                    ) {
                        Text(
                            text = if (res.ok) "✔ 连接成功 (${res.rttMs} ms)" else "✗ 连接失败",
                            color = if (res.ok) McxColors.SuccessGreen else McxColors.ErrorRed,
                            fontWeight = FontWeight.SemiBold,
                            fontSize = 13.sp
                        )
                        if (res.ok) {
                            Text(
                                text = "Model: ${res.model} (${res.approval})\nCWD: ${res.cwd}",
                                color = McxColors.TextSecondary,
                                fontSize = 12.sp,
                                fontFamily = FontFamily.Monospace
                            )
                        } else if (!res.error.isNullOrBlank()) {
                            Text(
                                text = res.error,
                                color = McxColors.TextSecondary,
                                fontSize = 12.sp
                            )
                        }
                    }
                }
            }
            Spacer(modifier = Modifier.height(20.dp))
        }
    }
}

@Composable
private fun SectionCard(
    title: String,
    content: @Composable () -> Unit
) {
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .background(McxColors.CardDark)
            .border(1.dp, McxColors.Border, RoundedCornerShape(12.dp))
            .padding(14.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp)
    ) {
        Text(
            text = title,
            color = McxColors.IceBlue,
            fontSize = 14.sp,
            fontWeight = FontWeight.Bold
        )
        content()
    }
}

@Composable
private fun ToggleRow(
    label: String,
    options: List<String>,
    selected: String,
    onSelect: (String) -> Unit
) {
    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically
    ) {
        Text(text = label, color = McxColors.TextSecondary, fontSize = 13.5.sp)
        Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            options.forEach { opt ->
                val active = opt.equals(selected, ignoreCase = true)
                val accent = if (opt == "yolo") McxColors.YoloMagenta else McxColors.IceBlue
                Box(
                    modifier = Modifier
                        .clip(RoundedCornerShape(8.dp))
                        .background(if (active) accent else McxColors.BgDark)
                        .border(1.dp, if (active) accent else McxColors.Border, RoundedCornerShape(8.dp))
                        .clickable { onSelect(opt) }
                        .padding(horizontal = 12.dp, vertical = 6.dp)
                ) {
                    Text(
                        text = opt.uppercase(),
                        color = if (active) Color(0xFF081421) else McxColors.TextSecondary,
                        fontSize = 12.sp,
                        fontWeight = FontWeight.SemiBold
                    )
                }
            }
        }
    }
}
