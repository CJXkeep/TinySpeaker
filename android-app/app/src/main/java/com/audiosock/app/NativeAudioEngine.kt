package com.audiosock.app

/**
 * Thin JNI bridge to `crates/android-core` (`libaudio_sock.so`).
 * All UDP/USB-TCP reception, LAN discovery, drift control, and Oboe/AAudio playback
 * happen purely in native Rust with zero JVM allocations.
 */
object NativeAudioEngine {
    const val STATE_STOPPED = 0
    const val STATE_PLAYING = 1
    const val STATE_SLEEPING = 2

    const val TRANSPORT_NONE = 0
    const val TRANSPORT_WIFI = 1
    const val TRANSPORT_USB = 2

    const val MODE_POWER_SAVING = 0
    const val MODE_BALANCED = 1
    const val MODE_LOW_LATENCY = 2

    const val MIC_STATE_STOPPED = 0
    const val MIC_STATE_VAD_SLEEP = 1
    const val MIC_STATE_SENDING = 2

    init {
        System.loadLibrary("audio_sock")
    }

    external fun nativeStart(port: Int, powerMode: Int, deviceModel: String): Boolean
    external fun nativeStop()
    external fun nativeSetMuted(muted: Boolean)
    external fun nativeSetOutputCapability(maxRate: Int, label: String)
    external fun nativeGetState(): Int
    external fun nativeGetTransport(): Int
    external fun nativeGetPacketsReceived(): Long

    external fun nativeStartMic(
        pcIp: String,
        port: Int,
        enableVad: Boolean,
        useVoiceCommAec: Boolean
    ): Boolean
    external fun nativeStopMic()
    external fun nativeGetMicState(): Int
    external fun nativeGetMicPacketsSent(): Long
}
