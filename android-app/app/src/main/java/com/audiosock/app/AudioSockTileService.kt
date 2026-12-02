package com.audiosock.app

import android.content.Intent
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService

/**
 * Android Quick Settings Tile ("电脑音箱").
 * Lets the user toggle the receiver directly from the notification shade
 * without opening the Activity (zero UI memory overhead).
 */
class AudioSockTileService : TileService() {

    override fun onStartListening() {
        super.onStartListening()
        syncTile()
    }

    override fun onClick() {
        super.onClick()
        if (AudioSockService.isRunning) {
            startService(
                Intent(this, AudioSockService::class.java)
                    .setAction(AudioSockService.ACTION_STOP)
            )
        } else {
            val prefs = getSharedPreferences("audio_sock", MODE_PRIVATE)
            val port = prefs.getInt("port", 45678)
            val mode = prefs.getInt("mode", NativeAudioEngine.MODE_POWER_SAVING)
            val intent = Intent(this, AudioSockService::class.java).apply {
                action = AudioSockService.ACTION_START
                putExtra(AudioSockService.EXTRA_PORT, port)
                putExtra(AudioSockService.EXTRA_POWER_MODE, mode)
            }
            startForegroundService(intent)
        }
        syncTile()
    }

    private fun syncTile() {
        val tile = qsTile ?: return
        tile.state = if (AudioSockService.isRunning) Tile.STATE_ACTIVE else Tile.STATE_INACTIVE
        tile.label = "电脑音箱"
        tile.subtitle = if (AudioSockService.isRunning) "接收中" else "已关闭"
        tile.updateTile()
    }
}
