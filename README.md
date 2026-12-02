# Audio-Sock

极简、低占用、极致省电的 **Windows PC → Android 手机无线 / USB 有线音箱**。

参考 [Tools3000](https://github.com/yuan278501381/Tools3000) 的原生微内核与 UI 休眠架构，采用 **Rust + Slint (Fluent 软件渲染) + 原生 Win32 托盘 + Android Rust NDK (Google Oboe / AAudio)** 构建：

* **Windows 后台常驻内存**：托盘静默态约 **0.3–2 MB**（无 Electron / 无 WebView2 / 无 GPU 驱动常驻）
* **Windows 单文件体积**：约 **7.6 MB**（零外部 DLL）
* **Android Release APK 体积**：约 **0.7 MB**（纯原生 Kotlin + XML + 611 KB Rust Oboe `.so`）

---

## 核心特性

### Windows 发送端
* **双模单文件架构**：默认进程仅运行 WASAPI 采集 + Win32 托盘；点击托盘才拉起 `--ui` Slint Fluent 面板，**关闭窗口即退出 UI 进程，100% 释放前端内存**。
* **三色动态托盘图标 & 右键菜单**：灰（待机）/ 绿（推流中）/ 蓝（静音休眠），右键可直接启停、切换省电/延迟档位与 Wi-Fi/USB 模式。
* **事件驱动 WASAPI Loopback**：无需虚拟声卡；支持 >48kHz 自动整数倍降采样、50%–200% 软件增益（三次软削波防破音）、切换默认输出设备自动热重连。
* **零配置发现 & USB 热切换**：一键发现局域网手机；支持 `adb forward` USB 有线零 Wi-Fi 耗电模式，开启「USB 优先」后插线自动切 USB、拔线自动无缝回落 Wi-Fi。
* **按需链路遥测**：仅在打开 PC 面板时每秒探测一次 RTT（`ms`）与丢包率（`%`），关窗后彻底停发（0 后台耗电）。
* **开机静默进托盘 & 单实例保护**：一键配置 `HKCU\...\Run`（`--tray`），支持启动后自动连接上次设备。

### Android 接收端
* **全 Native 零 GC 音频通路**：Wi-Fi UDP + USB ADB TCP 收包、无锁 SPSC 环形缓冲、时钟漂移防堆积、1–1.3ms 抗爆音 PLC 与 Google Oboe (AAudio) 全部跑在 Rust Native 层。
* **静音硬件挂起（DTX）**：电脑无声 2 秒自动发送 `PAUSE` 包，手机端立即 `request_pause()` + `request_flush()` 挂起音频硬件，无声时 0% 音频耗电。
* **省电档位**：默认 `Oboe PerformanceMode::PowerSaving` + 40ms 封包，大幅降低 SoC 与 Wi-Fi 射频唤醒。
* **日常体验打磨**：深色极简卡片 UI、下拉控制中心快捷磁贴 **「电脑音箱」**、通知栏一键静音/停止、来电与语音自动音频焦点静音恢复、一键电池优化防杀放行。

---

## 快速构建与使用

### 一键构建双端 Release 产物（输出到 `dist/`）

```powershell
.\scripts\build-all.ps1
```

### 日常运行方式
1. 将 `dist/audio-sock-android-arm64.apk` 安装到 Android 9+ 手机，打开后建议点一次 **「去放行」**（关闭系统熄屏电池优化，适合 ColorOS / MIUI / OriginOS 长听不中断），并可把下拉控制中心的 **「电脑音箱」** 磁贴拖出方便一键开关。
2. 电脑运行 `dist/audio-sock.exe`：
   * **Wi-Fi 模式**：手机点「启动音箱接收」→ PC 点「自动发现手机」→ 点「开始推流到手机」。
   * **USB 零 Wi-Fi 耗电模式**：插上开启 USB 调试的数据线 → PC 点「USB 一键连接」→ 点「开始推流到手机」。
3. 完成后直接关掉 PC 窗口即可隐藏到托盘（后台仅占 ~1–2 MB）。
