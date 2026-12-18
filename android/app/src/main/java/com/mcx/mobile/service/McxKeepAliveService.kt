package com.mcx.mobile.service

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import com.mcx.mobile.MainActivity
import com.mcx.mobile.R

/**
 * Lightweight foreground keep-alive service active only while a local turn runs
 * or PC Remote SSE is connected, preventing aggressive OEM background kills.
 */
class McxKeepAliveService : Service() {

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
            return START_NOT_STICKY
        }

        val statusText = intent?.getStringExtra(EXTRA_STATUS) ?: "MCX 正在后台保持连接"
        ensureChannel()

        val launchIntent = Intent(this, MainActivity::class.java).apply {
            this.flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        val pi = PendingIntent.getActivity(
            this,
            0,
            launchIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )

        val notification = NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_mcx_logo)
            .setContentTitle("MCX Mobile")
            .setContentText(statusText)
            .setOngoing(true)
            .setSilent(true)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .setContentIntent(pi)
            .build()

        runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                startForeground(
                    NOTIFICATION_ID,
                    notification,
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC
                )
            } else {
                startForeground(NOTIFICATION_ID, notification)
            }
        }.onFailure {
            stopSelf()
        }

        return START_NOT_STICKY
    }

    private fun ensureChannel() {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager ?: return
        if (nm.getNotificationChannel(CHANNEL_ID) == null) {
            val ch = NotificationChannel(
                CHANNEL_ID,
                "MCX 后台连接保活",
                NotificationManager.IMPORTANCE_LOW
            ).apply {
                description = "保持远程 SSE 连接与本机任务在切后台时不断开"
                setShowBadge(false)
            }
            nm.createNotificationChannel(ch)
        }
    }

    companion object {
        private const val CHANNEL_ID = "mcx_keepalive"
        private const val NOTIFICATION_ID = 3426
        private const val ACTION_START = "com.mcx.mobile.action.KEEPALIVE_START"
        private const val ACTION_STOP = "com.mcx.mobile.action.KEEPALIVE_STOP"
        private const val EXTRA_STATUS = "status"

        @Volatile
        private var lastActive: Boolean = false

        @Volatile
        private var lastStatus: String = ""

        fun sync(context: Context, active: Boolean, status: String) {
            if (active == lastActive && (!active || status == lastStatus)) return
            lastActive = active
            lastStatus = status
            runCatching {
                if (active) {
                    val intent = Intent(context, McxKeepAliveService::class.java).apply {
                        action = ACTION_START
                        putExtra(EXTRA_STATUS, status)
                    }
                    context.startForegroundService(intent)
                } else {
                    val intent = Intent(context, McxKeepAliveService::class.java).apply {
                        action = ACTION_STOP
                    }
                    context.startService(intent)
                }
            }
        }
    }
}
