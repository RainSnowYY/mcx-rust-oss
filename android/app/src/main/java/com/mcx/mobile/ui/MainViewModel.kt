package com.mcx.mobile.ui

import android.app.Application
import android.net.Uri
import android.provider.OpenableColumns
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import com.mcx.mobile.data.SettingsStore
import com.mcx.mobile.model.AppMode
import com.mcx.mobile.model.AppSettings
import com.mcx.mobile.model.ChatItem
import com.mcx.mobile.model.ConnectionState
import com.mcx.mobile.model.HealthCheckResult
import com.mcx.mobile.model.McxEvent
import com.mcx.mobile.model.PendingAttachment
import com.mcx.mobile.model.SessionSummaryUi
import com.mcx.mobile.service.McxKeepAliveService
import com.mcx.mobile.transport.LocalEngineTransport
import com.mcx.mobile.transport.McxTransport
import com.mcx.mobile.transport.RemoteSseTransport
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.withContext
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import java.io.File
import java.util.concurrent.atomic.AtomicLong

data class UiState(
    val mode: AppMode = AppMode.PHONE,
    val connectionState: ConnectionState = ConnectionState.OFFLINE,
    val settings: AppSettings = AppSettings(),
    val model: String = "",
    val cwd: String = "",
    val approvalMode: String = "ask",
    val busy: Boolean = false,
    val tokens: Long = 0L,
    val contextWindow: Int = 128000,
    val items: List<ChatItem> = emptyList(),
    val pendingApproval: McxEvent.ApprovalRequest? = null,
    val pendingAskUser: McxEvent.AskUserRequest? = null,
    val queuedSteerCount: Int = 0,
    val pendingAttachments: List<PendingAttachment> = emptyList(),
    val uploading: Boolean = false,
    val showSessions: Boolean = false,
    val loadingSessions: Boolean = false,
    val sessions: List<SessionSummaryUi> = emptyList(),
    val sessionsError: String? = null,
    val showSettings: Boolean = false,
    val testingHealth: Boolean = false,
    val healthResult: HealthCheckResult? = null
)

class MainViewModel(application: Application) : AndroidViewModel(application) {
    private val store = SettingsStore(application)
    private val idGen = AtomicLong(1L)

    private val localTransport = LocalEngineTransport(File(application.filesDir, "workspace"))
    private val remoteTransport = RemoteSseTransport(viewModelScope)

    private val phoneTranscript = mutableListOf<ChatItem>()
    private val remoteTranscript = mutableListOf<ChatItem>()

    private var eventJob: Job? = null
    private var connJob: Job? = null

    private val _ui = MutableStateFlow(UiState())
    val ui: StateFlow<UiState> = _ui.asStateFlow()

    init {
        val loaded = store.load()
        _ui.update {
            it.copy(
                mode = loaded.lastMode,
                settings = loaded,
                model = loaded.model,
                approvalMode = loaded.approvalMode
            )
        }
        activateMode(loaded.lastMode, loaded)
    }

    private fun activeTransport(mode: AppMode = _ui.value.mode): McxTransport {
        return if (mode == AppMode.PHONE) localTransport else remoteTransport
    }

    private fun activeList(mode: AppMode = _ui.value.mode): MutableList<ChatItem> {
        return if (mode == AppMode.PHONE) phoneTranscript else remoteTranscript
    }

    fun switchMode(newMode: AppMode) {
        if (newMode == _ui.value.mode) return
        val updatedSettings = _ui.value.settings.copy(lastMode = newMode)
        store.save(updatedSettings)
        _ui.update {
            it.copy(
                mode = newMode,
                settings = updatedSettings,
                busy = false,
                pendingApproval = null,
                pendingAskUser = null,
                items = activeList(newMode).toList()
            )
        }
        activateMode(newMode, updatedSettings)
    }

    private fun activateMode(mode: AppMode, settings: AppSettings) {
        eventJob?.cancel()
        connJob?.cancel()
        if (mode == AppMode.PHONE) {
            remoteTransport.stop()
        }

        val transport = activeTransport(mode)
        connJob = viewModelScope.launch {
            transport.connectionState.collect { st ->
                _ui.update { it.copy(connectionState = st) }
                syncKeepAlive()
            }
        }
        eventJob = viewModelScope.launch {
            transport.events.collect { ev ->
                handleEvent(ev)
            }
        }
        transport.start(settings)
    }

    private fun handleEvent(ev: McxEvent) {
        when (ev) {
            is McxEvent.Status -> {
                _ui.update {
                    it.copy(
                        model = ev.model.ifBlank { it.model },
                        cwd = ev.cwd.ifBlank { it.cwd },
                        approvalMode = ev.approval.ifBlank { it.approvalMode },
                        busy = ev.busy,
                        queuedSteerCount = if (ev.busy) it.queuedSteerCount else 0,
                        tokens = ev.tokens,
                        contextWindow = ev.contextWindow.coerceAtLeast(1)
                    )
                }
            }

            is McxEvent.ReasoningDelta -> {
                mutateTranscript { list ->
                    val last = list.lastOrNull()
                    if (last is ChatItem.AssistantMessage && last.streaming) {
                        list[list.lastIndex] = last.copy(reasoning = last.reasoning + ev.text)
                    } else {
                        list.add(
                            ChatItem.AssistantMessage(
                                id = idGen.getAndIncrement(),
                                reasoning = ev.text,
                                text = "",
                                streaming = true
                            )
                        )
                    }
                }
            }

            is McxEvent.TextDelta -> {
                mutateTranscript { list ->
                    val last = list.lastOrNull()
                    if (last is ChatItem.AssistantMessage && last.streaming) {
                        list[list.lastIndex] = last.copy(text = last.text + ev.text)
                    } else {
                        list.add(
                            ChatItem.AssistantMessage(
                                id = idGen.getAndIncrement(),
                                text = ev.text,
                                streaming = true
                            )
                        )
                    }
                }
            }

            McxEvent.TextDone -> {
                mutateTranscript { list ->
                    val last = list.lastOrNull()
                    if (last is ChatItem.AssistantMessage && last.streaming) {
                        list[list.lastIndex] = last.copy(streaming = false)
                    }
                }
            }

            is McxEvent.ToolStart -> {
                mutateTranscript { list ->
                    finalizeStreamingAssistant(list)
                    list.add(
                        ChatItem.ToolCard(
                            id = idGen.getAndIncrement(),
                            label = ev.label,
                            running = true
                        )
                    )
                }
            }

            is McxEvent.ToolResult -> {
                mutateTranscript { list ->
                    val idx = list.indexOfLast { it is ChatItem.ToolCard && it.running }
                    if (idx >= 0) {
                        val prev = list[idx] as ChatItem.ToolCard
                        list[idx] = prev.copy(
                            label = ev.label.ifBlank { prev.label },
                            running = false,
                            ok = ev.ok,
                            summary = ev.summary
                        )
                    } else {
                        list.add(
                            ChatItem.ToolCard(
                                id = idGen.getAndIncrement(),
                                label = ev.label,
                                running = false,
                                ok = ev.ok,
                                summary = ev.summary
                            )
                        )
                    }
                }
            }

            is McxEvent.Diff -> {
                mutateTranscript { list ->
                    list.add(
                        ChatItem.DiffCard(
                            id = idGen.getAndIncrement(),
                            relPath = ev.relPath,
                            removed = ev.removed,
                            added = ev.added
                        )
                    )
                }
            }

            is McxEvent.Plan -> {
                mutateTranscript { list ->
                    list.add(
                        ChatItem.PlanCard(
                            id = idGen.getAndIncrement(),
                            explanation = ev.explanation,
                            steps = ev.steps
                        )
                    )
                }
            }

            is McxEvent.ApprovalRequest -> {
                _ui.update { it.copy(pendingApproval = ev) }
            }

            is McxEvent.AskUserRequest -> {
                _ui.update { it.copy(pendingAskUser = ev) }
            }

            is McxEvent.Notice -> {
                if (ev.text.isNotBlank()) {
                    mutateTranscript { list ->
                        list.add(ChatItem.NoticeItem(id = idGen.getAndIncrement(), text = ev.text))
                    }
                }
            }

            is McxEvent.TurnDone -> {
                mutateTranscript { list ->
                    finalizeStreamingAssistant(list)
                    if (!ev.error.isNullOrBlank()) {
                        list.add(
                            ChatItem.NoticeItem(
                                id = idGen.getAndIncrement(),
                                text = "● ${ev.error}"
                            )
                        )
                    }
                }
                _ui.update {
                    it.copy(
                        busy = false,
                        queuedSteerCount = 0,
                        pendingApproval = null,
                        pendingAskUser = null
                    )
                }
                syncKeepAlive()
            }

            McxEvent.Heartbeat -> Unit
        }
    }

    private fun finalizeStreamingAssistant(list: MutableList<ChatItem>) {
        val last = list.lastOrNull()
        if (last is ChatItem.AssistantMessage && last.streaming) {
            list[list.lastIndex] = last.copy(streaming = false)
        }
    }

    private fun mutateTranscript(block: (MutableList<ChatItem>) -> Unit) {
        val list = activeList()
        block(list)
        _ui.update { it.copy(items = list.toList()) }
    }

    fun addAttachments(uris: List<Uri>) {
        if (uris.isEmpty()) return
        val resolver = getApplication<Application>().contentResolver
        val added = mutableListOf<PendingAttachment>()
        val existingUris = _ui.value.pendingAttachments.map { it.uri }.toSet()
        for (uri in uris) {
            val uriStr = uri.toString()
            if (uriStr in existingUris) continue
            var name = "file"
            var size = -1L
            runCatching {
                resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE), null, null, null)?.use { c ->
                    if (c.moveToFirst()) {
                        val nameIdx = c.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                        val sizeIdx = c.getColumnIndex(OpenableColumns.SIZE)
                        if (nameIdx >= 0) name = c.getString(nameIdx) ?: name
                        if (sizeIdx >= 0 && !c.isNull(sizeIdx)) size = c.getLong(sizeIdx)
                    }
                }
            }
            if (size > 25L * 1024L * 1024L) {
                mutateTranscript { list ->
                    list.add(
                        ChatItem.NoticeItem(
                            id = idGen.getAndIncrement(),
                            text = "文件 $name 超过 25 MB 上限，已跳过"
                        )
                    )
                }
                continue
            }
            val mime = runCatching { resolver.getType(uri) }.getOrNull().orEmpty()
            val ext = name.substringAfterLast('.', "").lowercase()
            val isImg = mime.startsWith("image/") || ext in setOf("png", "jpg", "jpeg", "webp", "gif", "bmp")
            added.add(
                PendingAttachment(
                    uri = uriStr,
                    displayName = name,
                    sizeBytes = size,
                    isImage = isImg
                )
            )
        }
        if (added.isNotEmpty()) {
            _ui.update { it.copy(pendingAttachments = it.pendingAttachments + added) }
        }
    }

    fun removeAttachment(uri: String) {
        _ui.update { st ->
            st.copy(pendingAttachments = st.pendingAttachments.filterNot { it.uri == uri })
        }
    }

    fun sendInput(raw: String) {
        val text = raw.trim()
        val attachments = _ui.value.pendingAttachments
        if (text.isEmpty() && attachments.isEmpty()) return

        _ui.update { it.copy(pendingAttachments = emptyList(), uploading = attachments.isNotEmpty()) }

        viewModelScope.launch {
            val uploadedPaths = mutableListOf<String>()
            if (attachments.isNotEmpty()) {
                val resolver = getApplication<Application>().contentResolver
                val transport = activeTransport()
                for (att in attachments) {
                    val bytes = withContext(Dispatchers.IO) {
                        runCatching {
                            resolver.openInputStream(Uri.parse(att.uri))?.use { it.readBytes() }
                        }.getOrNull()
                    }
                    if (bytes == null || bytes.isEmpty()) {
                        mutateTranscript { list ->
                            list.add(
                                ChatItem.NoticeItem(
                                    id = idGen.getAndIncrement(),
                                    text = "读取文件失败：${att.displayName}"
                                )
                            )
                        }
                        continue
                    }
                    val up = transport.uploadFile(att.displayName, bytes)
                    up.onSuccess { relPath ->
                        if (relPath.isNotBlank()) uploadedPaths.add(relPath)
                    }.onFailure { err ->
                        mutateTranscript { list ->
                            list.add(
                                ChatItem.NoticeItem(
                                    id = idGen.getAndIncrement(),
                                    text = "上传 ${att.displayName} 失败：${err.message ?: "未知错误"}"
                                )
                            )
                        }
                    }
                }
                _ui.update { it.copy(uploading = false) }
                if (uploadedPaths.isEmpty() && text.isEmpty()) return@launch
            }

            val finalPrompt = when {
                uploadedPaths.isEmpty() -> text
                text.isEmpty() -> "请查看我上传的文件： ${uploadedPaths.joinToString(" ")}"
                else -> "$text\n\n[已上传文件] ${uploadedPaths.joinToString(" ")}"
            }

            val displayBubble = when {
                uploadedPaths.isEmpty() -> text
                text.isEmpty() -> "📎 ${attachments.joinToString(" · ") { it.displayName }}"
                else -> "$text\n📎 ${attachments.joinToString(" · ") { it.displayName }}"
            }

            val msgId = idGen.getAndIncrement()
            mutateTranscript { list ->
                list.add(ChatItem.UserMessage(id = msgId, text = displayBubble))
            }

            val res = activeTransport().sendTurn(finalPrompt)
            res.onSuccess { steered ->
                if (steered) {
                    mutateTranscript { list ->
                        val idx = list.indexOfLast { it.id == msgId }
                        if (idx >= 0 && list[idx] is ChatItem.UserMessage) {
                            list[idx] = (list[idx] as ChatItem.UserMessage).copy(steered = true)
                        }
                    }
                    _ui.update { it.copy(queuedSteerCount = it.queuedSteerCount + 1) }
                } else {
                    syncKeepAlive()
                }
            }
            res.onFailure { err ->
                mutateTranscript { list ->
                    list.add(
                        ChatItem.NoticeItem(
                            id = idGen.getAndIncrement(),
                            text = "发送失败：${err.message ?: "未知错误"}"
                        )
                    )
                }
            }
        }
    }

    fun openSessions() {
        _ui.update {
            it.copy(
                showSessions = true,
                loadingSessions = true,
                sessionsError = null
            )
        }
        viewModelScope.launch {
            val res = activeTransport().listSessions()
            res.onSuccess { list ->
                _ui.update { it.copy(loadingSessions = false, sessions = list) }
            }.onFailure { err ->
                _ui.update {
                    it.copy(
                        loadingSessions = false,
                        sessionsError = err.message ?: "读取历史会话失败"
                    )
                }
            }
        }
    }

    fun dismissSessions() {
        _ui.update { it.copy(showSessions = false) }
    }

    fun resumeSession(sessionId: String) {
        _ui.update { it.copy(showSessions = false) }
        viewModelScope.launch {
            val res = activeTransport().resumeSession(sessionId)
            res.onSuccess { resumed ->
                mutateTranscript { list ->
                    list.clear()
                    resumed.messages.forEach { msg ->
                        if (msg.role == "user") {
                            list.add(ChatItem.UserMessage(id = idGen.getAndIncrement(), text = msg.text))
                        } else {
                            list.add(
                                ChatItem.AssistantMessage(
                                    id = idGen.getAndIncrement(),
                                    text = msg.text,
                                    streaming = false
                                )
                            )
                        }
                    }
                    list.add(
                        ChatItem.NoticeItem(
                            id = idGen.getAndIncrement(),
                            text = "● 已恢复会话：${resumed.title}"
                        )
                    )
                }
            }.onFailure { err ->
                mutateTranscript { list ->
                    list.add(
                        ChatItem.NoticeItem(
                            id = idGen.getAndIncrement(),
                            text = "恢复失败：${err.message ?: "未知错误"}"
                        )
                    )
                }
            }
        }
    }

    fun startNewSession() {
        _ui.update { it.copy(showSessions = false) }
        mutateTranscript { list -> list.clear() }
        viewModelScope.launch {
            activeTransport().sendTurn("/clear")
        }
    }

    private fun syncKeepAlive() {
        val st = _ui.value
        val active = st.busy || (st.mode == AppMode.REMOTE && st.connectionState == ConnectionState.ONLINE)
        val statusText = when {
            st.busy && st.mode == AppMode.REMOTE -> "电脑端任务执行中…"
            st.busy -> "手机本机任务执行中…"
            st.mode == AppMode.REMOTE -> "已连接电脑端 mcx --serve"
            else -> "MCX 空闲"
        }
        McxKeepAliveService.sync(getApplication(), active, statusText)
    }

    fun respondApproval(decision: String) {
        val req = _ui.value.pendingApproval ?: return
        _ui.update { it.copy(pendingApproval = null) }
        viewModelScope.launch {
            activeTransport().respondApproval(req.id, decision)
        }
    }

    fun respondAskUser(selected: Int?, customText: String?, cancelled: Boolean) {
        val req = _ui.value.pendingAskUser ?: return
        _ui.update { it.copy(pendingAskUser = null) }
        viewModelScope.launch {
            activeTransport().respondAskUser(req.id, selected, customText, cancelled)
        }
    }

    fun cancel(scope: String) {
        viewModelScope.launch {
            activeTransport().cancel(scope)
        }
    }

    fun openSettings() {
        _ui.update { it.copy(showSettings = true, healthResult = null) }
    }

    fun closeSettings() {
        _ui.update { it.copy(showSettings = false) }
    }

    fun saveSettings(updated: AppSettings) {
        val merged = updated.copy(lastMode = _ui.value.mode)
        store.save(merged)
        _ui.update {
            it.copy(
                settings = merged,
                showSettings = false
            )
        }
        localTransport.updateSettings(merged)
        remoteTransport.updateSettings(merged)
        if (_ui.value.mode == AppMode.REMOTE) {
            remoteTransport.start(merged)
        } else {
            localTransport.start(merged)
        }
    }

    fun testRemoteHealth(serverUrl: String, bearerToken: String) {
        _ui.update { it.copy(testingHealth = true, healthResult = null) }
        viewModelScope.launch {
            val res = RemoteSseTransport.testHealth(serverUrl, bearerToken)
            _ui.update { it.copy(testingHealth = false, healthResult = res) }
        }
    }

    override fun onCleared() {
        super.onCleared()
        remoteTransport.stop()
        McxKeepAliveService.sync(getApplication(), false, "")
    }
}
