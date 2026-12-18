package com.mcx.mobile.engine

/**
 * Direct JNI bridge to `libmcx_android_ffi.so` (`crates/mcx-android-ffi`).
 */
object NativeBridge {
    @Volatile
    var isLoaded: Boolean = false
        private set

    init {
        isLoaded = runCatching {
            System.loadLibrary("mcx_android_ffi")
            true
        }.getOrDefault(false)
    }

    fun interface EventCallback {
        fun onEvent(eventJson: String)
    }

    external fun nativeInit(
        workspaceDir: String,
        configJson: String,
        callback: EventCallback
    ): String

    external fun nativeSendTurn(text: String): String

    external fun nativeRespondApproval(id: String, decisionJson: String): Boolean

    external fun nativeRespondAskUser(id: String, answerJson: String): Boolean

    external fun nativeCancel(scope: String): Boolean

    external fun nativeUpdateConfig(configJson: String): String

    external fun nativeGetStatusJson(): String

    external fun nativeListSessionsJson(): String

    external fun nativeResumeSessionJson(sessionId: String): String
}
