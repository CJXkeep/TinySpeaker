//! Independent full-duplex Phone -> PC Microphone receiver (`crates/pc-core/src/mic.rs`).
//!
//! Receives mono audio from the Android phone on dedicated port `45680` (both Wi-Fi UDP
//! and USB `adb reverse` TCP), runs zero-allocation 80 Hz HPF + reference-guided echo
//! suppression, and renders directly into a Windows virtual audio cable endpoint
//! (e.g. `Virtual Speakers (Virtual Speakers for AudioRelay)` or `CABLE Input`) via
//! event-driven WASAPI Render so WeChat/Discord/OBS/games pick it up as a system mic.

use audio_proto::adpcm;
use audio_proto::aec::{EchoSuppressor, HighPassFilter};
use audio_proto::ring::SpscRingBuffer;
use audio_proto::{
    Codec, DEFAULT_MIC_PORT, HEADER_SIZE, MAX_UDP_PACKET_SIZE, PacketHeader, PacketType,
};
use std::io::Read;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
#[cfg(windows)]
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, IAudioClient, IAudioRenderClient,
    IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    WAVE_FORMAT_PCM, eConsole, eRender,
};
#[cfg(windows)]
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
#[cfg(windows)]
use windows::Win32::Media::Multimedia::{
    KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT,
};
#[cfg(windows)]
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
#[cfg(windows)]
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
#[cfg(windows)]
use windows::core::PCWSTR;

/// Output backend abstraction for Phone -> PC Microphone audio.
///
/// Today `WasapiVirtualCable` bridges directly into paired virtual audio cables (VB-Cable /
/// VoiceMeeter) with zero custom kernel driver signing requirement, while `SoftwareMonitorOnly`
/// allows live metering + built-in 3s record-and-playback self-test without any driver installed.
///
/// Future v1.0 roadmap: a dedicated WHQL-signed `TinySpeaker Microphone` WDK `sysvad` driver
/// will implement `MicOutputSink` over shared memory / IOCTL so users get a single, uniquely
/// named system microphone with zero third-party dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicSinkKind {
    WasapiVirtualCable,
    SoftwareMonitorOnly,
    /// Reserved for future native WHQL-signed `TinySpeaker Microphone` kernel driver.
    NativeTinySpeakerDriver,
}

/// Extensible sink trait for injecting processed mono 48 kHz PCM into a Windows virtual mic.
pub trait MicOutputSink: Send {
    fn kind(&self) -> MicSinkKind;
    fn write_mono_i16(&mut self, sample_rate: u32, samples: &[i16]) -> Result<(), String>;
}

/// Configuration for the independent PC microphone receiver.
#[derive(Debug, Clone)]
pub struct MicConfig {
    pub port: u16,
    /// Target Windows render endpoint ID (ideally a virtual audio cable like VB-Cable / Virtual Speakers).
    pub render_device_id: Option<String>,
    /// Mic software gain (50..=200%).
    pub gain_percent: u16,
    /// Enable 80 Hz HPF + reference-guided acoustic echo suppression when phone speaker is active.
    pub echo_suppress: bool,
}

impl Default for MicConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_MIC_PORT,
            render_device_id: None,
            gain_percent: 100,
            echo_suppress: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MicStatus {
    Stopped = 0,
    Listening = 1, // Waiting / VAD silent
    Receiving = 2, // Active speech flowing into virtual mic
    Error = 3,
}

impl MicStatus {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Listening,
            2 => Self::Receiving,
            3 => Self::Error,
            _ => Self::Stopped,
        }
    }
}

#[derive(Debug, Default)]
pub struct SharedMicStats {
    pub status: AtomicU32,
    pub packets_rx: AtomicU64,
    pub kbps: AtomicU32,
    pub peak_permille: AtomicU32,
    /// Self-test playback state: 0 = Idle, 1 = Recording 3s, 2 = Playing back
    pub test_state: AtomicU32,
    pub last_error: Mutex<String>,
}

#[derive(Debug, Clone)]
pub struct MicStatsSnapshot {
    pub status: MicStatus,
    pub packets_rx: u64,
    pub kbps: u32,
    pub peak: f32,
    pub test_state: u8,
    pub last_error: String,
}

impl SharedMicStats {
    pub fn snapshot(&self) -> MicStatsSnapshot {
        let status = MicStatus::from_u8(self.status.load(Ordering::Relaxed) as u8);
        let last_error = self.last_error.lock().map(|g| g.clone()).unwrap_or_default();
        MicStatsSnapshot {
            status,
            packets_rx: self.packets_rx.load(Ordering::Relaxed),
            kbps: self.kbps.load(Ordering::Relaxed),
            peak: (self.peak_permille.load(Ordering::Relaxed) as f32) / 1000.0,
            test_state: self.test_state.load(Ordering::Relaxed) as u8,
            last_error,
        }
    }

    pub fn set_error(&self, msg: impl Into<String>) {
        if let Ok(mut g) = self.last_error.lock() {
            *g = msg.into();
        }
        self.status.store(MicStatus::Error as u32, Ordering::Relaxed);
    }
}

/// Completely independent Phone -> PC Microphone receiver runtime.
pub struct MicReceiver {
    running: Arc<AtomicBool>,
    stats: Arc<SharedMicStats>,
    /// On-demand temporary 3s recording buffer for built-in mic self-test (0 bytes when idle).
    test_buf: Arc<Mutex<(u32, Vec<i16>)>>,
    workers: Vec<JoinHandle<()>>,
    current_config: MicConfig,
}

impl MicReceiver {
    pub fn new() -> Self {
        Self {
            running: Arc::new(AtomicBool::new(false)),
            stats: Arc::new(SharedMicStats::default()),
            test_buf: Arc::new(Mutex::new((48_000, Vec::new()))),
            workers: Vec::new(),
            current_config: MicConfig::default(),
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub fn stats(&self) -> MicStatsSnapshot {
        self.stats.snapshot()
    }

    pub fn config(&self) -> &MicConfig {
        &self.current_config
    }

    /// Start independent UDP + USB-TCP mic reception and WASAPI virtual-cable rendering.
    /// `speaker_stats` provides lock-free access to PC Speaker output peak (0..1000)
    /// used exclusively for optional echo suppression.
    pub fn start(
        &mut self,
        config: MicConfig,
        speaker_stats: Arc<crate::SharedStats>,
    ) -> Result<(), String> {
        self.stop();

        // Best-effort USB reverse tunnel so wired USB phones can send mic uplink with 0 Wi-Fi power.
        let _ = crate::setup_usb_mic_reverse(config.port);

        self.current_config = config.clone();
        self.running.store(true, Ordering::Release);
        self.stats
            .status
            .store(MicStatus::Listening as u32, Ordering::Relaxed);
        self.stats.packets_rx.store(0, Ordering::Relaxed);
        self.stats.kbps.store(0, Ordering::Relaxed);
        self.stats.peak_permille.store(0, Ordering::Relaxed);
        if let Ok(mut e) = self.stats.last_error.lock() {
            e.clear();
        }

        // Dedicated 32 KB lock-free ring buffer (16384 mono i16 samples ~ 340ms @ 48 kHz)
        let ring = Arc::new(SpscRingBuffer::with_capacity(16_384));
        let last_rx_ms = Arc::new(AtomicU64::new(0));
        let start_epoch = Instant::now();
        let src_rate = Arc::new(AtomicU32::new(48_000));

        // 1. UDP listener thread (Wi-Fi mic uplink)
        {
            let running = Arc::clone(&self.running);
            let ring = Arc::clone(&ring);
            let stats = Arc::clone(&self.stats);
            let speaker_ref = Arc::clone(&speaker_stats);
            let last_rx = Arc::clone(&last_rx_ms);
            let sr_out = Arc::clone(&src_rate);
            let cfg = config.clone();
            let h = thread::Builder::new()
                .name("tinyspeaker-mic-udp".to_string())
                .spawn(move || {
                    mic_udp_loop(cfg, running, ring, stats, speaker_ref, last_rx, start_epoch, sr_out)
                })
                .map_err(|e| format!("Failed to spawn mic UDP thread: {e}"))?;
            self.workers.push(h);
        }

        // 2. TCP loopback listener thread (USB `adb reverse` mic uplink)
        {
            let running = Arc::clone(&self.running);
            let ring = Arc::clone(&ring);
            let stats = Arc::clone(&self.stats);
            let speaker_ref = Arc::clone(&speaker_stats);
            let last_rx = Arc::clone(&last_rx_ms);
            let sr_out = Arc::clone(&src_rate);
            let cfg = config.clone();
            let h = thread::Builder::new()
                .name("tinyspeaker-mic-usb".to_string())
                .spawn(move || {
                    mic_tcp_loop(cfg, running, ring, stats, speaker_ref, last_rx, start_epoch, sr_out)
                })
                .map_err(|e| format!("Failed to spawn mic USB thread: {e}"))?;
            self.workers.push(h);
        }

        // 3. WASAPI Render thread (injects phone mic audio into VB-Cable / VoiceMeeter Input, or
        //    runs a clean software drain loop when no virtual cable is installed so self-test works)
        {
            let running = Arc::clone(&self.running);
            let ring = Arc::clone(&ring);
            let stats = Arc::clone(&self.stats);
            let test_buf = Arc::clone(&self.test_buf);
            let last_rx = Arc::clone(&last_rx_ms);
            let sr_in = Arc::clone(&src_rate);
            let cfg = config;
            let h = thread::Builder::new()
                .name("tinyspeaker-mic-render".to_string())
                .spawn(move || {
                    if let Err(err) = run_wasapi_mic_renderer(
                        &cfg,
                        &running,
                        &ring,
                        &stats,
                        &test_buf,
                        &last_rx,
                        start_epoch,
                        &sr_in,
                    ) {
                        stats.set_error(err);
                        running.store(false, Ordering::Release);
                    }
                })
                .map_err(|e| format!("Failed to spawn mic WASAPI render thread: {e}"))?;
            self.workers.push(h);
        }

        Ok(())
    }

    /// Record 3 seconds of live phone microphone audio and immediately play it back on the
    /// default PC audio output device (avoiding feedback into the virtual mic render device).
    pub fn start_self_test(&self, playback_device_id: Option<String>) -> Result<(), String> {
        if !self.is_running() {
            return Err("请先开启「手机麦克风接收」，并在手机端打开麦克风".to_string());
        }
        if self
            .stats
            .test_state
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("正在进行麦克风试录/回放，请稍候完成".to_string());
        }

        if let Ok(mut guard) = self.test_buf.lock() {
            guard.0 = 48_000;
            guard.1.clear();
            guard.1.reserve(48_000 * 3);
        }

        let running = Arc::clone(&self.running);
        let stats = Arc::clone(&self.stats);
        let test_buf = Arc::clone(&self.test_buf);
        let avoid_id = self
            .current_config
            .render_device_id
            .clone()
            .or_else(|| crate::find_preferred_virtual_mic_render_device().map(|d| d.id));

        thread::Builder::new()
            .name("tinyspeaker-mic-test".to_string())
            .spawn(move || {
                let deadline = Instant::now() + Duration::from_millis(3_100);
                while running.load(Ordering::Acquire) && Instant::now() < deadline {
                    if let Ok(g) = test_buf.lock() {
                        if g.1.len() >= (g.0.max(8_000) as usize) * 3 {
                            break;
                        }
                    }
                    thread::sleep(Duration::from_millis(40));
                }

                let (sr, samples) = if let Ok(mut g) = test_buf.lock() {
                    let sr = g.0.max(8_000);
                    let data = std::mem::take(&mut g.1);
                    (sr, data)
                } else {
                    (48_000, Vec::new())
                };

                if !running.load(Ordering::Acquire) || samples.is_empty() {
                    stats.test_state.store(0, Ordering::Release);
                    return;
                }

                stats.test_state.store(2, Ordering::Release);
                if let Err(err) = play_mono_pcm_wasapi(
                    &samples,
                    sr,
                    playback_device_id.as_deref(),
                    avoid_id.as_deref(),
                    &running,
                ) {
                    if let Ok(mut e) = stats.last_error.lock() {
                        *e = err;
                    }
                }
                drop(samples);
                stats.test_state.store(0, Ordering::Release);
                crate::trim_working_set();
            })
            .map_err(|e| {
                self.stats.test_state.store(0, Ordering::Release);
                format!("无法启动麦克风测试线程: {e}")
            })?;

        Ok(())
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Release);
        self.stats.test_state.store(0, Ordering::Release);
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
        if let Ok(mut g) = self.test_buf.lock() {
            g.1 = Vec::new();
        }
        self.stats
            .status
            .store(MicStatus::Stopped as u32, Ordering::Relaxed);
        self.stats.kbps.store(0, Ordering::Relaxed);
        self.stats.peak_permille.store(0, Ordering::Relaxed);
    }
}

impl Default for MicReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for MicReceiver {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn ingest_mic_packet(
    pkt: &[u8],
    cfg: &MicConfig,
    ring: &SpscRingBuffer,
    stats: &SharedMicStats,
    speaker_stats: &crate::SharedStats,
    hpf: &mut HighPassFilter,
    aec: &mut EchoSuppressor,
    decode_buf: &mut [i16; 2048],
    src_rate_atomic: &AtomicU32,
) -> usize {
    if pkt.len() < HEADER_SIZE {
        return 0;
    }
    let Some(hdr) = PacketHeader::decode(pkt) else {
        return 0;
    };
    stats.packets_rx.fetch_add(1, Ordering::Relaxed);

    if hdr.packet_type == PacketType::Pause {
        stats
            .status
            .store(MicStatus::Listening as u32, Ordering::Relaxed);
        stats.peak_permille.store(0, Ordering::Relaxed);
        return pkt.len();
    }
    if hdr.packet_type != PacketType::Data {
        return pkt.len();
    }

    src_rate_atomic.store(hdr.sample_rate.clamp(8_000, 96_000), Ordering::Relaxed);
    let payload = &pkt[HEADER_SIZE..];
    let channels = (hdr.channels as usize).clamp(1, 2);
    let decoded = match hdr.codec {
        Codec::PcmI16Le => audio_proto::decode_pcm_i16(payload, decode_buf),
        Codec::ImaAdpcm => adpcm::decode_block(payload, channels, decode_buf),
    };
    if decoded == 0 {
        return pkt.len();
    }

    // Downmix to mono in-place if 2ch arrived
    let mono_len = if channels == 2 {
        let frames = decoded / 2;
        for f in 0..frames {
            let avg = (decode_buf[f * 2] as i32 + decode_buf[f * 2 + 1] as i32) / 2;
            decode_buf[f] = avg as i16;
        }
        frames
    } else {
        decoded
    };

    let gain = (cfg.gain_percent.clamp(50, 200) as f32) / 100.0;
    let slice = &mut decode_buf[..mono_len];

    // 1. 80 Hz High-Pass Filter + software gain with soft clipping
    for s in slice.iter_mut() {
        let f = (*s as f32) / 32768.0;
        let filtered = hpf.process_sample(f);
        *s = audio_proto::apply_gain_soft_clip(filtered, gain);
    }

    // 2. Optional reference-guided echo suppression when phone speaker is active
    if cfg.echo_suppress {
        let far_peak = (speaker_stats.peak_permille.load(Ordering::Relaxed) as f32) / 1000.0;
        aec.process_block(slice, far_peak);
    }

    // 3. Peak meter for UI
    let mut peak: i32 = 0;
    for &s in slice.iter() {
        peak = peak.max((s as i32).abs());
    }
    stats
        .peak_permille
        .store(((peak as u32) * 1000) / 32767, Ordering::Relaxed);
    stats
        .status
        .store(MicStatus::Receiving as u32, Ordering::Relaxed);

    // 4. Push into lock-free ring buffer with tight latency cap (~80ms max)
    let sr = hdr.sample_rate.max(16_000) as usize;
    let max_buf = (sr * 80) / 1000;
    let cur = ring.len();
    if cur > max_buf {
        ring.discard_oldest(cur - (max_buf / 2));
    }
    ring.push_slice(slice);

    pkt.len()
}

#[allow(clippy::too_many_arguments)]
fn mic_udp_loop(
    cfg: MicConfig,
    running: Arc<AtomicBool>,
    ring: Arc<SpscRingBuffer>,
    stats: Arc<SharedMicStats>,
    speaker_ref: Arc<crate::SharedStats>,
    last_rx_ms: Arc<AtomicU64>,
    epoch: Instant,
    src_rate: Arc<AtomicU32>,
) {
    let Ok(sock) = UdpSocket::bind(("0.0.0.0", cfg.port)) else {
        stats.set_error(format!("麦克风 UDP 端口 {} 绑定失败", cfg.port));
        return;
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));

    let mut rx_buf = [0u8; MAX_UDP_PACKET_SIZE];
    let mut decode_buf = [0i16; 2048];
    let mut hpf = HighPassFilter::new(48_000, 80.0);
    let mut aec = EchoSuppressor::new();
    let mut bytes_win = 0u64;
    let mut last_tick = Instant::now();

    while running.load(Ordering::Acquire) {
        if let Ok(n) = sock.recv(&mut rx_buf) {
            let used = ingest_mic_packet(
                &rx_buf[..n],
                &cfg,
                &ring,
                &stats,
                &speaker_ref,
                &mut hpf,
                &mut aec,
                &mut decode_buf,
                &src_rate,
            );
            if used > 0 {
                bytes_win += used as u64;
                last_rx_ms.store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
            }
        }
        let elapsed = last_tick.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let kbps = ((bytes_win * 8) as f64 / elapsed.as_secs_f64() / 1000.0) as u32;
            stats.kbps.store(kbps, Ordering::Relaxed);
            bytes_win = 0;
            last_tick = Instant::now();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn mic_tcp_loop(
    cfg: MicConfig,
    running: Arc<AtomicBool>,
    ring: Arc<SpscRingBuffer>,
    stats: Arc<SharedMicStats>,
    speaker_ref: Arc<crate::SharedStats>,
    last_rx_ms: Arc<AtomicU64>,
    epoch: Instant,
    src_rate: Arc<AtomicU32>,
) {
    let Ok(listener) = TcpListener::bind(("127.0.0.1", cfg.port)) else {
        return;
    };
    let _ = listener.set_nonblocking(true);

    while running.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                handle_mic_tcp_client(
                    stream,
                    &cfg,
                    &running,
                    &ring,
                    &stats,
                    &speaker_ref,
                    &last_rx_ms,
                    epoch,
                    &src_rate,
                );
            }
            Err(_) => thread::sleep(Duration::from_millis(80)),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_mic_tcp_client(
    mut stream: TcpStream,
    cfg: &MicConfig,
    running: &AtomicBool,
    ring: &SpscRingBuffer,
    stats: &SharedMicStats,
    speaker_ref: &crate::SharedStats,
    last_rx_ms: &AtomicU64,
    epoch: Instant,
    src_rate: &AtomicU32,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));

    let mut len_buf = [0u8; 2];
    let mut pkt_buf = [0u8; MAX_UDP_PACKET_SIZE];
    let mut decode_buf = [0i16; 2048];
    let mut hpf = HighPassFilter::new(48_000, 80.0);
    let mut aec = EchoSuppressor::new();
    let mut bytes_win = 0u64;
    let mut last_tick = Instant::now();

    while running.load(Ordering::Acquire) {
        match stream.read_exact(&mut len_buf) {
            Ok(()) => {
                let pkt_len = u16::from_le_bytes(len_buf) as usize;
                if pkt_len < HEADER_SIZE || pkt_len > MAX_UDP_PACKET_SIZE {
                    break;
                }
                if stream.read_exact(&mut pkt_buf[..pkt_len]).is_err() {
                    break;
                }
                let used = ingest_mic_packet(
                    &pkt_buf[..pkt_len],
                    cfg,
                    ring,
                    stats,
                    speaker_ref,
                    &mut hpf,
                    &mut aec,
                    &mut decode_buf,
                    src_rate,
                );
                if used > 0 {
                    bytes_win += used as u64;
                    last_rx_ms.store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }

        let elapsed = last_tick.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let kbps = ((bytes_win * 8) as f64 / elapsed.as_secs_f64() / 1000.0) as u32;
            stats.kbps.store(kbps, Ordering::Relaxed);
            bytes_win = 0;
            last_tick = Instant::now();
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum RenderFormat {
    F32,
    I16,
}

#[cfg(windows)]
unsafe fn detect_render_format(wfx: *const WAVEFORMATEX) -> Result<RenderFormat, String> {
    unsafe {
        let tag = (*wfx).wFormatTag as u32;
        let bits = (*wfx).wBitsPerSample;
        if tag == WAVE_FORMAT_IEEE_FLOAT && bits == 32 {
            return Ok(RenderFormat::F32);
        }
        if tag == WAVE_FORMAT_PCM && bits == 16 {
            return Ok(RenderFormat::I16);
        }
        if tag == WAVE_FORMAT_EXTENSIBLE {
            let ext = &*(wfx as *const WAVEFORMATEXTENSIBLE);
            let subformat = ext.SubFormat;
            if subformat == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
                return Ok(RenderFormat::F32);
            }
            if subformat == KSDATAFORMAT_SUBTYPE_PCM && bits == 16 {
                return Ok(RenderFormat::I16);
            }
        }
        Err(format!("Unsupported virtual mic render format (tag={tag}, bits={bits})"))
    }
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn run_wasapi_mic_renderer(
    cfg: &MicConfig,
    running: &AtomicBool,
    ring: &SpscRingBuffer,
    stats: &SharedMicStats,
    test_buf: &Mutex<(u32, Vec<i16>)>,
    last_rx_ms: &AtomicU64,
    epoch: Instant,
    src_rate_atomic: &AtomicU32,
) -> Result<(), String> {
    let target_id = cfg
        .render_device_id
        .clone()
        .or_else(|| crate::find_preferred_virtual_mic_render_device().map(|d| d.id));

    // If no virtual audio cable (VB-Cable / VoiceMeeter) is installed yet, run a lightweight
    // software drain loop so live metering and built-in 3s record-and-playback self-test still work.
    let Some(wanted_id) = target_id else {
        let mut mono_tmp = vec![0i16; 960];
        let mut next_tick = Instant::now();
        while running.load(Ordering::Acquire) {
            next_tick += Duration::from_millis(20);
            let now = Instant::now();
            if next_tick > now {
                thread::sleep(next_tick - now);
            } else {
                next_tick = now;
            }

            let now_ms = epoch.elapsed().as_millis() as u64;
            let last_ms = last_rx_ms.load(Ordering::Relaxed);
            if last_ms > 0 && now_ms.saturating_sub(last_ms) > 1500 {
                stats
                    .status
                    .store(MicStatus::Listening as u32, Ordering::Relaxed);
                stats.peak_permille.store(0, Ordering::Relaxed);
            }

            let sr = src_rate_atomic.load(Ordering::Relaxed).max(8_000);
            let frames = ((sr as usize) / 50).max(160); // 20 ms
            if mono_tmp.len() < frames {
                mono_tmp.resize(frames, 0);
            }
            let read = ring.pop_slice(&mut mono_tmp[..frames]);
            if read < frames {
                mono_tmp[read..frames].fill(0);
            }
            record_test_samples(stats, test_buf, sr, &mono_tmp[..frames]);
        }
        return Ok(());
    };

    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        struct ComDrop(bool);
        impl Drop for ComDrop {
            fn drop(&mut self) {
                if self.0 {
                    unsafe {
                        CoUninitialize();
                    }
                }
            }
        }
        let _com = ComDrop(hr.is_ok());

        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("MMDeviceEnumerator init failed: {e}"))?;

        let wide: Vec<u16> = wanted_id.encode_utf16().chain(std::iter::once(0)).collect();
        let device: IMMDevice = enumerator
            .GetDevice(PCWSTR(wide.as_ptr()))
            .map_err(|e| format!("无法打开虚拟麦克风渲染设备: {e}"))?;

        let (audio_client, dst_rate, dst_channels, fmt, event_opt) =
            init_shared_render_client(&device, "虚拟声卡")?;
        let _ev = event_opt.map(HandleGuard);

        let buffer_frames = audio_client
            .GetBufferSize()
            .map_err(|e| format!("GetBufferSize failed: {e}"))?;

        let render_client: IAudioRenderClient = audio_client
            .GetService()
            .map_err(|e| format!("GetService(IAudioRenderClient) failed: {e}"))?;

        audio_client
            .Start()
            .map_err(|e| format!("Mic WASAPI Start failed: {e}"))?;

        let mut mono_tmp = vec![0i16; (buffer_frames as usize).max(1024)];
        let mut phase = 0.0f64;
        let mut cur_sample = 0.0f32;
        let mut next_sample = 0.0f32;

        while running.load(Ordering::Acquire) {
            let ready = if let Some(ev) = event_opt {
                WaitForSingleObject(ev, 40) == WAIT_OBJECT_0
            } else {
                thread::sleep(Duration::from_millis(10));
                true
            };
            let now_ms = epoch.elapsed().as_millis() as u64;
            let last_ms = last_rx_ms.load(Ordering::Relaxed);
            if last_ms > 0 && now_ms.saturating_sub(last_ms) > 1500 {
                stats
                    .status
                    .store(MicStatus::Listening as u32, Ordering::Relaxed);
                stats.peak_permille.store(0, Ordering::Relaxed);
            }

            if !ready {
                continue;
            }

            let padding = audio_client.GetCurrentPadding().unwrap_or(buffer_frames);
            let avail_frames = buffer_frames.saturating_sub(padding) as usize;
            if avail_frames == 0 {
                continue;
            }

            let Ok(ptr) = render_client.GetBuffer(avail_frames as u32) else {
                continue;
            };

            let src_rate = src_rate_atomic.load(Ordering::Relaxed).max(8_000);
            let ratio = (src_rate as f64) / (dst_rate as f64);

            if (ratio - 1.0).abs() < 0.005 {
                // Direct 1:1 zero-resampling copy
                if mono_tmp.len() < avail_frames {
                    mono_tmp.resize(avail_frames, 0);
                }
                let read = ring.pop_slice(&mut mono_tmp[..avail_frames]);
                if read < avail_frames {
                    mono_tmp[read..avail_frames].fill(0);
                }
                write_mono_to_render_buf(ptr, &mono_tmp[..avail_frames], dst_channels, fmt);
            } else {
                // Lightweight linear interpolation if phone mic rate differs from virtual cable rate
                if mono_tmp.len() < avail_frames {
                    mono_tmp.resize(avail_frames, 0);
                }
                for out_s in &mut mono_tmp[..avail_frames] {
                    while phase >= 1.0 {
                        cur_sample = next_sample;
                        let mut one = [0i16; 1];
                        next_sample = if ring.pop_slice(&mut one) == 1 {
                            (one[0] as f32) / 32768.0
                        } else {
                            0.0
                        };
                        phase -= 1.0;
                    }
                    let interp = cur_sample + (next_sample - cur_sample) * (phase as f32);
                    *out_s = (interp.clamp(-1.0, 1.0) * 32767.0) as i16;
                    phase += ratio;
                }
                write_mono_to_render_buf(ptr, &mono_tmp[..avail_frames], dst_channels, fmt);
            }

            record_test_samples(stats, test_buf, dst_rate, &mono_tmp[..avail_frames]);
            let _ = render_client.ReleaseBuffer(avail_frames as u32, 0);
        }

        let _ = audio_client.Stop();
        Ok(())
    }
}

#[inline]
fn record_test_samples(
    stats: &SharedMicStats,
    test_buf: &Mutex<(u32, Vec<i16>)>,
    sample_rate: u32,
    samples: &[i16],
) {
    if stats.test_state.load(Ordering::Relaxed) != 1 {
        return;
    }
    if let Ok(mut guard) = test_buf.lock() {
        guard.0 = sample_rate;
        let max_samples = (sample_rate as usize) * 3;
        if guard.1.len() < max_samples {
            let take = (max_samples - guard.1.len()).min(samples.len());
            guard.1.extend_from_slice(&samples[..take]);
        }
    }
}

#[cfg(windows)]
fn play_mono_pcm_wasapi(
    samples: &[i16],
    src_rate: u32,
    preferred_device_id: Option<&str>,
    avoid_device_id: Option<&str>,
    running: &AtomicBool,
) -> Result<(), String> {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        struct ComDrop(bool);
        impl Drop for ComDrop {
            fn drop(&mut self) {
                if self.0 {
                    unsafe {
                        CoUninitialize();
                    }
                }
            }
        }
        let _com = ComDrop(hr.is_ok());

        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("回放初始化失败: {e}"))?;

        let open_by_id = |id: &str| -> Option<IMMDevice> {
            let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
            enumerator.GetDevice(PCWSTR(wide.as_ptr())).ok()
        };

        let mut device: Option<IMMDevice> = None;
        if let Some(pref) = preferred_device_id {
            if Some(pref) != avoid_device_id {
                device = open_by_id(pref);
            }
        }
        if device.is_none() {
            if let Ok(def_dev) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
                let def_id = def_dev
                    .GetId()
                    .ok()
                    .and_then(|p| {
                        let s = p.to_string().ok();
                        CoTaskMemFree(Some(p.0 as *const _));
                        s
                    });
                if def_id.as_deref() != avoid_device_id {
                    device = Some(def_dev);
                }
            }
        }
        if device.is_none() {
            for dev_info in crate::list_output_devices() {
                if Some(dev_info.id.as_str()) != avoid_device_id {
                    if let Some(d) = open_by_id(&dev_info.id) {
                        device = Some(d);
                        break;
                    }
                }
            }
        }
        let device = device.ok_or_else(|| "未找到可用于回放的音频输出设备".to_string())?;

        let (audio_client, dst_rate, dst_channels, fmt, event_opt) =
            init_shared_render_client(&device, "回放设备")?;
        let _ev = event_opt.map(HandleGuard);

        let buffer_frames = audio_client
            .GetBufferSize()
            .map_err(|e| format!("GetBufferSize failed: {e}"))?;

        let render_client: IAudioRenderClient = audio_client
            .GetService()
            .map_err(|e| format!("GetService failed: {e}"))?;

        audio_client
            .Start()
            .map_err(|e| format!("回放启动失败: {e}"))?;

        let ratio = (src_rate as f64) / (dst_rate as f64);
        let mut src_pos = 0.0f64;
        let mut mono_tmp = vec![0i16; (buffer_frames as usize).max(1024)];
        let total_src = samples.len();

        while running.load(Ordering::Acquire) && (src_pos as usize) < total_src {
            if let Some(ev) = event_opt {
                if WaitForSingleObject(ev, 50) != WAIT_OBJECT_0 {
                    continue;
                }
            } else {
                thread::sleep(Duration::from_millis(10));
            }
            let padding = audio_client.GetCurrentPadding().unwrap_or(buffer_frames);
            let avail = buffer_frames.saturating_sub(padding) as usize;
            if avail == 0 {
                continue;
            }
            let Ok(ptr) = render_client.GetBuffer(avail as u32) else {
                continue;
            };
            if mono_tmp.len() < avail {
                mono_tmp.resize(avail, 0);
            }
            if (ratio - 1.0).abs() < 0.005 {
                let idx = src_pos as usize;
                let rem = total_src.saturating_sub(idx);
                let take = rem.min(avail);
                mono_tmp[..take].copy_from_slice(&samples[idx..idx + take]);
                if take < avail {
                    mono_tmp[take..avail].fill(0);
                }
                src_pos += take as f64;
            } else {
                for out_s in &mut mono_tmp[..avail] {
                    let idx = src_pos as usize;
                    if idx >= total_src {
                        *out_s = 0;
                    } else {
                        let s0 = samples[idx] as f32;
                        let s1 = samples.get(idx + 1).copied().unwrap_or(samples[idx]) as f32;
                        let frac = (src_pos - (idx as f64)) as f32;
                        *out_s = (s0 + (s1 - s0) * frac).clamp(-32768.0, 32767.0) as i16;
                    }
                    src_pos += ratio;
                }
            }
            write_mono_to_render_buf(ptr, &mono_tmp[..avail], dst_channels, fmt);
            let _ = render_client.ReleaseBuffer(avail as u32, 0);
        }

        // Let the last 60ms of WASAPI buffer drain cleanly before stopping
        thread::sleep(Duration::from_millis(70));
        let _ = audio_client.Stop();
        Ok(())
    }
}

#[cfg(not(windows))]
fn play_mono_pcm_wasapi(
    _samples: &[i16],
    _src_rate: u32,
    _preferred_device_id: Option<&str>,
    _avoid_device_id: Option<&str>,
    _running: &AtomicBool,
) -> Result<(), String> {
    Err("WASAPI playback is only supported on Windows".to_string())
}

#[cfg(windows)]
struct HandleGuard(HANDLE);

#[cfg(windows)]
impl Drop for HandleGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Initialize a WASAPI shared-mode render client with automatic fallback:
/// 1) Event-driven shared mode (`hnsBufferDuration = 0`, lowest CPU & jitter)
/// 2) Timer-driven shared mode (`flags = 0`, `40ms` buffer) if the driver rejects event callbacks
///    (common on some virtual audio cables or S/PDIF drivers).
#[cfg(windows)]
unsafe fn init_shared_render_client(
    device: &IMMDevice,
    label: &str,
) -> Result<(IAudioClient, u32, usize, RenderFormat, Option<HANDLE>), String> {
    unsafe {
        // Attempt 1: Event-driven shared mode with engine default period (duration = 0)
        {
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| format!("无法激活{label}: {e}"))?;
            let wfx_ptr = client
                .GetMixFormat()
                .map_err(|e| format!("{label} GetMixFormat 失败: {e}"))?;
            let dst_rate = (*wfx_ptr).nSamplesPerSec.max(8_000);
            let dst_channels = (*wfx_ptr).nChannels as usize;
            let fmt = detect_render_format(wfx_ptr)?;

            let init_res = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                0,
                0,
                wfx_ptr,
                None,
            );
            CoTaskMemFree(Some(wfx_ptr as *const _));

            if init_res.is_ok() {
                if let Ok(event) = CreateEventW(None, false, false, PCWSTR::null()) {
                    if client.SetEventHandle(event).is_ok() {
                        return Ok((client, dst_rate, dst_channels, fmt, Some(event)));
                    }
                    let _ = CloseHandle(event);
                }
            }
        }

        // Attempt 2: Timer-driven shared mode fallback (universal driver compatibility)
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("无法激活{label}: {e}"))?;
        let wfx_ptr = client
            .GetMixFormat()
            .map_err(|e| format!("{label} GetMixFormat 失败: {e}"))?;
        let dst_rate = (*wfx_ptr).nSamplesPerSec.max(8_000);
        let dst_channels = (*wfx_ptr).nChannels as usize;
        let fmt = detect_render_format(wfx_ptr)?;

        let init_res = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            0,
            400_000,
            0,
            wfx_ptr,
            None,
        );
        CoTaskMemFree(Some(wfx_ptr as *const _));

        if let Err(e) = init_res {
            let code = e.code().0 as u32;
            if code == 0x8889_000A {
                return Err(format!(
                    "{label}被独占或通道冲突 (0x8889000A)：请勿选 16 Ch，改选「扬声器 (VB-Audio Virtual Cable)」并确认未开启独占模式"
                ));
            }
            return Err(format!("{label} WASAPI 初始化失败: {e}"));
        }

        Ok((client, dst_rate, dst_channels, fmt, None))
    }
}

#[cfg(windows)]
unsafe fn write_mono_to_render_buf(
    ptr: *mut u8,
    mono: &[i16],
    dst_channels: usize,
    fmt: RenderFormat,
) {
    unsafe {
        match fmt {
            RenderFormat::F32 => {
                let dst = std::slice::from_raw_parts_mut(ptr as *mut f32, mono.len() * dst_channels);
                for (f, &s) in mono.iter().enumerate() {
                    let v = (s as f32) / 32768.0;
                    let base = f * dst_channels;
                    for ch in 0..dst_channels {
                        dst[base + ch] = v;
                    }
                }
            }
            RenderFormat::I16 => {
                let dst = std::slice::from_raw_parts_mut(ptr as *mut i16, mono.len() * dst_channels);
                for (f, &s) in mono.iter().enumerate() {
                    let base = f * dst_channels;
                    for ch in 0..dst_channels {
                        dst[base + ch] = s;
                    }
                }
            }
        }
    }
}

#[cfg(not(windows))]
#[allow(clippy::too_many_arguments)]
fn run_wasapi_mic_renderer(
    _cfg: &MicConfig,
    _running: &AtomicBool,
    _ring: &SpscRingBuffer,
    _stats: &SharedMicStats,
    _test_buf: &Mutex<(u32, Vec<i16>)>,
    _last_rx_ms: &AtomicU64,
    _epoch: Instant,
    _src_rate_atomic: &AtomicU32,
) -> Result<(), String> {
    Err("WASAPI mic render is only supported on Windows".to_string())
}
