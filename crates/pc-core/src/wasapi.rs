//! Windows WASAPI Loopback capture + dual-transport (Wi-Fi UDP / USB ADB TCP) sender.

use crate::{AudioDeviceInfo, SharedStats, StreamConfig, StreamStatus};
use audio_proto::adpcm;
use audio_proto::dtx::{DtxAction, SilenceDetector};
use audio_proto::{
    Codec, HEADER_SIZE, MAX_PAYLOAD_SIZE, MAX_UDP_PACKET_SIZE, PacketHeader, PacketType,
    TransportMode,
};
use std::io::Write;
use std::net::{TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[cfg(windows)]
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
#[cfg(windows)]
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE_ACTIVE, IAudioCaptureClient, IAudioClient,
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
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
#[cfg(windows)]
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
#[cfg(windows)]
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
#[cfg(windows)]
use windows::core::{PCWSTR, PWSTR};

/// Unified low-overhead packet sink supporting Wi-Fi UDP, USB ADB TCP,
/// and automatic seamless USB -> Wi-Fi fallback if the USB cable is unplugged.
enum PacketSink {
    Udp(UdpSocket),
    Tcp {
        target: String,
        stream: Option<TcpStream>,
        consecutive_failures: u32,
        fallback_wifi: Option<String>,
    },
}

impl PacketSink {
    fn open(config: &StreamConfig) -> Result<Self, String> {
        match config.transport {
            TransportMode::WifiUdp => {
                let socket =
                    UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("UDP bind failed: {e}"))?;
                let target = format!("{}:{}", config.target_ip.trim(), config.port);
                socket
                    .connect(&target)
                    .map_err(|e| format!("Invalid target {target}: {e}"))?;
                Ok(Self::Udp(socket))
            }
            TransportMode::UsbTcp => {
                let target = format!("127.0.0.1:{}", config.port);
                let stream = TcpStream::connect(&target).map_err(|e| {
                    format!("USB 隧道连接失败 ({target}): {e} — 请先在手机端点击「启动音箱接收」")
                })?;
                let _ = stream.set_nodelay(true);
                let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                let fallback_wifi = if config.usb_prefer
                    && !config.target_ip.trim().is_empty()
                    && config.target_ip.trim() != "127.0.0.1"
                {
                    Some(format!("{}:{}", config.target_ip.trim(), config.port))
                } else {
                    None
                };
                Ok(Self::Tcp {
                    target,
                    stream: Some(stream),
                    consecutive_failures: 0,
                    fallback_wifi,
                })
            }
        }
    }

    fn send_packet(&mut self, pkt: &[u8]) -> bool {
        let mut switch_to_udp: Option<String> = None;
        let ok = match self {
            Self::Udp(sock) => sock.send(pkt).is_ok(),
            Self::Tcp {
                target,
                stream,
                consecutive_failures,
                fallback_wifi,
            } => {
                if stream.is_none() {
                    if let Ok(s) = TcpStream::connect(target.as_str()) {
                        let _ = s.set_nodelay(true);
                        let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
                        *stream = Some(s);
                        *consecutive_failures = 0;
                    }
                }
                if let Some(s) = stream.as_mut() {
                    let len_hdr = (pkt.len() as u16).to_le_bytes();
                    if s.write_all(&len_hdr).is_ok() && s.write_all(pkt).is_ok() {
                        *consecutive_failures = 0;
                        true
                    } else {
                        *stream = None;
                        *consecutive_failures = consecutive_failures.saturating_add(1);
                        if *consecutive_failures >= 5 {
                            switch_to_udp = fallback_wifi.clone();
                        }
                        false
                    }
                } else {
                    *consecutive_failures = consecutive_failures.saturating_add(1);
                    if *consecutive_failures >= 5 {
                        switch_to_udp = fallback_wifi.clone();
                    }
                    false
                }
            }
        };

        if let Some(wifi_target) = switch_to_udp {
            if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
                if sock.connect(&wifi_target).is_ok() {
                    let sent = sock.send(pkt).is_ok();
                    *self = Self::Udp(sock);
                    return sent;
                }
            }
        }
        ok
    }
}

#[cfg(windows)]
struct ComGuard {
    should_uninit: bool,
}

#[cfg(windows)]
impl ComGuard {
    fn init() -> Self {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            Self {
                should_uninit: hr.is_ok(),
            }
        }
    }
}

#[cfg(windows)]
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

#[cfg(windows)]
fn device_id_and_name(device: &IMMDevice) -> Option<(String, String)> {
    unsafe {
        let id_pwstr: PWSTR = device.GetId().ok()?;
        let id = id_pwstr.to_string().ok()?;
        CoTaskMemFree(Some(id_pwstr.0 as *const _));

        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        let mut prop = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        let name = prop.to_string();
        let _ = PropVariantClear(&mut prop);
        Some((
            id,
            if name.is_empty() {
                "Audio Output".to_string()
            } else {
                name
            },
        ))
    }
}

/// Enumerate active Windows playback endpoints.
#[cfg(windows)]
pub fn list_render_devices() -> Result<Vec<AudioDeviceInfo>, String> {
    let _com = ComGuard::init();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator) failed: {e}"))?;

        let default_id = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .ok()
            .and_then(|d| device_id_and_name(&d).map(|(id, _)| id));

        let collection = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("EnumAudioEndpoints failed: {e}"))?;
        let count = collection.GetCount().unwrap_or(0);

        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            if let Ok(dev) = collection.Item(i) {
                if let Some((id, name)) = device_id_and_name(&dev) {
                    let is_default = default_id.as_deref() == Some(id.as_str());
                    out.push(AudioDeviceInfo {
                        id,
                        name,
                        is_default,
                    });
                }
            }
        }
        out.sort_by_key(|d| !d.is_default);
        Ok(out)
    }
}

#[cfg(not(windows))]
pub fn list_render_devices() -> Result<Vec<AudioDeviceInfo>, String> {
    Ok(Vec::new())
}

#[derive(Debug, Clone, Copy)]
enum SampleFormat {
    F32,
    I16,
}

#[cfg(windows)]
unsafe fn detect_sample_format(wfx: *const WAVEFORMATEX) -> Result<SampleFormat, String> {
    unsafe {
        let tag = (*wfx).wFormatTag as u32;
        let bits = (*wfx).wBitsPerSample;

        if tag == WAVE_FORMAT_IEEE_FLOAT && bits == 32 {
            return Ok(SampleFormat::F32);
        }
        if tag == WAVE_FORMAT_PCM && bits == 16 {
            return Ok(SampleFormat::I16);
        }
        if tag == WAVE_FORMAT_EXTENSIBLE {
            let ext = &*(wfx as *const WAVEFORMATEXTENSIBLE);
            let subformat = ext.SubFormat;
            if subformat == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
                return Ok(SampleFormat::F32);
            }
            if subformat == KSDATAFORMAT_SUBTYPE_PCM && bits == 16 {
                return Ok(SampleFormat::I16);
            }
        }
        Err(format!(
            "Unsupported WASAPI mix format (tag={tag}, bits={bits})"
        ))
    }
}

/// Lightweight stateful linear resampler + channel mixer + gain soft-clipper.
/// Handles any sample rate conversion (e.g. 48k -> 44.1k, 48k -> 24k, 96k -> 48k)
/// and Stereo <-> Mono downmixing with zero heap allocations on the hot path.
struct AudioConverter {
    src_rate: f64,
    dst_rate: f64,
    phase: f64,
    prev_frame: [f32; 2],
}

impl AudioConverter {
    fn new(src_rate: u32, dst_rate: u32) -> Self {
        Self {
            src_rate: src_rate as f64,
            dst_rate: dst_rate as f64,
            phase: 0.0,
            prev_frame: [0.0; 2],
        }
    }

    #[inline]
    fn read_stereo_sample(
        raw: &[u8],
        frame: usize,
        src_channels: usize,
        fmt: SampleFormat,
    ) -> (f32, f32) {
        match fmt {
            SampleFormat::F32 => {
                let s: &[f32] = unsafe {
                    std::slice::from_raw_parts(raw.as_ptr() as *const f32, (frame + 1) * src_channels)
                };
                let base = frame * src_channels;
                let l = s[base];
                let r = if src_channels >= 2 { s[base + 1] } else { l };
                (l, r)
            }
            SampleFormat::I16 => {
                let s: &[i16] = unsafe {
                    std::slice::from_raw_parts(raw.as_ptr() as *const i16, (frame + 1) * src_channels)
                };
                let base = frame * src_channels;
                let l = (s[base] as f32) / 32768.0;
                let r = if src_channels >= 2 {
                    (s[base + 1] as f32) / 32768.0
                } else {
                    l
                };
                (l, r)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn process(
        &mut self,
        raw: &[u8],
        frames: usize,
        src_channels: usize,
        dst_channels: usize,
        fmt: SampleFormat,
        silent: bool,
        gain: f32,
        out: &mut Vec<i16>,
    ) -> i16 {
        if frames == 0 {
            return 0;
        }
        let step = self.src_rate / self.dst_rate;
        let apply_gain = (gain - 1.0).abs() > 0.01;
        let mut peak: i32 = 0;

        if silent {
            // Fast silence path preserving resampler phase continuity.
            let mut count = 0usize;
            while self.phase < frames as f64 {
                count += 1;
                self.phase += step;
            }
            self.phase -= frames as f64;
            self.prev_frame = [0.0; 2];
            out.resize(out.len() + count * dst_channels, 0);
            return 0;
        }

        // Fast pass-through path when sample rates match identically.
        if (self.src_rate - self.dst_rate).abs() < 0.5 {
            for f in 0..frames {
                let (l, r) = Self::read_stereo_sample(raw, f, src_channels, fmt);
                if dst_channels == 1 {
                    let mono = (l + r) * 0.5;
                    let c = if apply_gain {
                        audio_proto::apply_gain_soft_clip(mono, gain)
                    } else {
                        (mono.clamp(-1.0, 1.0) * 32767.0) as i16
                    };
                    peak = peak.max((c as i32).abs());
                    out.push(c);
                } else {
                    for s in [l, r] {
                        let c = if apply_gain {
                            audio_proto::apply_gain_soft_clip(s, gain)
                        } else {
                            (s.clamp(-1.0, 1.0) * 32767.0) as i16
                        };
                        peak = peak.max((c as i32).abs());
                        out.push(c);
                    }
                }
            }
            let (ll, rr) = Self::read_stereo_sample(raw, frames - 1, src_channels, fmt);
            self.prev_frame = [ll, rr];
            return peak.min(32767) as i16;
        }

        // Linear-interpolated resampling path (supports 48k->44.1k, 48k->24k, 96k->48k, etc.).
        while self.phase < frames as f64 {
            let idx = self.phase.floor() as isize;
            let frac = (self.phase - (idx as f64)) as f32;

            let (l0, r0) = if idx < 0 {
                (self.prev_frame[0], self.prev_frame[1])
            } else {
                Self::read_stereo_sample(raw, idx as usize, src_channels, fmt)
            };
            let next_idx = ((idx + 1).max(0) as usize).min(frames - 1);
            let (l1, r1) = Self::read_stereo_sample(raw, next_idx, src_channels, fmt);

            let l = l0 + (l1 - l0) * frac;
            let r = r0 + (r1 - r0) * frac;

            if dst_channels == 1 {
                let mono = (l + r) * 0.5;
                let c = if apply_gain {
                    audio_proto::apply_gain_soft_clip(mono, gain)
                } else {
                    (mono.clamp(-1.0, 1.0) * 32767.0) as i16
                };
                peak = peak.max((c as i32).abs());
                out.push(c);
            } else {
                for s in [l, r] {
                    let c = if apply_gain {
                        audio_proto::apply_gain_soft_clip(s, gain)
                    } else {
                        (s.clamp(-1.0, 1.0) * 32767.0) as i16
                    };
                    peak = peak.max((c as i32).abs());
                    out.push(c);
                }
            }

            self.phase += step;
        }
        self.phase -= frames as f64;
        let (ll, rr) = Self::read_stereo_sample(raw, frames - 1, src_channels, fmt);
        self.prev_frame = [ll, rr];
        peak.min(32767) as i16
    }
}

/// Main WASAPI loopback capture -> packetization -> UDP / USB-TCP send loop.
/// Automatically reconnects if Windows invalidates the audio endpoint (e.g. default device change).
#[cfg(windows)]
pub fn run_loopback_streamer(
    config: &StreamConfig,
    running: &AtomicBool,
    stats: &SharedStats,
) -> Result<(), String> {
    let _com = ComGuard::init();
    let mut sink = PacketSink::open(config)?;
    let mut seq: u32 = 0;

    while running.load(Ordering::Acquire) {
        match run_loopback_session(config, running, stats, &mut sink, &mut seq) {
            Ok(SessionExit::Stopped) => break,
            Ok(SessionExit::DeviceInvalidated) => {
                // Seamlessly re-open new default/active audio endpoint after brief settle delay.
                std::thread::sleep(Duration::from_millis(300));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
enum SessionExit {
    Stopped,
    DeviceInvalidated,
}

#[cfg(windows)]
fn run_loopback_session(
    config: &StreamConfig,
    running: &AtomicBool,
    stats: &SharedStats,
    sink: &mut PacketSink,
    seq: &mut u32,
) -> Result<SessionExit, String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("MMDeviceEnumerator init failed: {e}"))?;

        let device: IMMDevice = if let Some(ref wanted_id) = config.device_id {
            let wide: Vec<u16> = wanted_id.encode_utf16().chain(std::iter::once(0)).collect();
            enumerator
                .GetDevice(PCWSTR(wide.as_ptr()))
                .or_else(|_| enumerator.GetDefaultAudioEndpoint(eRender, eConsole))
                .map_err(|e| format!("Failed to open audio device: {e}"))?
        } else {
            enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .map_err(|e| format!("No default playback device found: {e}"))?
        };

        let audio_client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("IAudioClient activate failed: {e}"))?;

        let wfx_ptr = audio_client
            .GetMixFormat()
            .map_err(|e| format!("GetMixFormat failed: {e}"))?;

        let raw_sample_rate = (*wfx_ptr).nSamplesPerSec;
        let sample_rate = match config.target_sample_rate {
            96_000 | 48_000 | 44_100 | 24_000 => config.target_sample_rate,
            _ => {
                if raw_sample_rate > 48_000 {
                    48_000
                } else {
                    raw_sample_rate
                }
            }
        };
        let gain = (config.gain_percent.clamp(50, 200) as f32) / 100.0;
        let src_channels = (*wfx_ptr).nChannels as usize;
        let dst_channels = (config.target_channels as usize).clamp(1, 2);
        let sample_fmt = detect_sample_format(wfx_ptr)?;
        let mut converter = AudioConverter::new(raw_sample_rate, sample_rate);

        stats.sample_rate.store(sample_rate, Ordering::Relaxed);
        stats.channels.store(dst_channels as u32, Ordering::Relaxed);

        let buffer_duration_hns = 1_000_000i64;
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;

        let init_res = audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            buffer_duration_hns,
            0,
            wfx_ptr,
            None,
        );
        CoTaskMemFree(Some(wfx_ptr as *const _));
        init_res.map_err(|e| format!("IAudioClient::Initialize failed: {e}"))?;

        let event: HANDLE = CreateEventW(None, false, false, PCWSTR::null())
            .map_err(|e| format!("CreateEventW failed: {e}"))?;

        struct HandleGuard(HANDLE);
        impl Drop for HandleGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
        let _event_guard = HandleGuard(event);

        audio_client
            .SetEventHandle(event)
            .map_err(|e| format!("SetEventHandle failed: {e}"))?;

        let capture_client: IAudioCaptureClient = audio_client
            .GetService()
            .map_err(|e| format!("GetService(IAudioCaptureClient) failed: {e}"))?;

        audio_client
            .Start()
            .map_err(|e| format!("IAudioClient::Start failed: {e}"))?;

        let flush_ms = config.power_mode.packet_duration_ms();
        let target_flush_frames = ((sample_rate as u64 * flush_ms as u64) / 1000).max(240) as usize;
        let target_flush_samples = target_flush_frames * dst_channels;

        let mut accum_samples: Vec<i16> = Vec::with_capacity(target_flush_samples * 4);
        let mut pkt_buf = [0u8; MAX_UDP_PACKET_SIZE];

        let mut dtx = SilenceDetector::new(sample_rate, config.silence_hangover_ms, 24);
        if !config.silence_sleep {
            dtx.reset_active();
        }

        let mut bytes_window: u64 = 0;
        let mut last_kbps_tick = Instant::now();
        let mut last_audio_tick = Instant::now();
        let mut invalidated = false;

        while running.load(Ordering::Acquire) {
            let wait_res = WaitForSingleObject(event, 25);
            let mut got_frames = false;

            if wait_res == WAIT_OBJECT_0 {
                loop {
                    let next_len = match capture_client.GetNextPacketSize() {
                        Ok(n) => n,
                        Err(_) => {
                            invalidated = true;
                            break;
                        }
                    };
                    if next_len == 0 {
                        break;
                    }

                    let mut data_ptr = std::ptr::null_mut();
                    let mut num_frames = 0u32;
                    let mut buf_flags = 0u32;

                    if capture_client
                        .GetBuffer(&mut data_ptr, &mut num_frames, &mut buf_flags, None, None)
                        .is_err()
                    {
                        invalidated = true;
                        break;
                    }

                    let frames = num_frames as usize;
                    if frames > 0 {
                        got_frames = true;
                        let is_silent = (buf_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0
                            || data_ptr.is_null();
                        let bytes_per_frame = match sample_fmt {
                            SampleFormat::F32 => src_channels * 4,
                            SampleFormat::I16 => src_channels * 2,
                        };
                        let raw = if is_silent {
                            &[][..]
                        } else {
                            std::slice::from_raw_parts(data_ptr, frames * bytes_per_frame)
                        };

                        let peak = converter.process(
                            raw,
                            frames,
                            src_channels,
                            dst_channels,
                            sample_fmt,
                            is_silent,
                            gain,
                            &mut accum_samples,
                        );
                        let permille = ((peak as u32) * 1000) / 32767;
                        stats.peak_permille.store(permille, Ordering::Relaxed);
                        last_audio_tick = Instant::now();
                    }

                    let _ = capture_client.ReleaseBuffer(num_frames);
                }
            }

            if invalidated {
                let _ = audio_client.Stop();
                return Ok(SessionExit::DeviceInvalidated);
            }

            if !got_frames && config.silence_sleep && !dtx.is_sleeping() {
                if last_audio_tick.elapsed()
                    >= Duration::from_millis(config.silence_hangover_ms as u64)
                {
                    let silent_frames = ((sample_rate as u64 * config.silence_hangover_ms as u64)
                        / 1000) as usize;
                    let dummy = vec![0i16; silent_frames.min(4800) * dst_channels];
                    if dtx.process(&dummy, dst_channels) == DtxAction::EmitPause {
                        send_pause_packet(
                            sink,
                            &mut pkt_buf,
                            config,
                            dst_channels as u8,
                            sample_rate,
                            seq,
                            stats,
                        );
                    }
                    accum_samples.clear();
                    stats.peak_permille.store(0, Ordering::Relaxed);
                }
            }

            if accum_samples.len() >= target_flush_samples {
                let action = if config.silence_sleep {
                    dtx.process(&accum_samples, dst_channels)
                } else {
                    DtxAction::SendAudio
                };

                match action {
                    DtxAction::SendAudio => {
                        stats
                            .status
                            .store(StreamStatus::Streaming as u32, Ordering::Relaxed);
                        let sent = send_audio_chunks(
                            sink,
                            &accum_samples,
                            &mut pkt_buf,
                            config,
                            dst_channels,
                            sample_rate,
                            seq,
                            stats,
                        );
                        bytes_window += sent;
                    }
                    DtxAction::EmitPause => {
                        send_pause_packet(
                            sink,
                            &mut pkt_buf,
                            config,
                            dst_channels as u8,
                            sample_rate,
                            seq,
                            stats,
                        );
                        stats.peak_permille.store(0, Ordering::Relaxed);
                    }
                    DtxAction::Silent => {
                        stats
                            .status
                            .store(StreamStatus::SilenceSleep as u32, Ordering::Relaxed);
                        stats.peak_permille.store(0, Ordering::Relaxed);
                    }
                }
                accum_samples.clear();
            }

            let elapsed = last_kbps_tick.elapsed();
            if elapsed >= Duration::from_secs(1) {
                let kbps = ((bytes_window * 8) as f64 / elapsed.as_secs_f64() / 1000.0) as u32;
                stats.kbps.store(kbps, Ordering::Relaxed);
                bytes_window = 0;
                last_kbps_tick = Instant::now();
            }
        }

        send_pause_packet(
            sink,
            &mut pkt_buf,
            config,
            dst_channels as u8,
            sample_rate,
            seq,
            stats,
        );

        let _ = audio_client.Stop();
        Ok(SessionExit::Stopped)
    }
}

#[cfg(not(windows))]
pub fn run_loopback_streamer(
    _config: &StreamConfig,
    _running: &AtomicBool,
    _stats: &SharedStats,
) -> Result<(), String> {
    Err("WASAPI loopback is only supported on Windows".to_string())
}

fn send_pause_packet(
    sink: &mut PacketSink,
    pkt_buf: &mut [u8; MAX_UDP_PACKET_SIZE],
    config: &StreamConfig,
    channels: u8,
    sample_rate: u32,
    seq: &mut u32,
    stats: &SharedStats,
) {
    let hdr = PacketHeader {
        packet_type: PacketType::Pause,
        codec: config.codec,
        channels,
        power_mode: config.power_mode,
        sample_rate,
        seq: *seq,
    };
    *seq = seq.wrapping_add(1);
    if let Some(n) = hdr.encode(pkt_buf) {
        if sink.send_packet(&pkt_buf[..n]) {
            stats.packets_sent.fetch_add(1, Ordering::Relaxed);
            stats.bytes_sent.fetch_add(n as u64, Ordering::Relaxed);
        }
    }
    stats
        .status
        .store(StreamStatus::SilenceSleep as u32, Ordering::Relaxed);
}

#[allow(clippy::too_many_arguments)]
fn send_audio_chunks(
    sink: &mut PacketSink,
    samples: &[i16],
    pkt_buf: &mut [u8; MAX_UDP_PACKET_SIZE],
    config: &StreamConfig,
    channels: usize,
    sample_rate: u32,
    seq: &mut u32,
    stats: &SharedStats,
) -> u64 {
    let max_samples_per_pkt = match config.codec {
        Codec::PcmI16Le => {
            let raw = MAX_PAYLOAD_SIZE / 2;
            raw - (raw % channels)
        }
        Codec::ImaAdpcm => {
            let usable = MAX_PAYLOAD_SIZE.saturating_sub(channels * 4);
            let raw = channels + usable * 2;
            raw - (raw % channels)
        }
    };

    let mut total_bytes = 0u64;
    for chunk in samples.chunks(max_samples_per_pkt) {
        let hdr = PacketHeader {
            packet_type: PacketType::Data,
            codec: config.codec,
            channels: channels as u8,
            power_mode: config.power_mode,
            sample_rate,
            seq: *seq,
        };
        *seq = seq.wrapping_add(1);

        if hdr.encode(pkt_buf).is_none() {
            continue;
        }

        let payload_len = match config.codec {
            Codec::PcmI16Le => audio_proto::encode_pcm_i16(chunk, &mut pkt_buf[HEADER_SIZE..]),
            Codec::ImaAdpcm => adpcm::encode_block(chunk, channels, &mut pkt_buf[HEADER_SIZE..]),
        };

        let pkt_len = HEADER_SIZE + payload_len;
        if sink.send_packet(&pkt_buf[..pkt_len]) {
            total_bytes += pkt_len as u64;
            stats.packets_sent.fetch_add(1, Ordering::Relaxed);
            stats.bytes_sent.fetch_add(pkt_len as u64, Ordering::Relaxed);
        }
    }
    total_bytes
}
