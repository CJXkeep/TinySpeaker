package com.audiosock.app

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.graphics.drawable.GradientDrawable
import android.media.AudioManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.provider.Settings
import android.view.View
import android.widget.Button
import android.widget.EditText
import android.widget.RadioGroup
import android.widget.TextView
import java.net.Inet4Address
import java.net.NetworkInterface

/**
 * Pure native dark-card Android Activity (zero Compose / AppCompat / Flutter).
 * Stops all UI polling immediately in `onStop()` so background battery overhead is zero.
 */
class MainActivity : Activity() {

    private lateinit var viewStatusDot: View
    private lateinit var tvStatus: TextView
    private lateinit var tvSubStatus: TextView
    private lateinit var tvLocalIp: TextView
    private lateinit var etPort: EditText
    private lateinit var rgMode: RadioGroup
    private lateinit var tvBatteryStatus: TextView
    private lateinit var btnBatteryWhitelist: Button
    private lateinit var tvMicStatus: TextView
    private lateinit var btnMicToggle: Button
    private lateinit var btnToggle: Button

    private val handler = Handler(Looper.getMainLooper())
    private val pollRunnable = object : Runnable {
        override fun run() {
            refreshStatus()
            handler.postDelayed(this, 450)
        }
    }

    @SuppressLint("BatteryLife")
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)

        viewStatusDot = findViewById(R.id.view_status_dot)
        tvStatus = findViewById(R.id.tv_status)
        tvSubStatus = findViewById(R.id.tv_sub_status)
        tvLocalIp = findViewById(R.id.tv_local_ip)
        etPort = findViewById(R.id.et_port)
        rgMode = findViewById(R.id.rg_power_mode)
        tvBatteryStatus = findViewById(R.id.tv_battery_status)
        btnBatteryWhitelist = findViewById(R.id.btn_battery_whitelist)
        tvMicStatus = findViewById(R.id.tv_mic_status)
        btnMicToggle = findViewById(R.id.btn_mic_toggle)
        btnToggle = findViewById(R.id.btn_toggle)

        val prefs = getSharedPreferences("audio_sock", MODE_PRIVATE)
        etPort.setText(prefs.getInt("port", 45678).toString())
        when (prefs.getInt("mode", NativeAudioEngine.MODE_POWER_SAVING)) {
            NativeAudioEngine.MODE_BALANCED -> rgMode.check(R.id.rb_balanced)
            NativeAudioEngine.MODE_LOW_LATENCY -> rgMode.check(R.id.rb_low_latency)
            else -> rgMode.check(R.id.rb_power_saving)
        }

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            if (checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS)
                != PackageManager.PERMISSION_GRANTED
            ) {
                requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 1)
            }
        }

        btnBatteryWhitelist.setOnClickListener {
            try {
                val intent = Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS).apply {
                    data = Uri.parse("package:$packageName")
                }
                startActivity(intent)
            } catch (_: Exception) {
                startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
            }
        }

        btnMicToggle.setOnClickListener {
            if (AudioSockService.isMicRunning) {
                startService(
                    Intent(this, AudioSockService::class.java)
                        .setAction(AudioSockService.ACTION_STOP_MIC)
                )
            } else {
                if (checkSelfPermission(Manifest.permission.RECORD_AUDIO)
                    != PackageManager.PERMISSION_GRANTED
                ) {
                    requestPermissions(arrayOf(Manifest.permission.RECORD_AUDIO), 2)
                    return@setOnClickListener
                }
                startForegroundService(
                    Intent(this, AudioSockService::class.java).apply {
                        action = AudioSockService.ACTION_START_MIC
                        putExtra(AudioSockService.EXTRA_MIC_PORT, 45680)
                    }
                )
            }
            handler.postDelayed({ refreshStatus() }, 150)
        }

        btnToggle.setOnClickListener {
            if (AudioSockService.isRunning) {
                startService(
                    Intent(this, AudioSockService::class.java)
                        .setAction(AudioSockService.ACTION_STOP)
                )
            } else {
                val port = etPort.text.toString().toIntOrNull() ?: 45678
                val mode = when (rgMode.checkedRadioButtonId) {
                    R.id.rb_balanced -> NativeAudioEngine.MODE_BALANCED
                    R.id.rb_low_latency -> NativeAudioEngine.MODE_LOW_LATENCY
                    else -> NativeAudioEngine.MODE_POWER_SAVING
                }
                prefs.edit().putInt("port", port).putInt("mode", mode).apply()

                val intent = Intent(this, AudioSockService::class.java).apply {
                    action = AudioSockService.ACTION_START
                    putExtra(AudioSockService.EXTRA_PORT, port)
                    putExtra(AudioSockService.EXTRA_POWER_MODE, mode)
                }
                startForegroundService(intent)
            }
            handler.postDelayed({ refreshStatus() }, 150)
        }
    }

    override fun onStart() {
        super.onStart()
        tvLocalIp.text = detectLocalIpv4()
        refreshBatteryCard()
        handler.post(pollRunnable)
    }

    override fun onStop() {
        // Hibernate UI completely when backgrounded or screen turns off.
        handler.removeCallbacks(pollRunnable)
        super.onStop()
    }

    private fun refreshBatteryCard() {
        val pm = getSystemService(PowerManager::class.java)
        val ignoring = pm?.isIgnoringBatteryOptimizations(packageName) == true
        if (ignoring) {
            tvBatteryStatus.text = "熄屏防杀：已放行 · 可长时间熄屏稳定听歌"
            tvBatteryStatus.setTextColor(Color.parseColor("#3FB950"))
            btnBatteryWhitelist.visibility = View.GONE
        } else {
            tvBatteryStatus.text = "熄屏防杀：未放行（系统熄屏后可能中断 Wi-Fi）"
            tvBatteryStatus.setTextColor(Color.parseColor("#D29922"))
            btnBatteryWhitelist.visibility = View.VISIBLE
        }
    }

    private fun setDotColor(hex: String) {
        val bg = GradientDrawable().apply {
            shape = GradientDrawable.OVAL
            setColor(Color.parseColor(hex))
        }
        viewStatusDot.background = bg
    }

    private fun refreshStatus() {
        val running = AudioSockService.isRunning
        val state = if (running) NativeAudioEngine.nativeGetState() else NativeAudioEngine.STATE_STOPPED
        val pkts = if (running) NativeAudioEngine.nativeGetPacketsReceived() else 0L
        val transportTag = when (if (running) NativeAudioEngine.nativeGetTransport() else 0) {
            NativeAudioEngine.TRANSPORT_USB -> "USB 有线 · 0 Wi-Fi 耗电"
            NativeAudioEngine.TRANSPORT_WIFI -> "Wi-Fi UDP 无线"
            else -> "等待 PC 端连接"
        }

        val cap = AudioHardwareProbe.detect(getSystemService(AudioManager::class.java))
        val capHint = "${cap.outputLabel} · 原生上限 ${cap.maxSampleRate / 1000} kHz"

        when (state) {
            NativeAudioEngine.STATE_PLAYING -> {
                setDotColor("#3FB950")
                tvStatus.text = "正在播放电脑音频"
                tvSubStatus.text = "$transportTag · $capHint · 已收 $pkts 帧"
            }
            NativeAudioEngine.STATE_SLEEPING -> {
                setDotColor("#60CDFF")
                tvStatus.text = "静音休眠待机中"
                tvSubStatus.text = "$transportTag · $capHint (已收 $pkts 帧)"
            }
            else -> {
                setDotColor("#6E7681")
                tvStatus.text = "未启动"
                tvSubStatus.text = "$capHint · 下拉磁贴「电脑音箱」也可一键开关"
            }
        }

        if (running) {
            btnToggle.text = "停止接收"
            btnToggle.setBackgroundResource(R.drawable.bg_btn_danger)
        } else {
            btnToggle.text = "启动音箱接收"
            btnToggle.setBackgroundResource(R.drawable.bg_btn_primary)
        }

        val micRunning = AudioSockService.isMicRunning
        val micState = if (micRunning) NativeAudioEngine.nativeGetMicState() else NativeAudioEngine.MIC_STATE_STOPPED
        val micPkts = if (micRunning) NativeAudioEngine.nativeGetMicPacketsSent() else 0L
        tvMicStatus.text = when (micState) {
            NativeAudioEngine.MIC_STATE_SENDING -> "正在发送语音到电脑 · 已发 $micPkts 帧 (ADPCM)"
            NativeAudioEngine.MIC_STATE_VAD_SLEEP -> "VAD 静音省电待机 · 说话即发 (已发 $micPkts 帧)"
            else -> "未开启 · 支持与音箱同时运行零干扰"
        }
        btnMicToggle.text = if (micRunning) "停止麦" else "开启麦"
        btnMicToggle.setTextColor(Color.parseColor(if (micRunning) "#FF7B72" else "#4CC2FF"))
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == 2 && grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED) {
            startForegroundService(
                Intent(this, AudioSockService::class.java).apply {
                    action = AudioSockService.ACTION_START_MIC
                    putExtra(AudioSockService.EXTRA_MIC_PORT, 45680)
                }
            )
            handler.postDelayed({ refreshStatus() }, 150)
        }
    }

    private fun detectLocalIpv4(): String {
        return try {
            NetworkInterface.getNetworkInterfaces()?.toList()
                ?.filter { it.isUp && !it.isLoopback }
                ?.flatMap { it.inetAddresses.toList() }
                ?.firstOrNull { it is Inet4Address && !it.isLoopbackAddress }
                ?.hostAddress ?: "未连接 Wi-Fi（可使用 USB 直连）"
        } catch (_: Exception) {
            "未知"
        }
    }
}
