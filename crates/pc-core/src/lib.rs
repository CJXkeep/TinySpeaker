//! Windows WASAPI Loopback capture, UDP/USB-TCP low-power transmitter,
//! passive LAN device discovery, ADB USB tunnel setup, and config persistence.

pub mod mic;
pub mod wasapi;

use audio_proto::{
    Codec, DEFAULT_PORT, DISCOVER_REQ, DISCOVERY_PORT, PING_PREFIX, PowerMode, TransportMode,
    parse_discover_response, parse_pong_response,
};
use std::fs;
use std::net::{IpAddr, UdpSocket};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Metadata for a Windows audio render endpoint (available for loopback capture).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// An Android receiver discovered on the local Wi-Fi network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPhone {
    pub ip: String,
    pub port: u16,
    pub model: String,
    pub max_sample_rate: u32,
    pub output_label: String,
}

/// Live telemetry & hardware capability returned by on-demand ping.
#[derive(Debug, Clone)]
pub struct PhoneTelemetry {
    pub rtt_ms: u32,
    pub loss_pct: f32,
    pub max_sample_rate: u32,
    pub output_label: String,
}

/// Configuration for the PC audio streamer.
#[derive(Debug, Clone)]
pub struct StreamConfig {
    /// Saved LAN Wi-Fi IP of the Android phone (preserved even while using USB mode).
    pub target_ip: String,
    pub port: u16,
    /// `None` uses the system default playback device.
    pub device_id: Option<String>,
    pub codec: Codec,
    pub power_mode: PowerMode,
    pub transport: TransportMode,
    /// Software gain percentage (50..=200, default 100) with cubic soft-clipping.
    pub gain_percent: u16,
    /// Target output sample rate: `0` = Auto (native <= 48kHz), or explicit `48000` / `44100` / `24000`.
    pub target_sample_rate: u32,
    /// Output channels: `2` = Stereo (default), `1` = Mono (halves bandwidth).
    pub target_channels: u8,
    /// Automatically prefer USB ADB when cable is plugged in and fall back to Wi-Fi on unplug.
    pub usb_prefer: bool,
    /// Automatically start streaming when daemon launches (e.g. on Windows startup).
    pub auto_stream: bool,
    /// Enable silence detection (DTX) to put Android audio hardware to sleep when silent.
    pub silence_sleep: bool,
    /// Silence duration before entering sleep (default 2000ms).
    pub silence_hangover_ms: u32,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            target_ip: "192.168.1.100".to_string(),
            port: DEFAULT_PORT,
            device_id: None,
            codec: Codec::PcmI16Le,
            power_mode: PowerMode::PowerSaving,
            transport: TransportMode::WifiUdp,
            gain_percent: 100,
            target_sample_rate: 0,
            target_channels: 2,
            usb_prefer: true,
            auto_stream: false,
            silence_sleep: true,
            silence_hangover_ms: 2000,
        }
    }
}

impl StreamConfig {
    fn config_path() -> Option<PathBuf> {
        let base = std::env::var_os("APPDATA")
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .map(PathBuf::from)?;
        Some(base.join("audio-sock").join("config.ini"))
    }

    /// Load persisted config from `%APPDATA%\audio-sock\config.ini`, falling back to defaults.
    pub fn load_persisted() -> Self {
        let mut cfg = Self::default();
        let Some(path) = Self::config_path() else {
            return cfg;
        };
        let Ok(content) = fs::read_to_string(path) else {
            return cfg;
        };
        for line in content.lines() {
            if let Some((k, v)) = line.split_once('=') {
                let val = v.trim();
                match k.trim() {
                    "target_ip" if !val.is_empty() && val != "127.0.0.1" => {
                        cfg.target_ip = val.to_string()
                    }
                    "port" => {
                        if let Ok(p) = val.parse::<u16>() {
                            cfg.port = p;
                        }
                    }
                    "device_id" => {
                        cfg.device_id = if val.is_empty() {
                            None
                        } else {
                            Some(val.to_string())
                        };
                    }
                    "codec" => {
                        if let Ok(c) = val.parse::<u8>() {
                            if let Some(parsed) = Codec::from_u8(c) {
                                cfg.codec = parsed;
                            }
                        }
                    }
                    "power_mode" => {
                        if let Ok(m) = val.parse::<u8>() {
                            cfg.power_mode = PowerMode::from_u8(m);
                        }
                    }
                    "transport" => {
                        if let Ok(t) = val.parse::<u8>() {
                            cfg.transport = TransportMode::from_u8(t);
                        }
                    }
                    "gain_percent" => {
                        if let Ok(g) = val.parse::<u16>() {
                            cfg.gain_percent = g.clamp(50, 200);
                        }
                    }
                    "target_sample_rate" => {
                        if let Ok(sr) = val.parse::<u32>() {
                            cfg.target_sample_rate = match sr {
                                96_000 | 48_000 | 44_100 | 24_000 => sr,
                                _ => 0,
                            };
                        }
                    }
                    "target_channels" => {
                        if let Ok(ch) = val.parse::<u8>() {
                            cfg.target_channels = ch.clamp(1, 2);
                        }
                    }
                    "usb_prefer" => cfg.usb_prefer = val == "1" || val == "true",
                    "auto_stream" => cfg.auto_stream = val == "1" || val == "true",
                    "silence_sleep" => cfg.silence_sleep = val == "1" || val == "true",
                    _ => {}
                }
            }
        }
        cfg
    }

    /// Persist config to `%APPDATA%\audio-sock\config.ini`.
    pub fn save_persisted(&self) {
        let Some(path) = Self::config_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let body = format!(
            "target_ip={}\nport={}\ndevice_id={}\ncodec={}\npower_mode={}\ntransport={}\ngain_percent={}\ntarget_sample_rate={}\ntarget_channels={}\nusb_prefer={}\nauto_stream={}\nsilence_sleep={}\n",
            self.target_ip.trim(),
            self.port,
            self.device_id.as_deref().unwrap_or(""),
            self.codec as u8,
            self.power_mode as u8,
            self.transport as u8,
            self.gain_percent.clamp(50, 200),
            self.target_sample_rate,
            self.target_channels.clamp(1, 2),
            if self.usb_prefer { 1 } else { 0 },
            if self.auto_stream { 1 } else { 0 },
            if self.silence_sleep { 1 } else { 0 },
        );
        let _ = fs::write(path, body);
    }
}

/// High-level streaming status for UI and tray indicators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamStatus {
    Stopped = 0,
    Streaming = 1,
    SilenceSleep = 2,
    Error = 3,
}

impl StreamStatus {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Streaming,
            2 => Self::SilenceSleep,
            3 => Self::Error,
            _ => Self::Stopped,
        }
    }
}

/// Lock-free telemetry snapshot updated by the streaming thread.
#[derive(Debug, Default)]
pub struct SharedStats {
    pub status: AtomicU32,
    pub sample_rate: AtomicU32,
    pub channels: AtomicU32,
    pub packets_sent: AtomicU64,
    pub bytes_sent: AtomicU64,
    pub kbps: AtomicU32,
    /// Peak audio level scaled 0..1000.
    pub peak_permille: AtomicU32,
    pub last_error: Mutex<String>,
}

#[derive(Debug, Clone)]
pub struct StatsSnapshot {
    pub status: StreamStatus,
    pub sample_rate: u32,
    pub channels: u32,
    pub packets_sent: u64,
    pub bytes_sent: u64,
    pub kbps: u32,
    pub peak: f32,
    pub last_error: String,
}

impl SharedStats {
    pub fn snapshot(&self) -> StatsSnapshot {
        let status = StreamStatus::from_u8(self.status.load(Ordering::Relaxed) as u8);
        let last_error = self
            .last_error
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        StatsSnapshot {
            status,
            sample_rate: self.sample_rate.load(Ordering::Relaxed),
            channels: self.channels.load(Ordering::Relaxed),
            packets_sent: self.packets_sent.load(Ordering::Relaxed),
            bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
            kbps: self.kbps.load(Ordering::Relaxed),
            peak: (self.peak_permille.load(Ordering::Relaxed) as f32) / 1000.0,
            last_error,
        }
    }

    pub fn set_error(&self, msg: impl Into<String>) {
        if let Ok(mut guard) = self.last_error.lock() {
            *guard = msg.into();
        }
        self.status
            .store(StreamStatus::Error as u32, Ordering::Relaxed);
    }
}

/// Manages the background WASAPI loopback -> UDP/USB-TCP streaming thread.
pub struct AudioStreamer {
    running: Arc<AtomicBool>,
    stats: Arc<SharedStats>,
    worker: Option<JoinHandle<()>>,
    current_config: StreamConfig,
}

impl AudioStreamer {
    pub fn new() -> Self {
        Self {
            running: Arc::new(AtomicBool::new(false)),
            stats: Arc::new(SharedStats::default()),
            worker: None,
            current_config: StreamConfig::load_persisted(),
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub fn config(&self) -> &StreamConfig {
        &self.current_config
    }

    pub fn stats(&self) -> StatsSnapshot {
        self.stats.snapshot()
    }

    /// Lock-free reference to current PC speaker output level (0..1000) for mic echo suppression.
    pub fn speaker_peak_ref(&self) -> Arc<SharedStats> {
        Arc::clone(&self.stats)
    }

    pub fn start(&mut self, config: StreamConfig) -> Result<(), String> {
        self.stop();

        if config.transport == TransportMode::WifiUdp && config.target_ip.trim().is_empty() {
            return Err("目标手机 IP 不能为空".to_string());
        }

        self.current_config = config.clone();
        self.running.store(true, Ordering::Release);
        self.stats
            .status
            .store(StreamStatus::Streaming as u32, Ordering::Relaxed);
        self.stats.packets_sent.store(0, Ordering::Relaxed);
        self.stats.bytes_sent.store(0, Ordering::Relaxed);
        self.stats.kbps.store(0, Ordering::Relaxed);
        if let Ok(mut err) = self.stats.last_error.lock() {
            err.clear();
        }

        let running = Arc::clone(&self.running);
        let stats = Arc::clone(&self.stats);

        let handle = thread::Builder::new()
            .name("audio-sock-capture".to_string())
            .spawn(move || {
                if let Err(err) = wasapi::run_loopback_streamer(&config, &running, &stats) {
                    stats.set_error(err);
                } else {
                    stats
                        .status
                        .store(StreamStatus::Stopped as u32, Ordering::Relaxed);
                    stats.kbps.store(0, Ordering::Relaxed);
                    stats.peak_permille.store(0, Ordering::Relaxed);
                }
                running.store(false, Ordering::Release);
            })
            .map_err(|e| format!("Failed to spawn audio thread: {e}"))?;

        self.worker = Some(handle);
        Ok(())
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        self.stats
            .status
            .store(StreamStatus::Stopped as u32, Ordering::Relaxed);
        self.stats.kbps.store(0, Ordering::Relaxed);
        self.stats.peak_permille.store(0, Ordering::Relaxed);
    }
}

impl Default for AudioStreamer {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AudioStreamer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Enumerate active Windows playback devices that can be captured via WASAPI Loopback.
pub fn list_output_devices() -> Vec<AudioDeviceInfo> {
    wasapi::list_render_devices().unwrap_or_default()
}

/// Returns `true` when `name` matches a true paired virtual audio cable render endpoint
/// (VB-Cable / VoiceMeeter / Virtual Audio Cable) that feeds a corresponding Windows virtual mic.
/// Excludes `AudioRelay` (output-only) and `16 Ch` studio pins (which often collide with the
/// standard 2ch VB-Cable endpoint with `AUDCLNT_E_DEVICE_IN_USE` / `0x8889000A`).
pub fn is_true_virtual_cable_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    if lower.contains("audiorelay") || lower.contains("16 ch") || lower.contains("16ch") {
        return false;
    }
    const PATTERNS: [&str; 6] = [
        "cable input",
        "vb-audio",
        "voicemeeter input",
        "voicemeeter aux input",
        "voicemeeter vaio",
        "virtual audio cable",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

/// Auto-detect a true paired virtual audio cable render endpoint (VB-Cable / VoiceMeeter / VAC)
/// that bridges WASAPI Render directly to a Windows Virtual Microphone capture device.
pub fn find_preferred_virtual_mic_render_device() -> Option<AudioDeviceInfo> {
    let devices = list_output_devices();
    devices
        .into_iter()
        .find(|d| is_true_virtual_cable_name(&d.name))
}

/// Open an external HTTPS URL in the user's default system browser without flashing a console window.
pub fn open_url_in_browser(url: &str) {
    #[cfg(windows)]
    {
        let _ = hidden_cmd("cmd").args(["/C", "start", "", url]).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = url;
    }
}

/// Set up USB ADB reverse tunnel (`adb reverse tcp:<port> tcp:<port>`) for phone -> PC mic uplink.
pub fn setup_usb_mic_reverse(mic_port: u16) -> Result<(), String> {
    let adb = find_adb_exe();
    let spec = format!("tcp:{mic_port}");
    let rev = hidden_cmd(&adb)
        .args(["reverse", &spec, &spec])
        .output()
        .map_err(|e| format!("adb reverse failed: {e}"))?;
    if rev.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&rev.stderr).trim().to_string())
    }
}

/// Detect the local machine's primary LAN IPv4 address without sending any network traffic.
pub fn detect_local_ip() -> String {
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                return addr.ip().to_string();
            }
        }
    }
    "127.0.0.1".to_string()
}

/// Broadcast a single passive LAN discovery probe and collect replies from Android receivers.
pub fn discover_lan_phones(timeout_ms: u64) -> Vec<DiscoveredPhone> {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
        return Vec::new();
    };
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(80)));

    // Send both global broadcast and local /24 subnet broadcast for maximum router compatibility.
    let _ = sock.send_to(DISCOVER_REQ, ("255.255.255.255", DISCOVERY_PORT));
    let local_ip = detect_local_ip();
    if let Some((prefix, _)) = local_ip.rsplit_once('.') {
        let subnet_bcast = format!("{prefix}.255:{DISCOVERY_PORT}");
        let _ = sock.send_to(DISCOVER_REQ, subnet_bcast);
    }

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(150, 2000));
    let mut found: Vec<DiscoveredPhone> = Vec::new();
    let mut buf = [0u8; 256];

    while Instant::now() < deadline {
        match sock.recv_from(&mut buf) {
            Ok((n, src)) => {
                if let IpAddr::V4(v4) = src.ip() {
                    if let Some(info) = parse_discover_response(&buf[..n]) {
                        let ip = v4.to_string();
                        if !found.iter().any(|p| p.ip == ip) {
                            found.push(DiscoveredPhone {
                                ip,
                                port: info.port,
                                model: info.model,
                                max_sample_rate: info.max_sample_rate,
                                output_label: info.output_label,
                            });
                        }
                    }
                }
            }
            Err(_) => continue,
        }
    }
    found
}

/// Locate `adb.exe` on Windows (PATH, Android SDK, or WinGet Platform-Tools).
fn find_adb_exe() -> String {
    let candidates = [
        std::env::var("ANDROID_HOME")
            .ok()
            .map(|p| PathBuf::from(p).join("platform-tools").join("adb.exe")),
        std::env::var("LOCALAPPDATA")
            .ok()
            .map(|p| PathBuf::from(p).join("Android").join("Sdk").join("platform-tools").join("adb.exe")),
    ];
    for c in candidates.into_iter().flatten() {
        if c.exists() {
            return c.to_string_lossy().into_owned();
        }
    }
    "adb".to_string()
}

fn hidden_cmd(program: &str) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Set up a zero-Wi-Fi-power USB tunnel via `adb forward tcp:<port> tcp:<port>`.
/// Returns the connected Android device model on success.
pub fn setup_usb_adb_tunnel(port: u16) -> Result<String, String> {
    let adb = find_adb_exe();
    let devices_out = hidden_cmd(&adb)
        .args(["devices", "-l"])
        .output()
        .map_err(|e| format!("未找到 adb 工具 ({e})，请先安装 Android Platform-Tools"))?;

    let stdout = String::from_utf8_lossy(&devices_out.stdout);
    let mut connected_model: Option<String> = None;
    for line in stdout.lines().skip(1) {
        let trimmed = line.trim();
        if trimmed.contains("\tdevice") || trimmed.contains(" device ") {
            let model = trimmed
                .split_whitespace()
                .find_map(|tok| tok.strip_prefix("model:"))
                .unwrap_or("Android USB 设备")
                .to_string();
            connected_model = Some(model);
            break;
        }
    }

    let model = connected_model
        .ok_or_else(|| "未检测到已授权的 USB 调试手机，请插上数据线并开启 USB 调试".to_string())?;

    let spec = format!("tcp:{port}");
    let fwd = hidden_cmd(&adb)
        .args(["forward", &spec, &spec])
        .output()
        .map_err(|e| format!("执行 adb forward 失败: {e}"))?;

    if !fwd.status.success() {
        let err = String::from_utf8_lossy(&fwd.stderr);
        return Err(format!("adb forward 失败: {}", err.trim()));
    }

    // Best-effort forward of telemetry/capability port 45679 so USB mode also reads real hardware rates.
    let disc_spec = format!("tcp:{DISCOVERY_PORT}");
    let _ = hidden_cmd(&adb)
        .args(["forward", &disc_spec, &disc_spec])
        .output();

    Ok(model)
}

/// On-demand RTT, packet-loss, and audio hardware capability probe sent ONLY while PC UI is open.
pub fn probe_phone_telemetry(target_ip: &str, is_usb: bool) -> Option<PhoneTelemetry> {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};

    let start = Instant::now();
    let nonce = start.elapsed().as_nanos() as u64 ^ 0xA5C0_1234;
    let msg = format!("{PING_PREFIX}{nonce}\n");

    let mut buf = [0u8; 160];
    let n = if is_usb {
        let addr = SocketAddr::from(([127, 0, 0, 1], DISCOVERY_PORT));
        let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(200)).ok()?;
        let _ = s.set_read_timeout(Some(Duration::from_millis(220)));
        s.write_all(msg.as_bytes()).ok()?;
        s.read(&mut buf).ok()?
    } else {
        let ip = target_ip.trim();
        if ip.is_empty() || ip == "127.0.0.1" {
            return None;
        }
        let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
        let _ = sock.set_read_timeout(Some(Duration::from_millis(220)));
        sock.send_to(msg.trim_end().as_bytes(), (ip, DISCOVERY_PORT))
            .ok()?;
        let (len, _) = sock.recv_from(&mut buf).ok()?;
        len
    };

    let rtt_ms = start.elapsed().as_millis().max(1) as u32;
    let pong = parse_pong_response(
        std::str::from_utf8(&buf[..n])
            .ok()?
            .trim()
            .as_bytes(),
    )?;
    if pong.nonce != nonce {
        return None;
    }
    let total = pong.rx_packets.saturating_add(pong.lost_packets);
    let loss_pct = if total > 0 {
        (pong.lost_packets as f32 * 100.0) / (total as f32)
    } else {
        0.0
    };
    Some(PhoneTelemetry {
        rtt_ms,
        loss_pct,
        max_sample_rate: pong.max_sample_rate,
        output_label: pong.output_label,
    })
}

/// Trim process working set on Windows (similar to Tools3000 idle memory optimization).
#[cfg(windows)]
pub fn trim_working_set() {
    use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

#[cfg(not(windows))]
pub fn trim_working_set() {}

/// Build a compact pairing URI encoded in the UI QR code for one-tap Android setup.
pub fn pairing_uri(local_ip: &str, port: u16, power_mode: PowerMode, codec: Codec) -> String {
    format!(
        "audiosock://{local_ip}:{port}?mode={}&codec={}",
        power_mode as u8, codec as u8
    )
}

/// Path to store the active daemon's local IPC port for single-instance wake-up.
pub fn daemon_port_file() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .map(PathBuf::from)?;
    Some(base.join("audio-sock").join("daemon.port"))
}

/// Check whether silent tray auto-start (`--tray`) is registered in HKCU Run.
#[cfg(windows)]
pub fn is_autostart_enabled() -> bool {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW};
    use windows::core::PCWSTR;

    let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Run\0"
        .encode_utf16()
        .collect();
    let val_name: Vec<u16> = "AudioSock\0".encode_utf16().collect();
    unsafe {
        let mut hkey = Default::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(subkey.as_ptr()), 0, KEY_READ, &mut hkey).is_err()
        {
            return false;
        }
        let exists = RegQueryValueExW(hkey, PCWSTR(val_name.as_ptr()), None, None, None, None).is_ok();
        let _ = RegCloseKey(hkey);
        exists
    }
}

#[cfg(not(windows))]
pub fn is_autostart_enabled() -> bool {
    false
}

/// Enable or disable silent tray startup (`"<exe>" --tray`) on Windows sign-in.
#[cfg(windows)]
pub fn set_autostart_enabled(enable: bool) -> Result<(), String> {
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW, RegOpenKeyExW,
        RegSetValueExW,
    };
    use windows::core::PCWSTR;

    let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Run\0"
        .encode_utf16()
        .collect();
    let val_name: Vec<u16> = "AudioSock\0".encode_utf16().collect();

    unsafe {
        let mut hkey = Default::default();
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        )
        .ok()
        .map_err(|e| format!("无法打开注册表启动项: {e}"))?;

        let result = if enable {
            let exe = std::env::current_exe()
                .map_err(|e| format!("无法获取程序路径: {e}"))?;
            let cmd = format!("\"{}\" --tray\0", exe.display());
            let wide: Vec<u16> = cmd.encode_utf16().collect();
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            RegSetValueExW(hkey, PCWSTR(val_name.as_ptr()), 0, REG_SZ, Some(bytes))
                .ok()
                .map_err(|e| format!("写入开机自启失败: {e}"))
        } else {
            let _ = RegDeleteValueW(hkey, PCWSTR(val_name.as_ptr()));
            Ok(())
        };

        let _ = RegCloseKey(hkey);
        result
    }
}

#[cfg(not(windows))]
pub fn set_autostart_enabled(_enable: bool) -> Result<(), String> {
    Ok(())
}
