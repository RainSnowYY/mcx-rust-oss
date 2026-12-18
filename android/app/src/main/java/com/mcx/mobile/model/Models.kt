package com.mcx.mobile.model

import org.json.JSONArray
import org.json.JSONObject

enum class AppMode(val label: String) {
    PHONE("Phone"),
    REMOTE("PC Remote")
}

enum class ConnectionState {
    ONLINE,
    CONNECTING,
    OFFLINE
}

data class PlanStepUi(
    val step: String,
    val status: String
)

data class AskUserOptionUi(
    val label: String,
    val description: String
)

data class AppSettings(
    // Phone Local
    val baseUrl: String = "https://api.deepseek.com/v1",
    val apiKey: String = "",
    val model: String = "deepseek-chat",
    val apiMode: String = "chat",
    val approvalMode: String = "ask",
    // PC Remote
    val serverUrl: String = "",
    val bearerToken: String = "",
    // Last active mode
    val lastMode: AppMode = AppMode.PHONE
) {
    fun toLocalConfigJson(): String {
        return JSONObject().apply {
            put("baseUrl", baseUrl.trim())
            put("apiKey", apiKey.trim())
            put("model", model.trim())
            put("apiMode", apiMode.trim())
            put("approvalMode", approvalMode.trim())
        }.toString()
    }
}


data class PendingAttachment(
    val uri: String,
    val displayName: String,
    val sizeBytes: Long,
    val isImage: Boolean
)

data class HealthCheckResult(
    val ok: Boolean,
    val rttMs: Long,
    val cwd: String = "",
    val model: String = "",
    val approval: String = "",
    val error: String? = null
)

data class SessionSummaryUi(
    val id: String,
    val title: String,
    val cwd: String,
    val model: String,
    val turnCount: Int,
    val updatedAt: Long,
    val relativeTime: String,
    val current: Boolean
) {
    companion object {
        fun listFromJson(obj: JSONObject): List<SessionSummaryUi> {
            val arr = obj.optJSONArray("sessions") ?: return emptyList()
            return buildList {
                for (i in 0 until arr.length()) {
                    val item = arr.optJSONObject(i) ?: continue
                    add(
                        SessionSummaryUi(
                            id = item.optString("id", ""),
                            title = item.optString("title", ""),
                            cwd = item.optString("cwd", ""),
                            model = item.optString("model", ""),
                            turnCount = item.optInt("turn_count", 0),
                            updatedAt = item.optLong("updated_at", 0L),
                            relativeTime = item.optString("relative_time", ""),
                            current = item.optBoolean("current", false)
                        )
                    )
                }
            }
        }
    }
}

data class ReplayMessageUi(
    val role: String,
    val text: String
)

data class ResumedSessionUi(
    val sessionId: String,
    val title: String,
    val messages: List<ReplayMessageUi>
) {
    companion object {
        fun fromJson(obj: JSONObject): ResumedSessionUi {
            val arr = obj.optJSONArray("messages") ?: JSONArray()
            val msgs = buildList {
                for (i in 0 until arr.length()) {
                    val item = arr.optJSONObject(i) ?: continue
                    add(
                        ReplayMessageUi(
                            role = item.optString("role", "assistant"),
                            text = item.optString("text", "")
                        )
                    )
                }
            }
            return ResumedSessionUi(
                sessionId = obj.optString("session_id", ""),
                title = obj.optString("title", ""),
                messages = msgs
            )
        }
    }
}


/**
 * Canonical dual-mode event parsed identically from JNI (Phone Local) and SSE (PC Remote).
 */
sealed class McxEvent {
    data class Status(
        val mode: String,
        val model: String,
        val cwd: String,
        val approval: String,
        val computer: String,
        val busy: Boolean,
        val tokens: Long,
        val contextWindow: Int
    ) : McxEvent()

    data class ReasoningDelta(val text: String) : McxEvent()
    data class TextDelta(val text: String) : McxEvent()
    data object TextDone : McxEvent()
    data class ToolStart(val label: String) : McxEvent()
    data class ToolResult(val label: String, val ok: Boolean, val summary: String) : McxEvent()
    data class Diff(val relPath: String, val removed: List<String>, val added: List<String>) : McxEvent()
    data class Plan(val explanation: String, val steps: List<PlanStepUi>) : McxEvent()
    data class ApprovalRequest(
        val id: String,
        val tool: String,
        val risk: String,
        val target: String,
        val summary: String
    ) : McxEvent()

    data class AskUserRequest(
        val id: String,
        val question: String,
        val options: List<AskUserOptionUi>
    ) : McxEvent()

    data class Notice(val text: String) : McxEvent()
    data class TurnDone(val ok: Boolean, val elapsedMs: Long, val error: String?) : McxEvent()
    data object Heartbeat : McxEvent()

    companion object {
        fun fromJson(raw: String): McxEvent? {
            val obj = runCatching { JSONObject(raw) }.getOrNull() ?: return null
            return when (obj.optString("type")) {
                "status" -> Status(
                    mode = obj.optString("mode", "phone"),
                    model = obj.optString("model", ""),
                    cwd = obj.optString("cwd", ""),
                    approval = obj.optString("approval", "ask"),
                    computer = obj.optString("computer", "off"),
                    busy = obj.optBoolean("busy", false),
                    tokens = obj.optLong("tokens", 0L),
                    contextWindow = obj.optInt("context_window", 128000)
                )
                "reasoning_delta" -> ReasoningDelta(obj.optString("text", ""))
                "text_delta" -> TextDelta(obj.optString("text", ""))
                "text_done" -> TextDone
                "tool_start" -> ToolStart(obj.optString("label", ""))
                "tool_result" -> ToolResult(
                    label = obj.optString("label", ""),
                    ok = obj.optBoolean("ok", true),
                    summary = obj.optString("summary", "")
                )
                "diff" -> Diff(
                    relPath = obj.optString("rel_path", ""),
                    removed = obj.optJSONArray("removed").toStringList(),
                    added = obj.optJSONArray("added").toStringList()
                )
                "plan" -> {
                    val arr = obj.optJSONArray("steps") ?: JSONArray()
                    val steps = buildList {
                        for (i in 0 until arr.length()) {
                            val item = arr.optJSONObject(i) ?: continue
                            add(
                                PlanStepUi(
                                    step = item.optString("step", ""),
                                    status = item.optString("status", "pending")
                                )
                            )
                        }
                    }
                    Plan(obj.optString("explanation", ""), steps)
                }
                "approval_request" -> ApprovalRequest(
                    id = obj.optString("id", ""),
                    tool = obj.optString("tool", ""),
                    risk = obj.optString("risk", "workspace_write"),
                    target = obj.optString("target", ""),
                    summary = obj.optString("summary", "")
                )
                "ask_user_request" -> {
                    val arr = obj.optJSONArray("options") ?: JSONArray()
                    val options = buildList {
                        for (i in 0 until arr.length()) {
                            val item = arr.optJSONObject(i) ?: continue
                            add(
                                AskUserOptionUi(
                                    label = item.optString("label", ""),
                                    description = item.optString("description", "")
                                )
                            )
                        }
                    }
                    AskUserRequest(
                        id = obj.optString("id", ""),
                        question = obj.optString("question", ""),
                        options = options
                    )
                }
                "notice" -> Notice(obj.optString("text", ""))
                "turn_done" -> TurnDone(
                    ok = obj.optBoolean("ok", true),
                    elapsedMs = obj.optLong("elapsed_ms", 0L),
                    error = if (obj.isNull("error")) null else obj.optString("error", "").ifBlank { null }
                )
                "heartbeat" -> Heartbeat
                else -> null
            }
        }

        private fun JSONArray?.toStringList(): List<String> {
            if (this == null) return emptyList()
            return buildList {
                for (i in 0 until length()) {
                    add(optString(i, ""))
                }
            }
        }
    }
}

sealed class ChatItem {
    abstract val id: Long

    data class UserMessage(
        override val id: Long,
        val text: String,
        val steered: Boolean = false
    ) : ChatItem()

    data class AssistantMessage(
        override val id: Long,
        val reasoning: String = "",
        val text: String = "",
        val streaming: Boolean = true
    ) : ChatItem()

    data class ToolCard(
        override val id: Long,
        val label: String,
        val running: Boolean = true,
        val ok: Boolean = true,
        val summary: String = ""
    ) : ChatItem()

    data class DiffCard(
        override val id: Long,
        val relPath: String,
        val removed: List<String>,
        val added: List<String>
    ) : ChatItem()

    data class PlanCard(
        override val id: Long,
        val explanation: String,
        val steps: List<PlanStepUi>
    ) : ChatItem()

    data class NoticeItem(
        override val id: Long,
        val text: String
    ) : ChatItem()
}
