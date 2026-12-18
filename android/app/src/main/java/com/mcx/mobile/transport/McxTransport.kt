package com.mcx.mobile.transport

import com.mcx.mobile.engine.NativeBridge
import com.mcx.mobile.model.AppSettings
import com.mcx.mobile.model.ConnectionState
import com.mcx.mobile.model.HealthCheckResult
import com.mcx.mobile.model.McxEvent
import com.mcx.mobile.model.ResumedSessionUi
import com.mcx.mobile.model.SessionSummaryUi
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import okhttp3.Response
import okhttp3.sse.EventSource
import okhttp3.sse.EventSourceListener
import okhttp3.sse.EventSources
import org.json.JSONObject
import java.io.File
import java.net.URLEncoder
import java.util.concurrent.TimeUnit

interface McxTransport {
    val events: SharedFlow<McxEvent>
    val connectionState: StateFlow<ConnectionState>

    fun start(settings: AppSettings)
    fun updateSettings(settings: AppSettings)
    fun stop()

    suspend fun sendTurn(text: String): Result<Boolean>
    suspend fun respondApproval(id: String, decision: String, reason: String? = null): Result<Unit>
    suspend fun respondAskUser(
        id: String,
        selected: Int?,
        customText: String?,
        cancelled: Boolean
    ): Result<Unit>

    suspend fun cancel(scope: String): Result<Unit>
    suspend fun listSessions(): Result<List<SessionSummaryUi>>
    suspend fun resumeSession(sessionId: String): Result<ResumedSessionUi>
    suspend fun uploadFile(filename: String, bytes: ByteArray): Result<String>
}

/**
 * Phone Local transport backed by embedded `libmcx_android_ffi.so`.
 */
class LocalEngineTransport(
    private val workspaceDir: File
) : McxTransport {
    private val _events = MutableSharedFlow<McxEvent>(extraBufferCapacity = 256)
    override val events: SharedFlow<McxEvent> = _events.asSharedFlow()

    private val _connectionState = MutableStateFlow(ConnectionState.OFFLINE)
    override val connectionState: StateFlow<ConnectionState> = _connectionState.asStateFlow()

    @Volatile
    private var initialized = false

    override fun start(settings: AppSettings) {
        if (!NativeBridge.isLoaded) {
            _connectionState.value = ConnectionState.OFFLINE
            _events.tryEmit(McxEvent.Notice("Native Rust engine library not found (build via GitHub Actions arm64-v8a)."))
            return
        }
        workspaceDir.mkdirs()
        if (!initialized) {
            val res = NativeBridge.nativeInit(
                workspaceDir.absolutePath,
                settings.toLocalConfigJson()
            ) { rawJson ->
                McxEvent.fromJson(rawJson)?.let { _events.tryEmit(it) }
            }
            val ok = runCatching { JSONObject(res).optBoolean("ok", false) }.getOrDefault(false)
            initialized = ok
            _connectionState.value = if (ok) ConnectionState.ONLINE else ConnectionState.OFFLINE
            if (!ok) {
                val err = runCatching { JSONObject(res).optString("error") }.getOrDefault("init failed")
                _events.tryEmit(McxEvent.Notice("Local engine init error: $err"))
            }
        } else {
            updateSettings(settings)
            _connectionState.value = ConnectionState.ONLINE
        }
    }

    override fun updateSettings(settings: AppSettings) {
        if (!NativeBridge.isLoaded || !initialized) return
        NativeBridge.nativeUpdateConfig(settings.toLocalConfigJson())
    }

    override fun stop() {
        // Keep embedded Rust runtime warm in-process so switching back to Phone is instant.
    }

    override suspend fun sendTurn(text: String): Result<Boolean> = withContext(Dispatchers.IO) {
        if (!initialized) return@withContext Result.failure(IllegalStateException("Engine not initialized"))
        val raw = NativeBridge.nativeSendTurn(text)
        val obj = runCatching { JSONObject(raw) }.getOrNull()
        if (obj?.optBoolean("ok") == true) {
            Result.success(obj.optBoolean("steered", false))
        } else {
            Result.failure(IllegalStateException(obj?.optString("error") ?: "sendTurn failed"))
        }
    }

    override suspend fun respondApproval(id: String, decision: String, reason: String?): Result<Unit> =
        withContext(Dispatchers.IO) {
            val payload = JSONObject().apply {
                put("id", id)
                put("decision", decision)
                if (reason != null) put("reason", reason)
            }.toString()
            if (NativeBridge.nativeRespondApproval(id, payload)) {
                Result.success(Unit)
            } else {
                Result.failure(IllegalStateException("approval id not pending"))
            }
        }

    override suspend fun respondAskUser(
        id: String,
        selected: Int?,
        customText: String?,
        cancelled: Boolean
    ): Result<Unit> = withContext(Dispatchers.IO) {
        val payload = JSONObject().apply {
            put("id", id)
            if (selected != null) put("selected", selected) else put("selected", JSONObject.NULL)
            if (customText != null) put("custom_text", customText) else put("custom_text", JSONObject.NULL)
            put("cancelled", cancelled)
        }.toString()
        if (NativeBridge.nativeRespondAskUser(id, payload)) {
            Result.success(Unit)
        } else {
            Result.failure(IllegalStateException("ask_user id not pending"))
        }
    }

    override suspend fun cancel(scope: String): Result<Unit> = withContext(Dispatchers.IO) {
        if (NativeBridge.nativeCancel(scope)) {
            Result.success(Unit)
        } else {
            Result.failure(IllegalStateException("cancel failed"))
        }
    }

    override suspend fun listSessions(): Result<List<SessionSummaryUi>> = withContext(Dispatchers.IO) {
        if (!NativeBridge.isLoaded) {
            return@withContext Result.failure(IllegalStateException("libmcx_android_ffi.so 未加载"))
        }
        val raw = NativeBridge.nativeListSessionsJson()
        val json = runCatching { JSONObject(raw) }.getOrElse { JSONObject() }
        if (json.optBoolean("ok", false)) {
            Result.success(SessionSummaryUi.listFromJson(json))
        } else {
            Result.failure(IllegalStateException(json.optString("error", "获取历史会话失败")))
        }
    }

    override suspend fun resumeSession(sessionId: String): Result<ResumedSessionUi> = withContext(Dispatchers.IO) {
        if (!NativeBridge.isLoaded) {
            return@withContext Result.failure(IllegalStateException("libmcx_android_ffi.so 未加载"))
        }
        val raw = NativeBridge.nativeResumeSessionJson(sessionId)
        val json = runCatching { JSONObject(raw) }.getOrElse { JSONObject() }
        if (json.optBoolean("ok", false)) {
            Result.success(ResumedSessionUi.fromJson(json))
        } else {
            Result.failure(IllegalStateException(json.optString("error", "恢复会话失败")))
        }
    }

    override suspend fun uploadFile(filename: String, bytes: ByteArray): Result<String> =
        withContext(Dispatchers.IO) {
            runCatching {
                val uploadsDir = File(workspaceDir, "uploads")
                uploadsDir.mkdirs()
                val safeName = sanitizeFilename(filename)
                val finalName = "${System.currentTimeMillis()}_$safeName"
                val dest = File(uploadsDir, finalName)
                dest.writeBytes(bytes)
                "uploads/$finalName"
            }
        }
}

/**
 * PC Remote transport backed by `mcx --serve` HTTP/1.1 + SSE with exponential backoff auto-reconnect
 * designed for campus Wi-Fi & Tailscale relay resilience.
 */
class RemoteSseTransport(
    private val scope: CoroutineScope
) : McxTransport {
    private val _events = MutableSharedFlow<McxEvent>(extraBufferCapacity = 256)
    override val events: SharedFlow<McxEvent> = _events.asSharedFlow()

    private val _connectionState = MutableStateFlow(ConnectionState.OFFLINE)
    override val connectionState: StateFlow<ConnectionState> = _connectionState.asStateFlow()

    private val apiClient = OkHttpClient.Builder()
        .connectTimeout(6, TimeUnit.SECONDS)
        .readTimeout(15, TimeUnit.SECONDS)
        .writeTimeout(10, TimeUnit.SECONDS)
        .build()

    private val sseClient = OkHttpClient.Builder()
        .connectTimeout(8, TimeUnit.SECONDS)
        .readTimeout(0, TimeUnit.MILLISECONDS) // long-lived SSE stream
        .retryOnConnectionFailure(true)
        .build()

    private val jsonMediaType = "application/json; charset=utf-8".toMediaType()

    @Volatile
    private var currentSettings: AppSettings = AppSettings()

    @Volatile
    private var activeEventSource: EventSource? = null

    private var reconnectJob: Job? = null
    private var stopped = true
    private var backoffMs = 1000L

    override fun start(settings: AppSettings) {
        currentSettings = settings
        stopped = false
        backoffMs = 1000L
        connectSse()
    }

    override fun updateSettings(settings: AppSettings) {
        val changed = settings.serverUrl != currentSettings.serverUrl ||
            settings.bearerToken != currentSettings.bearerToken
        currentSettings = settings
        if (changed && !stopped) {
            stop()
            start(settings)
        }
    }

    override fun stop() {
        stopped = true
        reconnectJob?.cancel()
        reconnectJob = null
        activeEventSource?.cancel()
        activeEventSource = null
        _connectionState.value = ConnectionState.OFFLINE
    }

    private fun baseUrl(): String = currentSettings.serverUrl.trim().trimEnd('/')

    private fun connectSse() {
        val url = baseUrl()
        val token = currentSettings.bearerToken.trim()
        if (url.isBlank() || token.isBlank()) {
            _connectionState.value = ConnectionState.OFFLINE
            return
        }

        activeEventSource?.cancel()
        _connectionState.value = ConnectionState.CONNECTING

        val req = Request.Builder()
            .url("$url/api/v1/events")
            .header("Authorization", "Bearer $token")
            .header("Accept", "text/event-stream")
            .build()

        val factory = EventSources.createFactory(sseClient)
        activeEventSource = factory.newEventSource(req, object : EventSourceListener() {
            override fun onOpen(eventSource: EventSource, response: Response) {
                backoffMs = 1000L
                _connectionState.value = ConnectionState.ONLINE
            }

            override fun onEvent(
                eventSource: EventSource,
                id: String?,
                type: String?,
                data: String
            ) {
                backoffMs = 1000L
                _connectionState.value = ConnectionState.ONLINE
                McxEvent.fromJson(data)?.let { _events.tryEmit(it) }
            }

            override fun onClosed(eventSource: EventSource) {
                scheduleReconnect()
            }

            override fun onFailure(eventSource: EventSource, t: Throwable?, response: Response?) {
                if (response?.code == 401) {
                    _connectionState.value = ConnectionState.OFFLINE
                    _events.tryEmit(McxEvent.Notice("PC Remote auth failed (401): check Bearer Token in Settings."))
                    return
                }
                scheduleReconnect()
            }
        })
    }

    private fun scheduleReconnect() {
        if (stopped) return
        _connectionState.value = ConnectionState.CONNECTING
        reconnectJob?.cancel()
        val waitMs = backoffMs
        backoffMs = (backoffMs * 2).coerceAtMost(15_000L)
        reconnectJob = scope.launch {
            delay(waitMs)
            if (isActive && !stopped) {
                connectSse()
            }
        }
    }

    private suspend fun postJson(path: String, body: JSONObject): Result<JSONObject> =
        withContext(Dispatchers.IO) {
            val url = baseUrl()
            val token = currentSettings.bearerToken.trim()
            if (url.isBlank() || token.isBlank()) {
                return@withContext Result.failure(IllegalStateException("Configure PC Server URL & Token in Settings"))
            }
            runCatching {
                val req = Request.Builder()
                    .url("$url$path")
                    .header("Authorization", "Bearer $token")
                    .post(body.toString().toRequestBody(jsonMediaType))
                    .build()
                apiClient.newCall(req).execute().use { resp ->
                    val raw = resp.body?.string().orEmpty()
                    val json = runCatching { JSONObject(raw) }.getOrElse { JSONObject() }
                    if (!resp.isSuccessful) {
                        val msg = json.optString("error").ifBlank { "HTTP ${resp.code}" }
                        throw IllegalStateException(msg)
                    }
                    json
                }
            }
        }

    override suspend fun sendTurn(text: String): Result<Boolean> {
        return postJson("/api/v1/turn", JSONObject().put("text", text))
            .map { it.optBoolean("steered", false) }
    }

    override suspend fun respondApproval(id: String, decision: String, reason: String?): Result<Unit> {
        val body = JSONObject().apply {
            put("id", id)
            put("decision", decision)
            if (reason != null) put("reason", reason)
        }
        return postJson("/api/v1/approval", body).map { Unit }
    }

    override suspend fun respondAskUser(
        id: String,
        selected: Int?,
        customText: String?,
        cancelled: Boolean
    ): Result<Unit> {
        val body = JSONObject().apply {
            put("id", id)
            if (selected != null) put("selected", selected) else put("selected", JSONObject.NULL)
            if (customText != null) put("custom_text", customText) else put("custom_text", JSONObject.NULL)
            put("cancelled", cancelled)
        }
        return postJson("/api/v1/ask_user", body).map { Unit }
    }

    override suspend fun cancel(scope: String): Result<Unit> {
        return postJson("/api/v1/cancel", JSONObject().put("scope", scope)).map { Unit }
    }

    private suspend fun getJson(path: String): Result<JSONObject> = withContext(Dispatchers.IO) {
        val base = currentSettings.serverUrl.trim().trimEnd('/')
        val tok = currentSettings.bearerToken.trim()
        if (base.isBlank() || tok.isBlank()) {
            return@withContext Result.failure(IllegalStateException("请先在设置中配置 PC Server URL 与 Token"))
        }
        try {
            val req = Request.Builder()
                .url("$base$path")
                .header("Authorization", "Bearer $tok")
                .get()
                .build()
            apiClient.newCall(req).execute().use { resp ->
                val raw = resp.body?.string().orEmpty()
                val json = runCatching { JSONObject(raw) }.getOrElse { JSONObject() }
                if (!resp.isSuccessful) {
                    Result.failure(IllegalStateException("HTTP ${resp.code}: ${json.optString("error", raw)}"))
                } else {
                    Result.success(json)
                }
            }
        } catch (e: Exception) {
            Result.failure(e)
        }
    }

    override suspend fun listSessions(): Result<List<SessionSummaryUi>> {
        return getJson("/api/v1/sessions").map { SessionSummaryUi.listFromJson(it) }
    }

    override suspend fun resumeSession(sessionId: String): Result<ResumedSessionUi> {
        return postJson("/api/v1/sessions/resume", JSONObject().put("id", sessionId))
            .map { ResumedSessionUi.fromJson(it) }
    }

    override suspend fun uploadFile(filename: String, bytes: ByteArray): Result<String> =
        withContext(Dispatchers.IO) {
            val base = currentSettings.serverUrl.trim().trimEnd('/')
            val tok = currentSettings.bearerToken.trim()
            if (base.isBlank() || tok.isBlank()) {
                return@withContext Result.failure(IllegalStateException("请先在设置中配置 PC Server URL 与 Token"))
            }
            try {
                val encodedName = URLEncoder.encode(filename, "UTF-8")
                val body = bytes.toRequestBody("application/octet-stream".toMediaType())
                val req = Request.Builder()
                    .url("$base/api/v1/upload")
                    .header("Authorization", "Bearer $tok")
                    .header("X-Filename", encodedName)
                    .post(body)
                    .build()
                apiClient.newCall(req).execute().use { resp ->
                    val raw = resp.body?.string().orEmpty()
                    val json = runCatching { JSONObject(raw) }.getOrElse { JSONObject() }
                    if (!resp.isSuccessful || !json.optBoolean("ok", false)) {
                        Result.failure(
                            IllegalStateException("HTTP ${resp.code}: ${json.optString("error", raw)}")
                        )
                    } else {
                        Result.success(json.optString("rel_path", ""))
                    }
                }
            } catch (e: Exception) {
                Result.failure(e)
            }
        }

    companion object {
        suspend fun testHealth(serverUrl: String, bearerToken: String): HealthCheckResult =
            withContext(Dispatchers.IO) {
                val cleanUrl = serverUrl.trim().trimEnd('/')
                val cleanTok = bearerToken.trim()
                if (cleanUrl.isBlank() || cleanTok.isBlank()) {
                    return@withContext HealthCheckResult(
                        ok = false,
                        rttMs = 0,
                        error = "请填写 PC Server URL 和 Bearer Token"
                    )
                }
                val client = OkHttpClient.Builder()
                    .connectTimeout(5, TimeUnit.SECONDS)
                    .readTimeout(5, TimeUnit.SECONDS)
                    .build()
                val start = System.currentTimeMillis()
                try {
                    val req = Request.Builder()
                        .url("$cleanUrl/api/v1/health")
                        .header("Authorization", "Bearer $cleanTok")
                        .get()
                        .build()
                    client.newCall(req).execute().use { resp ->
                        val rtt = System.currentTimeMillis() - start
                        val raw = resp.body?.string().orEmpty()
                        val json = runCatching { JSONObject(raw) }.getOrElse { JSONObject() }
                        if (!resp.isSuccessful) {
                            HealthCheckResult(
                                ok = false,
                                rttMs = rtt,
                                error = "HTTP ${resp.code}: ${json.optString("error", "Auth/Server error")}"
                            )
                        } else {
                            HealthCheckResult(
                                ok = json.optBoolean("ok", true),
                                rttMs = rtt,
                                cwd = json.optString("cwd", ""),
                                model = json.optString("model", ""),
                                approval = json.optString("approval", "")
                            )
                        }
                    }
                } catch (e: Exception) {
                    HealthCheckResult(
                        ok = false,
                        rttMs = System.currentTimeMillis() - start,
                        error = e.message ?: "连接失败"
                    )
                }
            }
    }
}


private fun sanitizeFilename(raw: String): String {
    val base = raw.substringAfterLast('/').substringAfterLast('\\').trim()
    val cleaned = buildString {
        for (ch in base) {
            if (ch.isWhitespace() || ch in listOf('/', '\\', ':', '*', '?', '"', '<', '>', '|')) {
                append('_')
            } else if (!ch.isISOControl()) {
                append(ch)
            }
        }
    }.trim('.', '_')
    return if (cleaned.isEmpty()) "upload.bin" else cleaned.take(120)
}
