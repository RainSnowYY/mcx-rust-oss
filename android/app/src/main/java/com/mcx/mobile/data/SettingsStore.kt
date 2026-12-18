package com.mcx.mobile.data

import android.content.Context
import com.mcx.mobile.model.AppMode
import com.mcx.mobile.model.AppSettings

class SettingsStore(context: Context) {
    private val prefs = context.getSharedPreferences("mcx_mobile_prefs", Context.MODE_PRIVATE)

    fun load(): AppSettings {
        val modeName = prefs.getString(KEY_LAST_MODE, AppMode.PHONE.name) ?: AppMode.PHONE.name
        val mode = runCatching { AppMode.valueOf(modeName) }.getOrDefault(AppMode.PHONE)
        return AppSettings(
            baseUrl = prefs.getString(KEY_BASE_URL, "https://api.deepseek.com/v1") ?: "https://api.deepseek.com/v1",
            apiKey = prefs.getString(KEY_API_KEY, "") ?: "",
            model = prefs.getString(KEY_MODEL, "deepseek-chat") ?: "deepseek-chat",
            apiMode = prefs.getString(KEY_API_MODE, "chat") ?: "chat",
            approvalMode = prefs.getString(KEY_APPROVAL_MODE, "ask") ?: "ask",
            serverUrl = prefs.getString(KEY_SERVER_URL, "") ?: "",
            bearerToken = prefs.getString(KEY_BEARER_TOKEN, "") ?: "",
            lastMode = mode
        )
    }

    fun save(settings: AppSettings) {
        prefs.edit()
            .putString(KEY_BASE_URL, settings.baseUrl.trim())
            .putString(KEY_API_KEY, settings.apiKey.trim())
            .putString(KEY_MODEL, settings.model.trim())
            .putString(KEY_API_MODE, settings.apiMode.trim())
            .putString(KEY_APPROVAL_MODE, settings.approvalMode.trim())
            .putString(KEY_SERVER_URL, settings.serverUrl.trim().trimEnd('/'))
            .putString(KEY_BEARER_TOKEN, settings.bearerToken.trim())
            .putString(KEY_LAST_MODE, settings.lastMode.name)
            .apply()
    }

    companion object {
        private const val KEY_BASE_URL = "base_url"
        private const val KEY_API_KEY = "api_key"
        private const val KEY_MODEL = "model"
        private const val KEY_API_MODE = "api_mode"
        private const val KEY_APPROVAL_MODE = "approval_mode"
        private const val KEY_SERVER_URL = "server_url"
        private const val KEY_BEARER_TOKEN = "bearer_token"
        private const val KEY_LAST_MODE = "last_mode"
    }
}
