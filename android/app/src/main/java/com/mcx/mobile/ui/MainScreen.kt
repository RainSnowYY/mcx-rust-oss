package com.mcx.mobile.ui

import android.net.Uri
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.RepeatMode
import androidx.compose.animation.core.animateFloat
import androidx.compose.animation.core.infiniteRepeatable
import androidx.compose.animation.core.rememberInfiniteTransition
import androidx.compose.animation.core.tween
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.Send
import androidx.compose.material.icons.rounded.CheckCircle
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.ExpandLess
import androidx.compose.material.icons.rounded.ExpandMore
import androidx.compose.material.icons.rounded.Add
import androidx.compose.material.icons.rounded.AttachFile
import androidx.compose.material.icons.rounded.Description
import androidx.compose.material.icons.rounded.Image
import androidx.compose.material.icons.rounded.History
import androidx.compose.material.icons.rounded.Settings
import androidx.compose.material.icons.rounded.Terminal
import androidx.compose.material.icons.rounded.SkipNext
import androidx.compose.material.icons.rounded.Stop
import androidx.compose.material.icons.rounded.Warning
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.mcx.mobile.R
import com.mcx.mobile.model.AppMode
import com.mcx.mobile.model.ChatItem
import com.mcx.mobile.model.ConnectionState
import com.mcx.mobile.model.McxEvent
import com.mcx.mobile.model.PendingAttachment
import com.mcx.mobile.model.SessionSummaryUi
import com.mcx.mobile.ui.components.MarkdownView
import com.mcx.mobile.ui.theme.McxColors

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun MainScreen(
    ui: UiState,
    onSwitchMode: (AppMode) -> Unit,
    onOpenSessions: () -> Unit,
    onDismissSessions: () -> Unit,
    onResumeSession: (String) -> Unit,
    onStartNewSession: () -> Unit,
    onOpenSettings: () -> Unit,
    onAddAttachments: (List<Uri>) -> Unit,
    onRemoveAttachment: (String) -> Unit,
    onSendInput: (String) -> Unit,
    onCancel: (String) -> Unit,
    onRespondApproval: (String) -> Unit,
    onRespondAskUser: (Int?, String?, Boolean) -> Unit
) {
    val listState = rememberLazyListState()
    var draft by remember { mutableStateOf("") }
    val filePicker = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.OpenMultipleDocuments()
    ) { uris ->
        if (uris.isNotEmpty()) {
            onAddAttachments(uris)
        }
    }

    LaunchedEffect(ui.items.size) {
        if (ui.items.isNotEmpty()) {
            listState.animateScrollToItem(ui.items.lastIndex)
        }
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .background(McxColors.BgDark)
            .statusBarsPadding()
            .navigationBarsPadding()
            .imePadding()
    ) {
        TopModeBar(
            mode = ui.mode,
            connectionState = ui.connectionState,
            approvalMode = ui.approvalMode,
            model = ui.model,
            onSwitchMode = onSwitchMode,
            onOpenSessions = onOpenSessions,
            onOpenSettings = onOpenSettings
        )

        // Subtle status sub-strip showing cwd + context %
        if (ui.cwd.isNotBlank() || ui.model.isNotBlank()) {
            StatusSubStrip(ui = ui)
        }

        // Main transcript stream
        Box(
            modifier = Modifier
                .weight(1f)
                .fillMaxWidth()
        ) {
            if (ui.items.isEmpty()) {
                EmptyWelcomeState(mode = ui.mode, onOpenSettings = onOpenSettings)
            } else {
                LazyColumn(
                    state = listState,
                    modifier = Modifier.fillMaxSize(),
                    contentPadding = PaddingValues(horizontal = 14.dp, vertical = 12.dp),
                    verticalArrangement = Arrangement.spacedBy(10.dp)
                ) {
                    items(ui.items, key = { it.id }) { item ->
                        ChatItemRow(item = item)
                    }
                }
            }
        }

        // Floating dual-cancel capsule when busy (tool skip vs full turn stop)
        AnimatedVisibility(visible = ui.busy) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 14.dp, vertical = 6.dp),
                horizontalArrangement = Arrangement.Center,
                verticalAlignment = Alignment.CenterVertically
            ) {
                Surface(
                    shape = RoundedCornerShape(999.dp),
                    color = McxColors.CardElevated,
                    border = androidx.compose.foundation.BorderStroke(1.dp, McxColors.Border)
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 6.dp, vertical = 4.dp),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                        verticalAlignment = Alignment.CenterVertically
                    ) {
                        TextButton(
                            onClick = { onCancel("tool") },
                            contentPadding = PaddingValues(horizontal = 10.dp, vertical = 2.dp)
                        ) {
                            Icon(
                                imageVector = Icons.Rounded.SkipNext,
                                contentDescription = null,
                                tint = McxColors.WarnYellow,
                                modifier = Modifier.size(16.dp)
                            )
                            Spacer(modifier = Modifier.width(4.dp))
                            Text("跳过工具", color = McxColors.WarnYellow, fontSize = 12.5.sp)
                        }
                        Box(
                            modifier = Modifier
                                .width(1.dp)
                                .height(16.dp)
                                .background(McxColors.Border)
                        )
                        TextButton(
                            onClick = { onCancel("turn") },
                            contentPadding = PaddingValues(horizontal = 10.dp, vertical = 2.dp)
                        ) {
                            Icon(
                                imageVector = Icons.Rounded.Stop,
                                contentDescription = null,
                                tint = McxColors.ErrorRed,
                                modifier = Modifier.size(16.dp)
                            )
                            Spacer(modifier = Modifier.width(4.dp))
                            Text("停止", color = McxColors.ErrorRed, fontSize = 12.5.sp)
                        }
                        if (ui.queuedSteerCount > 0) {
                            Box(
                                modifier = Modifier
                                    .width(1.dp)
                                    .height(16.dp)
                                    .background(McxColors.Border)
                            )
                            Text(
                                text = "排队 ${ui.queuedSteerCount}",
                                color = McxColors.IceBlue,
                                fontSize = 12.sp,
                                fontWeight = FontWeight.Medium,
                                modifier = Modifier.padding(horizontal = 8.dp)
                            )
                        }
                    }
                }
            }
        }

        // Bottom composer
        BottomComposer(
            draft = draft,
            busy = ui.busy,
            uploading = ui.uploading,
            attachments = ui.pendingAttachments,
            onDraftChange = { draft = it },
            onPickFiles = { filePicker.launch(arrayOf("*/*")) },
            onRemoveAttachment = onRemoveAttachment,
            onQuickCommand = { cmd ->
                if (cmd == "/resume") {
                    onOpenSessions()
                } else {
                    onSendInput(cmd)
                }
            },
            onSend = {
                val text = draft.trim()
                if (text.isNotEmpty() || ui.pendingAttachments.isNotEmpty()) {
                    onSendInput(text)
                    draft = ""
                }
            }
        )
    }

    // Native ModalBottomSheet for Approval
    ui.pendingApproval?.let { req ->
        val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
        ModalBottomSheet(
            onDismissRequest = { onRespondApproval("deny") },
            sheetState = sheetState,
            containerColor = McxColors.CardDark,
            contentColor = McxColors.TextPrimary
        ) {
            ApprovalSheetContent(
                req = req,
                onDecision = onRespondApproval
            )
        }
    }

    // Native ModalBottomSheet for ask_user
    ui.pendingAskUser?.let { req ->
        val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
        ModalBottomSheet(
            onDismissRequest = { onRespondAskUser(null, null, true) },
            sheetState = sheetState,
            containerColor = McxColors.CardDark,
            contentColor = McxColors.TextPrimary
        ) {
            AskUserSheetContent(
                req = req,
                onRespond = onRespondAskUser
            )
        }
    }

    // Native ModalBottomSheet for Session Resume
    if (ui.showSessions) {
        val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
        ModalBottomSheet(
            onDismissRequest = onDismissSessions,
            sheetState = sheetState,
            containerColor = McxColors.CardDark,
            contentColor = McxColors.TextPrimary
        ) {
            SessionsSheetContent(
                mode = ui.mode,
                busy = ui.busy,
                loading = ui.loadingSessions,
                sessions = ui.sessions,
                error = ui.sessionsError,
                onResume = onResumeSession,
                onNewSession = onStartNewSession
            )
        }
    }
}

@Composable
private fun TopModeBar(
    mode: AppMode,
    connectionState: ConnectionState,
    approvalMode: String,
    model: String,
    onSwitchMode: (AppMode) -> Unit,
    onOpenSessions: () -> Unit,
    onOpenSettings: () -> Unit
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .background(McxColors.CardDark)
            .padding(horizontal = 12.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.SpaceBetween
    ) {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp)
        ) {
            Icon(
                painter = painterResource(id = R.drawable.ic_mcx_logo),
                contentDescription = "MCX",
                tint = Color.Unspecified,
                modifier = Modifier.size(26.dp)
            )
            val dotColor = when (connectionState) {
                ConnectionState.ONLINE -> McxColors.SuccessGreen
                ConnectionState.CONNECTING -> McxColors.WarnYellow
                ConnectionState.OFFLINE -> McxColors.ErrorRed
            }
            Box(
                modifier = Modifier
                    .size(8.dp)
                    .clip(CircleShape)
                    .background(dotColor)
            )
        }

        // [ Phone | PC Remote ] segmented capsule
        Row(
            modifier = Modifier
                .clip(RoundedCornerShape(999.dp))
                .background(McxColors.BgDark)
                .border(1.dp, McxColors.Border, RoundedCornerShape(999.dp))
                .padding(3.dp),
            verticalAlignment = Alignment.CenterVertically
        ) {
            AppMode.entries.forEach { target ->
                val selected = target == mode
                Box(
                    modifier = Modifier
                        .clip(RoundedCornerShape(999.dp))
                        .background(if (selected) McxColors.IceBlue else Color.Transparent)
                        .clickable { onSwitchMode(target) }
                        .padding(horizontal = 14.dp, vertical = 6.dp)
                ) {
                    Text(
                        text = target.label,
                        color = if (selected) Color(0xFF081421) else McxColors.TextSecondary,
                        fontSize = 12.5.sp,
                        fontWeight = if (selected) FontWeight.Bold else FontWeight.Medium
                    )
                }
            }
        }

        Row(verticalAlignment = Alignment.CenterVertically) {
            val isYolo = approvalMode.equals("yolo", ignoreCase = true)
            Text(
                text = if (isYolo) "YOLO" else "Ask",
                color = if (isYolo) McxColors.YoloMagenta else McxColors.IceBlue,
                fontSize = 11.sp,
                fontWeight = FontWeight.SemiBold,
                modifier = Modifier
                    .clip(RoundedCornerShape(6.dp))
                    .background(McxColors.CardElevated)
                    .padding(horizontal = 6.dp, vertical = 3.dp)
            )
            IconButton(
                onClick = onOpenSessions,
                modifier = Modifier.size(36.dp)
            ) {
                Icon(
                    imageVector = Icons.Rounded.History,
                    contentDescription = "Sessions",
                    tint = McxColors.TextSecondary,
                    modifier = Modifier.size(20.dp)
                )
            }
            IconButton(
                onClick = onOpenSettings,
                modifier = Modifier.size(36.dp)
            ) {
                Icon(
                    imageVector = Icons.Rounded.Settings,
                    contentDescription = "Settings",
                    tint = McxColors.TextSecondary,
                    modifier = Modifier.size(20.dp)
                )
            }
        }
    }
}

@Composable
private fun StatusSubStrip(ui: UiState) {
    val pct = if (ui.contextWindow > 0) {
        ((ui.tokens * 100L) / ui.contextWindow).toInt().coerceIn(0, 100)
    } else 0
    val pctColor = when {
        pct >= 88 -> McxColors.ErrorRed
        pct >= 70 -> McxColors.WarnYellow
        else -> McxColors.TextSecondary
    }
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .background(McxColors.BgDark)
            .padding(horizontal = 14.dp, vertical = 4.dp),
        horizontalArrangement = Arrangement.SpaceBetween,
        verticalAlignment = Alignment.CenterVertically
    ) {
        Text(
            text = "${ui.model.ifBlank { "mcx" }}  ·  ${ui.cwd.ifBlank { "workspace" }}",
            color = McxColors.TextSecondary,
            fontSize = 11.sp,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.weight(1f)
        )
        Spacer(modifier = Modifier.width(8.dp))
        Text(
            text = "${pct}% ctx",
            color = pctColor,
            fontSize = 11.sp,
            fontFamily = FontFamily.Monospace
        )
    }
}

@Composable
private fun EmptyWelcomeState(mode: AppMode, onOpenSettings: () -> Unit) {
    Column(
        modifier = Modifier
            .fillMaxSize()
            .padding(32.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.Center
    ) {
        Icon(
            painter = painterResource(id = R.drawable.ic_mcx_logo),
            contentDescription = null,
            tint = Color.Unspecified,
            modifier = Modifier.size(56.dp)
        )
        Spacer(modifier = Modifier.height(14.dp))
        Text(
            text = "RAinSNowYY Mcx",
            color = McxColors.TextPrimary,
            fontSize = 19.sp,
            fontWeight = FontWeight.Bold
        )
        Spacer(modifier = Modifier.height(6.dp))
        Text(
            text = if (mode == AppMode.PHONE) {
                "Phone Local 模式 · 手机独立运行 mcx-core"
            } else {
                "PC Remote 模式 · 经 Tailscale 遥控电脑 mcx --serve"
            },
            color = McxColors.TextSecondary,
            fontSize = 13.sp
        )
        Spacer(modifier = Modifier.height(18.dp))
        OutlinedButton(onClick = onOpenSettings) {
            Text("配置连接 / API Key", color = McxColors.IceBlue)
        }
    }
}

@Composable
private fun ChatItemRow(item: ChatItem) {
    when (item) {
        is ChatItem.UserMessage -> {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .clip(RoundedCornerShape(10.dp))
                    .background(McxColors.CardDark)
                    .padding(12.dp),
                verticalAlignment = Alignment.Top
            ) {
                Box(
                    modifier = Modifier
                        .width(3.dp)
                        .height(20.dp)
                        .clip(RoundedCornerShape(2.dp))
                        .background(McxColors.IceBlue)
                )
                Spacer(modifier = Modifier.width(10.dp))
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = item.text,
                        color = McxColors.TextPrimary,
                        fontSize = 14.5.sp,
                        lineHeight = 20.sp
                    )
                    if (item.steered) {
                        Spacer(modifier = Modifier.height(4.dp))
                        Text(
                            text = "已插入队列",
                            color = McxColors.IceBlue,
                            fontSize = 11.sp,
                            fontWeight = FontWeight.Medium
                        )
                    }
                }
            }
        }

        is ChatItem.AssistantMessage -> {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 2.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp)
            ) {
                if (item.reasoning.isNotBlank()) {
                    ReasoningPreviewChip(
                        reasoning = item.reasoning,
                        streaming = item.streaming && item.text.isBlank()
                    )
                }
                if (item.text.isNotBlank()) {
                    MarkdownView(text = item.text)
                }
            }
        }

        is ChatItem.ToolCard -> {
            var expanded by remember(item.id) { mutableStateOf(false) }
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .clip(RoundedCornerShape(10.dp))
                    .background(McxColors.CardDark)
                    .border(1.dp, McxColors.Border, RoundedCornerShape(10.dp))
                    .clickable { expanded = !expanded }
                    .padding(horizontal = 12.dp, vertical = 9.dp)
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp)
                ) {
                    if (item.running) {
                        CircularProgressIndicator(
                            modifier = Modifier.size(14.dp),
                            strokeWidth = 2.dp,
                            color = McxColors.IceBlue
                        )
                    } else {
                        Icon(
                            imageVector = if (item.ok) Icons.Rounded.CheckCircle else Icons.Rounded.Close,
                            contentDescription = null,
                            tint = if (item.ok) McxColors.SuccessGreen else McxColors.ErrorRed,
                            modifier = Modifier.size(15.dp)
                        )
                    }
                    Text(
                        text = item.label,
                        color = McxColors.TextPrimary,
                        fontSize = 13.sp,
                        fontFamily = FontFamily.Monospace,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f)
                    )
                    if (item.summary.isNotBlank()) {
                        Icon(
                            imageVector = if (expanded) Icons.Rounded.ExpandLess else Icons.Rounded.ExpandMore,
                            contentDescription = null,
                            tint = McxColors.TextSecondary,
                            modifier = Modifier.size(16.dp)
                        )
                    }
                }
                if (expanded && item.summary.isNotBlank()) {
                    Spacer(modifier = Modifier.height(6.dp))
                    Text(
                        text = item.summary,
                        color = McxColors.TextSecondary,
                        fontSize = 12.sp,
                        fontFamily = FontFamily.Monospace
                    )
                }
            }
        }

        is ChatItem.DiffCard -> {
            var expanded by remember(item.id) { mutableStateOf(false) }
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .clip(RoundedCornerShape(10.dp))
                    .background(McxColors.CardDark)
                    .border(1.dp, McxColors.Border, RoundedCornerShape(10.dp))
                    .clickable { expanded = !expanded }
                    .padding(10.dp)
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                    modifier = Modifier.fillMaxWidth()
                ) {
                    Text(
                        text = "Δ ${item.relPath}",
                        color = McxColors.IceBlue,
                        fontSize = 12.5.sp,
                        fontFamily = FontFamily.Monospace,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f)
                    )
                    Text(
                        text = "-${item.removed.size} +${item.added.size}",
                        color = McxColors.TextSecondary,
                        fontSize = 11.5.sp,
                        fontFamily = FontFamily.Monospace
                    )
                }
                if (expanded) {
                    Spacer(modifier = Modifier.height(6.dp))
                    item.removed.take(12).forEach { line ->
                        Text(
                            text = "- $line",
                            color = McxColors.ErrorRed,
                            fontSize = 11.5.sp,
                            fontFamily = FontFamily.Monospace,
                            modifier = Modifier
                                .fillMaxWidth()
                                .background(McxColors.DiffDelBg)
                                .padding(horizontal = 6.dp, vertical = 1.dp)
                        )
                    }
                    item.added.take(12).forEach { line ->
                        Text(
                            text = "+ $line",
                            color = McxColors.SuccessGreen,
                            fontSize = 11.5.sp,
                            fontFamily = FontFamily.Monospace,
                            modifier = Modifier
                                .fillMaxWidth()
                                .background(McxColors.DiffAddBg)
                                .padding(horizontal = 6.dp, vertical = 1.dp)
                        )
                    }
                }
            }
        }

        is ChatItem.PlanCard -> {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .clip(RoundedCornerShape(10.dp))
                    .background(McxColors.CardDark)
                    .border(1.dp, McxColors.Border, RoundedCornerShape(10.dp))
                    .padding(12.dp),
                verticalArrangement = Arrangement.spacedBy(4.dp)
            ) {
                Text(
                    text = "● Plan",
                    color = McxColors.IceBlue,
                    fontSize = 12.5.sp,
                    fontWeight = FontWeight.SemiBold
                )
                if (item.explanation.isNotBlank()) {
                    Text(
                        text = item.explanation,
                        color = McxColors.TextSecondary,
                        fontSize = 12.sp
                    )
                }
                item.steps.forEach { st ->
                    val glyph = when (st.status) {
                        "completed" -> "✔"
                        "in_progress" -> "▸"
                        else -> "□"
                    }
                    Text(
                        text = "$glyph ${st.step}",
                        color = if (st.status == "completed") McxColors.SuccessGreen else McxColors.TextPrimary,
                        fontSize = 12.5.sp
                    )
                }
            }
        }

        is ChatItem.NoticeItem -> {
            Text(
                text = item.text,
                color = McxColors.TextSecondary,
                fontSize = 12.sp,
                modifier = Modifier.padding(horizontal = 4.dp)
            )
        }
    }
}

@Composable
private fun ReasoningPreviewChip(reasoning: String, streaming: Boolean) {
    var expanded by remember { mutableStateOf(false) }
    val pulse = rememberInfiniteTransition(label = "breath")
    val alpha by pulse.animateFloat(
        initialValue = 0.35f,
        targetValue = 1.0f,
        animationSpec = infiniteRepeatable(tween(900), RepeatMode.Reverse),
        label = "breathAlpha"
    )
    val previewLine = remember(reasoning) {
        reasoning.trim().lineSequence().lastOrNull()?.take(80) ?: ""
    }

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(8.dp))
            .background(McxColors.CardDark)
            .clickable { expanded = !expanded }
            .padding(horizontal = 10.dp, vertical = 6.dp)
    ) {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(6.dp)
        ) {
            Text(
                text = "✦",
                color = McxColors.IceBlue,
                fontSize = 12.sp,
                modifier = Modifier.alpha(if (streaming) alpha else 0.7f)
            )
            Text(
                text = if (expanded) "思考过程" else previewLine.ifBlank { "思考中..." },
                color = McxColors.TextSecondary,
                fontSize = 12.sp,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f)
            )
            Icon(
                imageVector = if (expanded) Icons.Rounded.ExpandLess else Icons.Rounded.ExpandMore,
                contentDescription = null,
                tint = McxColors.TextSecondary,
                modifier = Modifier.size(15.dp)
            )
        }
        if (expanded) {
            Spacer(modifier = Modifier.height(6.dp))
            Text(
                text = reasoning.trim(),
                color = McxColors.TextSecondary,
                fontSize = 12.sp,
                lineHeight = 17.sp
            )
        }
    }
}

private val QUICK_SLASH_COMMANDS = listOf(
    "/status",
    "/resume",
    "/compact",
    "/diff",
    "/undo",
    "/yolo",
    "/mode ask",
    "/clear"
)

@Composable
private fun BottomComposer(
    draft: String,
    busy: Boolean,
    uploading: Boolean,
    attachments: List<PendingAttachment>,
    onDraftChange: (String) -> Unit,
    onPickFiles: () -> Unit,
    onRemoveAttachment: (String) -> Unit,
    onQuickCommand: (String) -> Unit,
    onSend: () -> Unit
) {
    var showSlashBar by remember { mutableStateOf(false) }
    val canSend = (draft.isNotBlank() || attachments.isNotEmpty()) && !uploading

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .background(McxColors.CardDark)
    ) {
        AnimatedVisibility(visible = attachments.isNotEmpty()) {
            LazyRow(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(top = 8.dp, start = 10.dp, end = 10.dp),
                horizontalArrangement = Arrangement.spacedBy(6.dp)
            ) {
                items(attachments, key = { it.uri }) { att ->
                    Surface(
                        shape = RoundedCornerShape(10.dp),
                        color = McxColors.BgDark,
                        border = androidx.compose.foundation.BorderStroke(1.dp, McxColors.IceBlue.copy(alpha = 0.5f))
                    ) {
                        Row(
                            modifier = Modifier.padding(start = 8.dp, end = 4.dp, top = 5.dp, bottom = 5.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(5.dp)
                        ) {
                            Icon(
                                imageVector = if (att.isImage) Icons.Rounded.Image else Icons.Rounded.Description,
                                contentDescription = null,
                                tint = McxColors.IceBlue,
                                modifier = Modifier.size(15.dp)
                            )
                            Text(
                                text = att.displayName,
                                color = McxColors.TextPrimary,
                                fontSize = 12.sp,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                                modifier = Modifier.width(120.dp)
                            )
                            Icon(
                                imageVector = Icons.Rounded.Close,
                                contentDescription = "Remove",
                                tint = McxColors.TextSecondary,
                                modifier = Modifier
                                    .size(16.dp)
                                    .clickable { onRemoveAttachment(att.uri) }
                            )
                        }
                    }
                }
            }
        }
        AnimatedVisibility(visible = showSlashBar) {
            LazyRow(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(top = 8.dp, start = 10.dp, end = 10.dp),
                horizontalArrangement = Arrangement.spacedBy(6.dp)
            ) {
                items(QUICK_SLASH_COMMANDS) { cmd ->
                    Surface(
                        shape = RoundedCornerShape(999.dp),
                        color = McxColors.BgDark,
                        border = androidx.compose.foundation.BorderStroke(1.dp, McxColors.Border),
                        modifier = Modifier.clickable {
                            showSlashBar = false
                            onQuickCommand(cmd)
                        }
                    ) {
                        Text(
                            text = cmd,
                            color = McxColors.IceBlue,
                            fontSize = 12.sp,
                            fontFamily = FontFamily.Monospace,
                            modifier = Modifier.padding(horizontal = 10.dp, vertical = 5.dp)
                        )
                    }
                }
            }
        }

        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 10.dp, vertical = 8.dp),
            verticalAlignment = Alignment.Bottom,
            horizontalArrangement = Arrangement.spacedBy(8.dp)
        ) {
            IconButton(
                onClick = onPickFiles,
                enabled = !uploading,
                modifier = Modifier
                    .size(40.dp)
                    .clip(CircleShape)
                    .background(McxColors.BgDark)
            ) {
                Icon(
                    imageVector = Icons.Rounded.AttachFile,
                    contentDescription = "Attach Files",
                    tint = if (attachments.isNotEmpty()) McxColors.IceBlue else McxColors.TextSecondary,
                    modifier = Modifier.size(19.dp)
                )
            }
            IconButton(
                onClick = { showSlashBar = !showSlashBar },
                modifier = Modifier
                    .size(40.dp)
                    .clip(CircleShape)
                    .background(if (showSlashBar) McxColors.IceBlue.copy(alpha = 0.18f) else McxColors.BgDark)
            ) {
                Icon(
                    imageVector = Icons.Rounded.Terminal,
                    contentDescription = "Quick Commands",
                    tint = if (showSlashBar) McxColors.IceBlue else McxColors.TextSecondary,
                    modifier = Modifier.size(19.dp)
                )
            }
            OutlinedTextField(
                value = draft,
                onValueChange = onDraftChange,
                modifier = Modifier.weight(1f),
                placeholder = {
                    Text(
                        text = if (busy) "中途插话 (Steer)..." else "输入指令或 /slash 命令...",
                        color = McxColors.TextSecondary,
                        fontSize = 14.sp
                    )
                },
                maxLines = 4,
                shape = RoundedCornerShape(14.dp),
                colors = OutlinedTextFieldDefaults.colors(
                    focusedContainerColor = McxColors.BgDark,
                    unfocusedContainerColor = McxColors.BgDark,
                    focusedBorderColor = McxColors.IceBlue,
                    unfocusedBorderColor = McxColors.Border,
                    focusedTextColor = McxColors.TextPrimary,
                    unfocusedTextColor = McxColors.TextPrimary
                )
            )
            IconButton(
                onClick = onSend,
                enabled = canSend,
                modifier = Modifier
                    .size(46.dp)
                    .clip(CircleShape)
                    .background(if (canSend) McxColors.IceBlue else McxColors.CardElevated)
            ) {
                if (uploading) {
                    CircularProgressIndicator(
                        modifier = Modifier.size(18.dp),
                        strokeWidth = 2.dp,
                        color = McxColors.IceBlue
                    )
                } else {
                    Icon(
                        imageVector = Icons.AutoMirrored.Rounded.Send,
                        contentDescription = "Send",
                        tint = if (canSend) Color(0xFF081421) else McxColors.TextSecondary,
                        modifier = Modifier.size(20.dp)
                    )
                }
            }
        }
    }
}

@Composable
private fun ApprovalSheetContent(
    req: McxEvent.ApprovalRequest,
    onDecision: (String) -> Unit
) {
    val isHighRisk = req.risk == "high_risk"
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 20.dp, vertical = 8.dp)
            .navigationBarsPadding(),
        verticalArrangement = Arrangement.spacedBy(12.dp)
    ) {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp)
        ) {
            Icon(
                imageVector = Icons.Rounded.Warning,
                contentDescription = null,
                tint = if (isHighRisk) McxColors.ErrorRed else McxColors.WarnYellow
            )
            Text(
                text = "工具审批 · ${req.tool}",
                fontSize = 17.sp,
                fontWeight = FontWeight.Bold,
                color = McxColors.TextPrimary
            )
        }
        Text(
            text = req.summary.ifBlank { req.target },
            fontSize = 13.5.sp,
            fontFamily = FontFamily.Monospace,
            color = McxColors.TextSecondary,
            modifier = Modifier
                .fillMaxWidth()
                .clip(RoundedCornerShape(10.dp))
                .background(McxColors.BgDark)
                .padding(12.dp)
        )
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(8.dp)
        ) {
            Button(
                onClick = { onDecision("allow_once") },
                modifier = Modifier.weight(1f),
                colors = ButtonDefaults.buttonColors(containerColor = McxColors.IceBlue)
            ) {
                Text("允许一次", color = Color(0xFF081421), fontWeight = FontWeight.SemiBold)
            }
            if (!isHighRisk) {
                OutlinedButton(
                    onClick = { onDecision("allow_session") },
                    modifier = Modifier.weight(1f)
                ) {
                    Text("本会话允许", color = McxColors.IceBlue)
                }
            }
        }
        OutlinedButton(
            onClick = { onDecision("deny") },
            modifier = Modifier.fillMaxWidth()
        ) {
            Text("拒绝", color = McxColors.ErrorRed)
        }
        Spacer(modifier = Modifier.height(12.dp))
    }
}

@Composable
private fun AskUserSheetContent(
    req: McxEvent.AskUserRequest,
    onRespond: (Int?, String?, Boolean) -> Unit
) {
    var customText by remember(req.id) { mutableStateOf("") }

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 20.dp, vertical = 8.dp)
            .navigationBarsPadding(),
        verticalArrangement = Arrangement.spacedBy(10.dp)
    ) {
        Text(
            text = req.question,
            fontSize = 16.sp,
            fontWeight = FontWeight.SemiBold,
            color = McxColors.TextPrimary
        )
        req.options.forEachIndexed { idx, opt ->
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .clip(RoundedCornerShape(10.dp))
                    .background(McxColors.BgDark)
                    .border(1.dp, McxColors.Border, RoundedCornerShape(10.dp))
                    .clickable { onRespond(idx, null, false) }
                    .padding(12.dp)
            ) {
                Text(
                    text = opt.label,
                    color = McxColors.IceBlue,
                    fontWeight = FontWeight.SemiBold,
                    fontSize = 14.sp
                )
                if (opt.description.isNotBlank()) {
                    Spacer(modifier = Modifier.height(2.dp))
                    Text(
                        text = opt.description,
                        color = McxColors.TextSecondary,
                        fontSize = 12.5.sp
                    )
                }
            }
        }
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalAlignment = Alignment.CenterVertically
        ) {
            OutlinedTextField(
                value = customText,
                onValueChange = { customText = it },
                modifier = Modifier.weight(1f),
                singleLine = true,
                placeholder = { Text("或输入自定义回复...", color = McxColors.TextSecondary, fontSize = 13.sp) }
            )
            Button(
                onClick = { onRespond(null, customText.trim(), false) },
                enabled = customText.isNotBlank()
            ) {
                Text("发送")
            }
        }
        TextButton(
            onClick = { onRespond(null, null, true) },
            modifier = Modifier.align(Alignment.End)
        ) {
            Text("取消", color = McxColors.TextSecondary)
        }
        Spacer(modifier = Modifier.height(10.dp))
    }
}


@Composable
private fun SessionsSheetContent(
    mode: AppMode,
    busy: Boolean,
    loading: Boolean,
    sessions: List<SessionSummaryUi>,
    error: String?,
    onResume: (String) -> Unit,
    onNewSession: () -> Unit
) {
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 20.dp, vertical = 8.dp)
            .navigationBarsPadding(),
        verticalArrangement = Arrangement.spacedBy(10.dp)
    ) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically
        ) {
            Column {
                Text(
                    text = "历史会话 (${mode.label})",
                    color = McxColors.TextPrimary,
                    fontSize = 16.sp,
                    fontWeight = FontWeight.Bold
                )
                if (busy) {
                    Text(
                        text = "当前任务执行中，停止后可切换会话",
                        color = McxColors.WarnYellow,
                        fontSize = 11.5.sp
                    )
                }
            }
            OutlinedButton(
                onClick = onNewSession,
                enabled = !busy,
                shape = RoundedCornerShape(10.dp),
                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 4.dp)
            ) {
                Icon(
                    imageVector = Icons.Rounded.Add,
                    contentDescription = null,
                    modifier = Modifier.size(16.dp)
                )
                Spacer(modifier = Modifier.width(4.dp))
                Text("新对话", fontSize = 12.5.sp)
            }
        }

        when {
            loading -> {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(vertical = 24.dp),
                    horizontalArrangement = Arrangement.Center,
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    CircularProgressIndicator(
                        modifier = Modifier.size(20.dp),
                        strokeWidth = 2.dp,
                        color = McxColors.IceBlue
                    )
                    Spacer(modifier = Modifier.width(10.dp))
                    Text("读取会话列表…", color = McxColors.TextSecondary, fontSize = 13.sp)
                }
            }
            !error.isNullOrBlank() -> {
                Text(
                    text = error,
                    color = McxColors.ErrorRed,
                    fontSize = 13.sp,
                    modifier = Modifier.padding(vertical = 12.dp)
                )
            }
            sessions.isEmpty() -> {
                Text(
                    text = "暂无已保存的历史会话。完成一轮对话后会自动保存在本地。",
                    color = McxColors.TextSecondary,
                    fontSize = 13.sp,
                    modifier = Modifier.padding(vertical = 16.dp)
                )
            }
            else -> {
                LazyColumn(
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(320.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp)
                ) {
                    items(sessions, key = { it.id }) { s ->
                        val folder = s.cwd.substringAfterLast('/').substringAfterLast('\\').ifBlank { s.cwd }
                        Surface(
                            shape = RoundedCornerShape(10.dp),
                            color = McxColors.BgDark,
                            border = androidx.compose.foundation.BorderStroke(
                                1.dp,
                                if (s.current) McxColors.IceBlue else McxColors.Border
                            ),
                            modifier = Modifier
                                .fillMaxWidth()
                                .clickable(enabled = !busy) { onResume(s.id) }
                        ) {
                            Column(
                                modifier = Modifier.padding(horizontal = 12.dp, vertical = 10.dp),
                                verticalArrangement = Arrangement.spacedBy(4.dp)
                            ) {
                                Row(
                                    modifier = Modifier.fillMaxWidth(),
                                    horizontalArrangement = Arrangement.SpaceBetween,
                                    verticalAlignment = Alignment.CenterVertically
                                ) {
                                    Text(
                                        text = s.title.ifBlank { s.id },
                                        color = McxColors.TextPrimary,
                                        fontSize = 14.sp,
                                        fontWeight = FontWeight.Medium,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                        modifier = Modifier.weight(1f)
                                    )
                                    Spacer(modifier = Modifier.width(8.dp))
                                    Text(
                                        text = if (s.current) "当前" else s.relativeTime,
                                        color = if (s.current) McxColors.IceBlue else McxColors.TextSecondary,
                                        fontSize = 11.5.sp
                                    )
                                }
                                Text(
                                    text = "$folder · ${s.model} · ${s.turnCount} 轮",
                                    color = McxColors.TextSecondary,
                                    fontSize = 11.5.sp,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis
                                )
                            }
                        }
                    }
                }
            }
        }
        Spacer(modifier = Modifier.height(6.dp))
    }
}
