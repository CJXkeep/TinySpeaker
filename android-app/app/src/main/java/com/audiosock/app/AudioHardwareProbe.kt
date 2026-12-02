package com.audiosock.app

import android.media.AudioDeviceInfo
import android.media.AudioManager

/**
 * Inspects Android's active audio output hardware route to report the real
 * native maximum sample rate (48 kHz for built-in speaker mixer, up to 96 kHz
 * when a Hi-Res wired headset, USB DAC, or LDAC device is attached).
 */
object AudioHardwareProbe {

    data class Capability(val maxSampleRate: Int, val outputLabel: String)

    fun detect(audioManager: AudioManager?): Capability {
        if (audioManager == null) {
            return Capability(48_000, "内置扬声器")
        }

        val outputs = audioManager.getDevices(AudioManager.GET_DEVICES_OUTPUTS)

        // 1. USB Headset / USB DAC (highest priority when plugged in)
        val usbDev = outputs.firstOrNull {
            it.type == AudioDeviceInfo.TYPE_USB_HEADSET || it.type == AudioDeviceInfo.TYPE_USB_DEVICE
        }
        if (usbDev != null) {
            val maxRate = bestSupportedRate(usbDev, defaultHiRes = true)
            return Capability(maxRate, "USB 耳机/DAC")
        }

        // 2. 3.5mm Wired Headphones / Headset
        val wiredDev = outputs.firstOrNull {
            it.type == AudioDeviceInfo.TYPE_WIRED_HEADPHONES || it.type == AudioDeviceInfo.TYPE_WIRED_HEADSET
        }
        if (wiredDev != null) {
            val maxRate = bestSupportedRate(wiredDev, defaultHiRes = false)
            return Capability(maxRate, "有线耳机")
        }

        // 3. Bluetooth A2DP / BLE Audio
        val btDev = outputs.firstOrNull {
            it.type == AudioDeviceInfo.TYPE_BLUETOOTH_A2DP || it.type == AudioDeviceInfo.TYPE_BLE_HEADSET
        }
        if (btDev != null) {
            val maxRate = bestSupportedRate(btDev, defaultHiRes = false)
            return Capability(maxRate, "蓝牙音频")
        }

        // 4. Built-in Speaker: Android shared mixer operates natively at 48 kHz
        return Capability(48_000, "内置扬声器")
    }

    private fun bestSupportedRate(dev: AudioDeviceInfo, defaultHiRes: Boolean): Int {
        val rates = dev.sampleRates
        if (rates.isEmpty()) {
            // Empty array on Android means device supports arbitrary/dynamic sample rates
            return if (defaultHiRes) 96_000 else 48_000
        }
        val highest = rates.maxOrNull() ?: 48_000
        return if (highest >= 96_000) 96_000 else 48_000
    }
}
