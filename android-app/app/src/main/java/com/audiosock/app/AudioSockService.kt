package com.audiosock.app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.ComponentName
import android.content.Intent
import android.content.pm.ServiceInfo
import android.media.AudioAttributes
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.os.Build
import android.os.IBinder
import android.service.quicksettings.TileService

/**
 * Minimal ForegroundService hosting the native Rust/Oboe receiver.
 * Supports notification Mute/Stop actions and automatic AudioFocus ducking/muting.
 */
class AudioSockService : Service() {

    companion object {
        const val ACTION_START = "com.audiosock.app.START"
        const val ACTION_STOP = "com.audiosock.app.STOP"
        const val ACTION_TOGGLE_MUTE = "com.audiosock.app.TOGGLE_MUTE"
        const val ACTION_START_MIC = "com.audiosock.app.START_MIC"
        const val ACTION_STOP_MIC = "com.audiosock.app.STOP_MIC"
        const val EXTRA_PORT = "port"
        const val EXTRA_POWER_MODE = "power_mode"
        const val EXTRA_MIC_PORT = "mic_port"
        const val EXTRA_PC_IP = "pc_ip"

        private const val CHANNEL_ID = "audio_sock_playback"
        private const val NOTIF_ID = 1001

        @Volatile
        var isRunning: Boolean = false
            private set

        @Volatile
        var isMicRunning: Boolean = false
            private set

        @Volatile
        var isUserMuted: Boolean = false
            private set
    }

    private var audioManager: AudioManager? = null
    private var focusRequest: AudioFocusRequest? = null
    private var currentPort: Int = 45678
    private var focusLostMuted: Boolean = false

    private val deviceCallback = object : AudioDeviceCallback() {
        override fun onAudioDevicesAdded(addedDevices: Array<out AudioDeviceInfo>?) {
            pushHardwareCapability()
        }

        override fun onAudioDevicesRemoved(removedDevices: Array<out AudioDeviceInfo>?) {
            pushHardwareCapability()
        }
    }

    private val focusListener = AudioManager.OnAudioFocusChangeListener { change ->
        when (change) {
            AudioManager.AUDIOFOCUS_LOSS,
            AudioManager.AUDIOFOCUS_LOSS_TRANSIENT,
            AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK -> {
                focusLostMuted = true
                NativeAudioEngine.nativeSetMuted(true)
            }
            AudioManager.AUDIOFOCUS_GAIN -> {
                focusLostMuted = false
                NativeAudioEngine.nativeSetMuted(isUserMuted)
            }
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                stopReceiver()
                return START_NOT_STICKY
            }
            ACTION_TOGGLE_MUTE -> {
                isUserMuted = !isUserMuted
                NativeAudioEngine.nativeSetMuted(isUserMuted || focusLostMuted)
                refreshNotification()
                return START_STICKY
            }
            ACTION_START_MIC -> {
                val micPort = intent.getIntExtra(EXTRA_MIC_PORT, 45680)
                val pcIp = intent.getStringExtra(EXTRA_PC_IP) ?: ""
                ensureNotificationChannel()
                promoteForeground(withMic = true)
                val mgr = audioManager ?: getSystemService(AudioManager::class.java).also { audioManager = it }
                val cap = AudioHardwareProbe.detect(mgr)
                // Only engage VoiceCommunication hardware AEC when built-in speaker is active alongside mic.
                val useAec = isRunning && cap.outputLabel == "内置扬声器"
                isMicRunning = NativeAudioEngine.nativeStartMic(pcIp, micPort, true, useAec)
                refreshNotification()
                return START_STICKY
            }
            ACTION_STOP_MIC -> {
                NativeAudioEngine.nativeStopMic()
                isMicRunning = false
                if (!isRunning) {
                    stopForeground(STOP_FOREGROUND_REMOVE)
                    stopSelf()
                } else {
                    refreshNotification()
                }
                return START_STICKY
            }
            ACTION_START, null -> {
                currentPort = intent?.getIntExtra(EXTRA_PORT, 45678) ?: 45678
                val mode = intent?.getIntExtra(EXTRA_POWER_MODE, NativeAudioEngine.MODE_POWER_SAVING)
                    ?: NativeAudioEngine.MODE_POWER_SAVING
                isUserMuted = false
                focusLostMuted = false

                ensureNotificationChannel()
                promoteForeground(withMic = isMicRunning)

                requestAudioFocus()
                val model = "${Build.MANUFACTURER} ${Build.MODEL}".trim()
                isRunning = NativeAudioEngine.nativeStart(currentPort, mode, model)
                if (isRunning) {
                    audioManager?.registerAudioDeviceCallback(deviceCallback, null)
                    pushHardwareCapability()
                }
                updateQuickSettingsTile()
                if (!isRunning) {
                    abandonAudioFocus()
                    stopSelf()
                }
            }
        }
        return START_STICKY
    }

    private fun promoteForeground(withMic: Boolean) {
        val notification = buildNotification(currentPort)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R && withMic) {
            startForeground(
                NOTIF_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK or
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
            )
        } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(
                NOTIF_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK
            )
        } else {
            startForeground(NOTIF_ID, notification)
        }
    }

    private fun refreshNotification() {
        val mgr = getSystemService(NotificationManager::class.java) ?: return
        mgr.notify(NOTIF_ID, buildNotification(currentPort))
    }

    private fun requestAudioFocus() {
        val mgr = getSystemService(AudioManager::class.java) ?: return
        audioManager = mgr
        val attrs = AudioAttributes.Builder()
            .setUsage(AudioAttributes.USAGE_MEDIA)
            .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
            .build()
        val req = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
            .setAudioAttributes(attrs)
            .setOnAudioFocusChangeListener(focusListener)
            .build()
        focusRequest = req
        mgr.requestAudioFocus(req)
    }

    private fun abandonAudioFocus() {
        val req = focusRequest ?: return
        audioManager?.abandonAudioFocusRequest(req)
        focusRequest = null
    }

    private fun updateQuickSettingsTile() {
        try {
            TileService.requestListeningState(
                this,
                ComponentName(this, AudioSockTileService::class.java)
            )
        } catch (_: Exception) {
        }
    }

    private fun pushHardwareCapability() {
        val cap = AudioHardwareProbe.detect(audioManager)
        NativeAudioEngine.nativeSetOutputCapability(cap.maxSampleRate, cap.outputLabel)
    }

    private fun stopReceiver() {
        audioManager?.unregisterAudioDeviceCallback(deviceCallback)
        NativeAudioEngine.nativeStop()
        NativeAudioEngine.nativeStopMic()
        abandonAudioFocus()
        isRunning = false
        isMicRunning = false
        isUserMuted = false
        updateQuickSettingsTile()
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    override fun onDestroy() {
        audioManager?.unregisterAudioDeviceCallback(deviceCallback)
        NativeAudioEngine.nativeStop()
        NativeAudioEngine.nativeStopMic()
        abandonAudioFocus()
        isRunning = false
        isMicRunning = false
        isUserMuted = false
        updateQuickSettingsTile()
        super.onDestroy()
    }

    private fun ensureNotificationChannel() {
        val mgr = getSystemService(NotificationManager::class.java)
        if (mgr.getNotificationChannel(CHANNEL_ID) == null) {
            val ch = NotificationChannel(
                CHANNEL_ID,
                "Audio-Sock 音箱接收",
                NotificationManager.IMPORTANCE_LOW
            ).apply {
                setSound(null, null)
                enableVibration(false)
            }
            mgr.createNotificationChannel(ch)
        }
    }

    private fun buildNotification(port: Int): Notification {
        val openIntent = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE
        )
        val muteIntent = PendingIntent.getService(
            this,
            2,
            Intent(this, AudioSockService::class.java).setAction(ACTION_TOGGLE_MUTE),
            PendingIntent.FLAG_IMMUTABLE
        )
        val stopIntent = PendingIntent.getService(
            this,
            1,
            Intent(this, AudioSockService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE
        )

        val title = if (isUserMuted) "TinySpeaker 已静音" else "TinySpeaker 正在接收电脑音频"
        val muteLabel = if (isUserMuted) "恢复声音" else "静音"

        return Notification.Builder(this, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_speaker_tile)
            .setContentTitle(title)
            .setContentText("Wi-Fi / USB 端口 $port · 静音时自动挂起硬件")
            .setContentIntent(openIntent)
            .addAction(Notification.Action.Builder(null, muteLabel, muteIntent).build())
            .addAction(Notification.Action.Builder(null, "停止", stopIntent).build())
            .setOngoing(true)
            .build()
    }
}
