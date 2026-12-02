# TinySpeaker

> 极简、超低占用、极致省电的 **Windows PC → Android 无线 / USB 有线音箱**。  
> **0 Electron · 0 WebView2 · 0 Compose** —— 纯原生 **Rust + Slint (Fluent) + Win32 托盘 + Android NDK (Google Oboe / AAudio)**。

---

## 实测指标（v0.1.0）

| 指标 | 实测数据 |
| :--- | :--- |
| **Windows 单文件体积** | **~7.8 MB**（零外部 DLL，无边框暗色双栏控制台） |
| **Windows 后台托盘常驻内存** | **WorkingSet ~0.4 MB · PrivateMem ~2.0 MB**（关窗即销毁 UI 进程） |
| **Android Release APK 体积** | **~0.72 MB**（含 611 KB 原生 Rust + Google Oboe `.so`） |
| **Android 运行 Java 堆占用** | **~1.7–2.2 MB**（全 Native 零 GC 音频通路） |
| **局域网 / USB 链路 RTT** | Wi-Fi **~1–5 ms** / USB ADB **<1 ms（0% Wi-Fi 耗电）** |

---

## 核心特性

### Windows PC 端
* **微内核 + UI 彻底休眠架构**：参考原生桌面效率工具设计，后台守护与 Win32 托盘独立常驻；点击托盘才按需拉起 `--ui` Slint 软件渲染窗口，关闭窗口即退出 UI 子进程，**100% 立即释放前端内存**。
* **自定义无边框暗色双栏控制台**：零滚动条一屏全览，配备实时 12 段柱状 VU 频谱、2×2 实时遥测卡片（码率/规格/RTT/丢包率）、三色动态托盘图标（绿=推流 / 蓝=静音休眠 / 灰=待机）及右键快捷菜单。
* **事件驱动 WASAPI Loopback**：无需安装虚拟声卡；支持实时重采样（`自动 / 48k / 44.1k / 24k 省流 / 96k Hi-Res`）、立体声/单声道切换、50%–200% 软件增益（三次软削波防破音）、系统切换默认声卡自动热重连。
* **零配置发现 & USB 热切换**：一键发现局域网手机；支持 `adb forward` USB 有线零 Wi-Fi 耗电模式，开启「USB 优先」后插线自动切 USB、拔线无缝回落 Wi-Fi。
* **硬件能力自适应**：自动读取手机当前出声设备（内置扬声器 vs 有线耳机 / USB DAC）的原生最高采样率，外放稳守省电 48 kHz，接高解析耳机/DAC 时自动解锁 **96 kHz Hi-Res**。
* **单实例保护 & 开机静默托盘自启**：支持 `HKCU\...\Run` 静默 `--tray` 启动与自动推流。

### Android 端（支持 Android 9 ~ Android 16+）
* **全 Native 零 GC 音频引擎**：Wi-Fi UDP + USB ADB TCP 双模同时监听、128 KB 无锁 SPSC 环形缓冲、时钟漂移防堆积、1–1.3 ms 抗爆音 PLC 淡入淡出、Google Oboe (AAudio) 直出。
* **静音硬件挂起（DTX）**：电脑无声 2 秒自动发 `PAUSE` 包，手机立刻 `request_pause()` + `request_flush()` 挂起音频硬件，无声时 0% 音频耗电。
* **原生深色卡片 UI & 系统融合**：下拉控制中心快捷磁贴 **「电脑音箱」**、通知栏一键静音/停止、来电/微信语音自动音频焦点静音恢复、一键电池优化防杀放行。

---

## 快速上手

1. 前往 **[Releases](https://github.com/CJXkeep/TinySpeaker/releases)** 下载：
   * `TinySpeaker-windows-x64.exe`（Windows 10/11 单文件，双击即用）
   * `TinySpeaker-android-arm64.apk`（Android 9+，约 0.72 MB）
2. 手机安装打开后，建议点一下 **「去放行」**（关闭熄屏电池优化，防止 ColorOS / OriginOS / MIUI 熄屏断流），然后点击 **「启动音箱接收」**（或下拉控制中心添加 **「电脑音箱」** 快捷磁贴）。
3. 电脑运行 `TinySpeaker-windows-x64.exe`：
   * **Wi-Fi 无线**：点 **「自动发现手机」** → 点左侧大圆形按钮 **「开始推流」**。
   * **USB 零耗电直连**：插上开启 USB 调试的数据线 → 点 **「USB 一键打通」** → **「开始推流」**。
4. 完成后点击右上角 `✕` 隐藏到系统托盘，后台常驻仅 ~2 MB。

---

## 从源码构建

### 环境要求
* Rust 工具链（`x86_64-pc-windows-msvc` + `aarch64-linux-android`）与 `cargo-ndk`
* JDK 17+、Android SDK（API 35）与 NDK r27+

### 一键构建双端 Release（输出到 `dist/`）

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\build-all.ps1
```

---

## 目录结构

```text
├── crates/
│   ├── audio-proto/       # 共享零分配二进制协议、PCM / IMA-ADPCM、静音 DTX、无锁 RingBuffer
│   ├── pc-core/           # Windows WASAPI Loopback、线性重采样、UDP/USB-TCP 传输、LAN 发现
│   ├── pc-app/            # 单文件 Win32 托盘常驻进程 + 按需销毁的 Slint Fluent 无边框控制台
│   └── android-core/      # Android Rust NDK 库 (Oboe / AAudio + 抗爆音 PLC + JNI)
├── android-app/           # 极简原生 Kotlin + XML 外壳 (ForegroundService + Quick Settings Tile)
└── scripts/
    └── build-all.ps1      # 单测 + 双端 Release 一键构建脚本
```

---

## 路线图（Roadmap）

* [x] v0.1.0：Windows → Android 低占用省电音箱（Wi-Fi UDP / USB ADB / 静音 DTX / 硬件采样率自适应 / 96 kHz Hi-Res）
* [x] v0.2.0：双向全双工 **手机作电脑麦克风**（独立 `45680` 上行端口与线程零干扰 + Android Oboe 录音/VAD 省电 + 80 Hz 低切与参考流回声抑制 AEC + Windows 虚拟声卡 WASAPI 注入）

---

## License

[MIT](LICENSE)
