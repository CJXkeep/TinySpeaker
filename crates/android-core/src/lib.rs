//! Ultra-low-power Android Native audio receiver (`libaudio_sock.so`).
//!
//! Features:
//! - Simultaneous Wi-Fi UDP (`0.0.0.0:<port>`) + USB ADB TCP (`127.0.0.1:<port>`) reception
//! - Passive LAN discovery & on-demand RTT/loss ping responder (`0.0.0.0:45679`)
//! - Lock-free SPSC jitter buffer with automatic clock-drift clamping
//! - Lightweight anti-pop PLC (1.3ms fade-out on underrun, 1ms fade-in on recovery)
//! - Google Oboe (AAudio) real-time playback with hardware pause+flush on silence
//! - Automatic recovery on audio route changes (Bluetooth/headset plug/unplug)

mod mic;

use audio_proto::adpcm;
use audio_proto::ring::SpscRingBuffer;
use audio_proto::{
    Codec, DISCOVER_REQ, DISCOVER_RESP_PREFIX, DISCOVERY_PORT, HEADER_SIZE, MAX_UDP_PACKET_SIZE,
    PING_PREFIX, PONG_PREFIX, PacketHeader, PacketType, PowerMode,
};
use jni::JNIEnv;
use jni::objects::{JClass, JString};
use jni::sys::{JNI_FALSE, JNI_TRUE, jboolean, jint, jlong};
use oboe::{
    AudioOutputCallback, AudioOutputStream, AudioOutputStreamSafe, AudioStream, AudioStreamAsync,
    AudioStreamBuilder, AudioStreamSafe, DataCallbackResult, Output, PerformanceMode, SharingMode,
    Stereo, StreamState, Usage,
};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const STATE_STOPPED: u32 = 0;
const STATE_PLAYING: u32 = 1;
const STATE_SLEEPING: u32 = 2;

const TRANSPORT_NONE: u32 = 0;
const TRANSPORT_WIFI: u32 = 1;
const TRANSPORT_USB: u32 = 2;

const FADE_IN_FRAMES: usize = 48; // ~1.0 ms @ 48 kHz
const PLC_DECAY_FRAMES: usize = 64; // ~1.3 ms @ 48 kHz

struct OboeCallback {
    ring: Arc<SpscRingBuffer>,
    muted: Arc<AtomicBool>,
    last_l: i16,
    last_r: i16,
    fade_in_pos: usize,
    was_underrun: bool,
}

impl OboeCallback {
    fn new(ring: Arc<SpscRingBuffer>, muted: Arc<AtomicBool>) -> Self {
        Self {
            ring,
            muted,
            last_l: 0,
            last_r: 0,
            fade_in_pos: 0,
            was_underrun: true,
        }
    }
}

impl AudioOutputCallback for OboeCallback {
    type FrameType = (i16, Stereo);

    fn on_audio_ready(
        &mut self,
        _stream: &mut dyn AudioOutputStreamSafe,
        frames: &mut [(i16, i16)],
    ) -> DataCallbackResult {
        let total_frames = frames.len();
        let sample_count = total_frames * 2;
        let flat = unsafe {
            std::slice::from_raw_parts_mut(frames.as_mut_ptr() as *mut i16, sample_count)
        };
        let read_samples = self.ring.pop_slice(flat);
        let read_frames = read_samples / 2;

        if self.muted.load(Ordering::Relaxed) {
            flat.fill(0);
            self.last_l = 0;
            self.last_r = 0;
            self.was_underrun = true;
            self.fade_in_pos = 0;
            return DataCallbackResult::Continue;
        }

        // Apply gentle 1ms fade-in after silence or underrun to prevent click/pop artifacts.
        if read_frames > 0 && (self.was_underrun || self.fade_in_pos < FADE_IN_FRAMES) {
            if self.was_underrun {
                self.fade_in_pos = 0;
                self.was_underrun = false;
            }
            for f in 0..read_frames {
                if self.fade_in_pos >= FADE_IN_FRAMES {
                    break;
                }
                let gain = (self.fade_in_pos as i32) * 1024 / (FADE_IN_FRAMES as i32);
                flat[f * 2] = ((flat[f * 2] as i32 * gain) >> 10) as i16;
                flat[f * 2 + 1] = ((flat[f * 2 + 1] as i32 * gain) >> 10) as i16;
                self.fade_in_pos += 1;
            }
        }

        if read_frames > 0 {
            self.last_l = flat[(read_frames - 1) * 2];
            self.last_r = flat[(read_frames - 1) * 2 + 1];
        }

        // Smoothly decay remaining underrun samples to 0 over ~1.3ms (lightweight PLC).
        if read_frames < total_frames {
            let missing = total_frames - read_frames;
            let decay_len = missing.min(PLC_DECAY_FRAMES);
            for i in 0..decay_len {
                let scale = ((decay_len - 1 - i) as i32 * 1024) / (decay_len as i32);
                let base = (read_frames + i) * 2;
                flat[base] = ((self.last_l as i32 * scale) >> 10) as i16;
                flat[base + 1] = ((self.last_r as i32 * scale) >> 10) as i16;
            }
            let zero_start = (read_frames + decay_len) * 2;
            if zero_start < sample_count {
                flat[zero_start..].fill(0);
            }
            self.last_l = 0;
            self.last_r = 0;
            self.was_underrun = true;
            self.fade_in_pos = 0;
        }

        DataCallbackResult::Continue
    }
}

fn open_oboe_stream(
    sample_rate: u32,
    power_mode: PowerMode,
    ring: Arc<SpscRingBuffer>,
    muted: Arc<AtomicBool>,
) -> Result<AudioStreamAsync<Output, OboeCallback>, oboe::Error> {
    let perf = match power_mode {
        PowerMode::PowerSaving => PerformanceMode::PowerSaving,
        PowerMode::Balanced => PerformanceMode::None,
        PowerMode::LowLatency => PerformanceMode::LowLatency,
    };

    let res = AudioStreamBuilder::default()
        .set_direction::<Output>()
        .set_sharing_mode(SharingMode::Shared)
        .set_performance_mode(perf)
        .set_usage(Usage::Media)
        .set_sample_rate(sample_rate as i32)
        .set_stereo()
        .set_i16()
        .set_callback(OboeCallback::new(Arc::clone(&ring), Arc::clone(&muted)))
        .open_stream();

    // If a device rejects >48kHz in PowerSaving mode, retry with PerformanceMode::None cleanly.
    if res.is_err() && sample_rate > 48_000 {
        return AudioStreamBuilder::default()
            .set_direction::<Output>()
            .set_sharing_mode(SharingMode::Shared)
            .set_performance_mode(PerformanceMode::None)
            .set_usage(Usage::Media)
            .set_sample_rate(sample_rate as i32)
            .set_stereo()
            .set_i16()
            .set_callback(OboeCallback::new(ring, muted))
            .open_stream();
    }
    res
}

struct AudioPipeline {
    ring: Arc<SpscRingBuffer>,
    muted: Arc<AtomicBool>,
    stream: Option<AudioStreamAsync<Output, OboeCallback>>,
    current_rate: u32,
    current_mode: PowerMode,
    stream_playing: bool,
    last_packet_at: Instant,
    last_seq: Option<u32>,
    decode_buf: [i16; 4096],
    state: Arc<AtomicU32>,
    packets_rx: Arc<AtomicU64>,
    packets_lost: Arc<AtomicU64>,
    active_transport: Arc<AtomicU32>,
}

impl AudioPipeline {
    fn new(
        initial_mode: PowerMode,
        muted: Arc<AtomicBool>,
        state: Arc<AtomicU32>,
        packets_rx: Arc<AtomicU64>,
        packets_lost: Arc<AtomicU64>,
        active_transport: Arc<AtomicU32>,
    ) -> Self {
        // 65536 i16 samples = 128 KB (~340ms stereo @ 48kHz, ~170ms stereo @ 96kHz)
        let ring = Arc::new(SpscRingBuffer::with_capacity(65_536));
        let stream =
            open_oboe_stream(48_000, initial_mode, Arc::clone(&ring), Arc::clone(&muted)).ok();
        state.store(STATE_SLEEPING, Ordering::Relaxed);
        Self {
            ring,
            muted,
            stream,
            current_rate: 48_000,
            current_mode: initial_mode,
            stream_playing: false,
            last_packet_at: Instant::now(),
            last_seq: None,
            decode_buf: [0i16; 4096],
            state,
            packets_rx,
            packets_lost,
            active_transport,
        }
    }

    fn pause_hardware(&mut self) {
        if self.stream_playing {
            if let Some(s) = self.stream.as_mut() {
                let _ = s.request_pause();
                let _ = s.request_flush();
            }
            self.ring.clear();
            self.stream_playing = false;
        }
        self.last_seq = None;
        self.state.store(STATE_SLEEPING, Ordering::Relaxed);
    }

    fn check_idle_timeout(&mut self) {
        if self.stream_playing && self.last_packet_at.elapsed() >= Duration::from_millis(2500) {
            self.pause_hardware();
        }
    }

    fn ensure_healthy_stream(&mut self, sample_rate: u32, power_mode: PowerMode) {
        let disconnected = match self.stream.as_ref() {
            None => true,
            Some(s) => matches!(
                s.get_state(),
                StreamState::Disconnected | StreamState::Closed | StreamState::Closing
            ),
        };

        if disconnected || sample_rate != self.current_rate || power_mode != self.current_mode {
            if let Some(mut old) = self.stream.take() {
                let _ = old.stop();
            }
            self.ring.clear();
            self.stream_playing = false;
            self.current_rate = sample_rate;
            self.current_mode = power_mode;
            self.stream = open_oboe_stream(
                sample_rate,
                power_mode,
                Arc::clone(&self.ring),
                Arc::clone(&self.muted),
            )
            .ok();
        }
    }

    fn feed_packet(&mut self, pkt: &[u8], transport_tag: u32) {
        if pkt.len() < HEADER_SIZE {
            return;
        }
        let Some(hdr) = PacketHeader::decode(pkt) else {
            return;
        };

        self.last_packet_at = Instant::now();
        self.packets_rx.fetch_add(1, Ordering::Relaxed);
        self.active_transport
            .store(transport_tag, Ordering::Relaxed);

        // Track genuine sequence gaps for on-demand packet loss telemetry.
        if let Some(prev) = self.last_seq {
            let diff = hdr.seq.wrapping_sub(prev);
            if diff > 1 && diff < 256 {
                self.packets_lost
                    .fetch_add((diff - 1) as u64, Ordering::Relaxed);
            }
        }
        self.last_seq = Some(hdr.seq);

        match hdr.packet_type {
            PacketType::Pause => {
                self.pause_hardware();
            }
            PacketType::Heartbeat => {}
            PacketType::Data => {
                self.ensure_healthy_stream(hdr.sample_rate, hdr.power_mode);

                let payload = &pkt[HEADER_SIZE..];
                let channels = hdr.channels as usize;
                let decoded_samples = match hdr.codec {
                    Codec::PcmI16Le => audio_proto::decode_pcm_i16(payload, &mut self.decode_buf),
                    Codec::ImaAdpcm => adpcm::decode_block(payload, channels, &mut self.decode_buf),
                };

                if decoded_samples > 0 {
                    if channels == 1 {
                        let frames = decoded_samples.min(self.decode_buf.len() / 2);
                        for i in (0..frames).rev() {
                            let s = self.decode_buf[i];
                            self.decode_buf[i * 2] = s;
                            self.decode_buf[i * 2 + 1] = s;
                        }
                        self.ring.push_slice(&self.decode_buf[..frames * 2]);
                    } else {
                        self.ring.push_slice(&self.decode_buf[..decoded_samples]);
                    }
                }

                let target_samples = ((self.current_rate as usize
                    * self.current_mode.target_buffer_ms() as usize)
                    / 1000)
                    * 2;
                let max_samples = (target_samples * 5) / 2;

                let buffered = self.ring.len();
                if buffered > max_samples {
                    let drop_n = (buffered - target_samples) & !1;
                    self.ring.discard_oldest(drop_n);
                }

                if !self.stream_playing && self.ring.len() >= target_samples {
                    if let Some(s) = self.stream.as_mut() {
                        if s.request_start().is_ok() {
                            self.stream_playing = true;
                            self.state.store(STATE_PLAYING, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
    }

    fn shutdown(&mut self) {
        if let Some(mut s) = self.stream.take() {
            let _ = s.stop();
        }
        self.ring.clear();
        self.stream_playing = false;
        self.state.store(STATE_STOPPED, Ordering::Relaxed);
        self.active_transport
            .store(TRANSPORT_NONE, Ordering::Relaxed);
    }
}

struct ReceiverRuntime {
    running: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    state: Arc<AtomicU32>,
    packets_rx: Arc<AtomicU64>,
    active_transport: Arc<AtomicU32>,
    max_sample_rate: Arc<AtomicU32>,
    output_label: Arc<Mutex<String>>,
    workers: Vec<JoinHandle<()>>,
}

static RUNTIME: OnceLock<Mutex<Option<ReceiverRuntime>>> = OnceLock::new();

fn runtime_lock() -> &'static Mutex<Option<ReceiverRuntime>> {
    RUNTIME.get_or_init(|| Mutex::new(None))
}

fn udp_worker_loop(port: u16, running: Arc<AtomicBool>, pipeline: Arc<Mutex<AudioPipeline>>) {
    let Ok(socket) = UdpSocket::bind(("0.0.0.0", port)) else {
        return;
    };
    let _ = socket.set_read_timeout(Some(Duration::from_millis(250)));
    let mut rx_buf = [0u8; MAX_UDP_PACKET_SIZE];

    while running.load(Ordering::Acquire) {
        match socket.recv_from(&mut rx_buf) {
            Ok((n, src)) if n >= HEADER_SIZE => {
                mic::remember_pc_ip(src.ip());
                if let Ok(mut p) = pipeline.lock() {
                    p.feed_packet(&rx_buf[..n], TRANSPORT_WIFI);
                }
            }
            Ok(_) => {}
            Err(_) => {
                if let Ok(mut p) = pipeline.lock() {
                    p.check_idle_timeout();
                }
            }
        }
    }
}

fn usb_tcp_worker_loop(port: u16, running: Arc<AtomicBool>, pipeline: Arc<Mutex<AudioPipeline>>) {
    let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) else {
        return;
    };
    let _ = listener.set_nonblocking(true);

    while running.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                handle_usb_tcp_client(stream, &running, &pipeline);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(80));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(150));
            }
        }
    }
}

fn handle_usb_tcp_client(
    mut stream: TcpStream,
    running: &AtomicBool,
    pipeline: &Arc<Mutex<AudioPipeline>>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));

    let mut len_buf = [0u8; 2];
    let mut pkt_buf = [0u8; MAX_UDP_PACKET_SIZE];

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
                if let Ok(mut p) = pipeline.lock() {
                    p.feed_packet(&pkt_buf[..pkt_len], TRANSPORT_USB);
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::TimedOut
                    || e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                if let Ok(mut p) = pipeline.lock() {
                    p.check_idle_timeout();
                }
            }
            Err(_) => break,
        }
    }

    if let Ok(mut p) = pipeline.lock() {
        p.pause_hardware();
    }
}

/// Passive LAN discovery + on-demand RTT/loss/capability ping responder (UDP 45679 + USB TCP 45679).
/// Sleeps completely idle until PC sends a probe; zero periodic wakeup.
fn discovery_worker_loop(
    port: u16,
    model: String,
    running: Arc<AtomicBool>,
    packets_rx: Arc<AtomicU64>,
    packets_lost: Arc<AtomicU64>,
    max_sample_rate: Arc<AtomicU32>,
    output_label: Arc<Mutex<String>>,
) {
    let udp_sock = UdpSocket::bind(("0.0.0.0", DISCOVERY_PORT)).ok();
    if let Some(ref s) = udp_sock {
        let _ = s.set_read_timeout(Some(Duration::from_millis(250)));
    }
    // Also listen on loopback TCP 45679 so USB ADB mode (`adb forward tcp:45679 tcp:45679`)
    // can query real hardware capabilities & packet loss even when Wi-Fi is turned off!
    let tcp_listener = TcpListener::bind(("127.0.0.1", DISCOVERY_PORT)).ok();
    if let Some(ref l) = tcp_listener {
        let _ = l.set_nonblocking(true);
    }

    let mut buf = [0u8; 96];

    while running.load(Ordering::Acquire) {
        if let Some(ref s) = udp_sock {
            if let Ok((n, src)) = s.recv_from(&mut buf) {
                mic::remember_pc_ip(src.ip());
                let msg = &buf[..n];
                let max_sr = max_sample_rate.load(Ordering::Relaxed);
                let label = output_label
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_else(|_| "内置扬声器".to_string());
                if msg.len() >= DISCOVER_REQ.len() && &msg[..DISCOVER_REQ.len()] == DISCOVER_REQ {
                    let reply = format!("{DISCOVER_RESP_PREFIX}{port}|{model}|{max_sr}|{label}");
                    let _ = s.send_to(reply.as_bytes(), src);
                } else if let Ok(text) = std::str::from_utf8(msg) {
                    if let Some(nonce) = text.strip_prefix(PING_PREFIX) {
                        let rx = packets_rx.load(Ordering::Relaxed);
                        let lost = packets_lost.load(Ordering::Relaxed);
                        let pong =
                            format!("{PONG_PREFIX}{}|{rx}|{lost}|{max_sr}|{label}", nonce.trim());
                        let _ = s.send_to(pong.as_bytes(), src);
                    }
                }
            }
        } else {
            thread::sleep(Duration::from_millis(200));
        }

        if let Some(ref l) = tcp_listener {
            if let Ok((mut stream, _)) = l.accept() {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let mut tbuf = [0u8; 96];
                if let Ok(n) = stream.read(&mut tbuf) {
                    if let Ok(text) = std::str::from_utf8(&tbuf[..n]) {
                        if let Some(nonce) = text.trim().strip_prefix(PING_PREFIX) {
                            let rx = packets_rx.load(Ordering::Relaxed);
                            let lost = packets_lost.load(Ordering::Relaxed);
                            let max_sr = max_sample_rate.load(Ordering::Relaxed);
                            let label = output_label
                                .lock()
                                .map(|g| g.clone())
                                .unwrap_or_else(|_| "内置扬声器".to_string());
                            let pong = format!(
                                "{PONG_PREFIX}{}|{rx}|{lost}|{max_sr}|{label}\n",
                                nonce.trim()
                            );
                            let _ = stream.write_all(pong.as_bytes());
                        }
                    }
                }
            }
        }
    }
}

fn stop_existing(guard: &mut Option<ReceiverRuntime>) {
    if let Some(mut old) = guard.take() {
        old.running.store(false, Ordering::Release);
        for h in old.workers.drain(..) {
            let _ = h.join();
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_audiosock_app_NativeAudioEngine_nativeStart(
    mut env: JNIEnv,
    _class: JClass,
    port: jint,
    power_mode: jint,
    device_model: JString,
) -> jboolean {
    let model = env
        .get_string(&device_model)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "Android".to_string());

    let mut guard = runtime_lock().lock().unwrap();
    stop_existing(&mut guard);

    let running = Arc::new(AtomicBool::new(true));
    let muted = Arc::new(AtomicBool::new(false));
    let state = Arc::new(AtomicU32::new(STATE_SLEEPING));
    let packets_rx = Arc::new(AtomicU64::new(0));
    let packets_lost = Arc::new(AtomicU64::new(0));
    let active_transport = Arc::new(AtomicU32::new(TRANSPORT_NONE));
    let max_sample_rate = Arc::new(AtomicU32::new(48_000));
    let output_label = Arc::new(Mutex::new("内置扬声器".to_string()));

    let mode = PowerMode::from_u8(power_mode as u8);
    let bind_port = (port as u16).max(1024);

    let pipeline = Arc::new(Mutex::new(AudioPipeline::new(
        mode,
        Arc::clone(&muted),
        Arc::clone(&state),
        Arc::clone(&packets_rx),
        Arc::clone(&packets_lost),
        Arc::clone(&active_transport),
    )));

    let mut workers = Vec::with_capacity(3);

    {
        let r = Arc::clone(&running);
        let p = Arc::clone(&pipeline);
        if let Ok(h) = thread::Builder::new()
            .name("audio-sock-udp".to_string())
            .spawn(move || {
                udp_worker_loop(bind_port, r, p.clone());
                if let Ok(mut pipe) = p.lock() {
                    pipe.shutdown();
                }
            })
        {
            workers.push(h);
        }
    }

    {
        let r = Arc::clone(&running);
        let p = Arc::clone(&pipeline);
        if let Ok(h) = thread::Builder::new()
            .name("audio-sock-usb".to_string())
            .spawn(move || usb_tcp_worker_loop(bind_port, r, p))
        {
            workers.push(h);
        }
    }

    {
        let r = Arc::clone(&running);
        let rx = Arc::clone(&packets_rx);
        let lost = Arc::clone(&packets_lost);
        let sr = Arc::clone(&max_sample_rate);
        let lbl = Arc::clone(&output_label);
        if let Ok(h) = thread::Builder::new()
            .name("audio-sock-disc".to_string())
            .spawn(move || discovery_worker_loop(bind_port, model, r, rx, lost, sr, lbl))
        {
            workers.push(h);
        }
    }

    if workers.is_empty() {
        return JNI_FALSE;
    }

    *guard = Some(ReceiverRuntime {
        running,
        muted,
        state,
        packets_rx,
        active_transport,
        max_sample_rate,
        output_label,
        workers,
    });
    JNI_TRUE
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_audiosock_app_NativeAudioEngine_nativeSetOutputCapability(
    mut env: JNIEnv,
    _class: JClass,
    max_rate: jint,
    label: JString,
) {
    let text = env
        .get_string(&label)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "内置扬声器".to_string());
    if let Ok(guard) = runtime_lock().lock() {
        if let Some(rt) = guard.as_ref() {
            rt.max_sample_rate
                .store((max_rate as u32).clamp(24_000, 192_000), Ordering::Relaxed);
            if let Ok(mut g) = rt.output_label.lock() {
                *g = text;
            }
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_audiosock_app_NativeAudioEngine_nativeSetMuted(
    _env: JNIEnv,
    _class: JClass,
    muted: jboolean,
) {
    if let Ok(guard) = runtime_lock().lock() {
        if let Some(rt) = guard.as_ref() {
            rt.muted.store(muted != 0, Ordering::Relaxed);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_audiosock_app_NativeAudioEngine_nativeStop(
    _env: JNIEnv,
    _class: JClass,
) {
    if let Ok(mut guard) = runtime_lock().lock() {
        stop_existing(&mut guard);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_audiosock_app_NativeAudioEngine_nativeGetState(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    runtime_lock()
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|rt| rt.state.load(Ordering::Relaxed) as jint))
        .unwrap_or(STATE_STOPPED as jint)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_audiosock_app_NativeAudioEngine_nativeGetTransport(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    runtime_lock()
        .lock()
        .ok()
        .and_then(|g| {
            g.as_ref()
                .map(|rt| rt.active_transport.load(Ordering::Relaxed) as jint)
        })
        .unwrap_or(TRANSPORT_NONE as jint)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_audiosock_app_NativeAudioEngine_nativeGetPacketsReceived(
    _env: JNIEnv,
    _class: JClass,
) -> jlong {
    runtime_lock()
        .lock()
        .ok()
        .and_then(|g| {
            g.as_ref()
                .map(|rt| rt.packets_rx.load(Ordering::Relaxed) as jlong)
        })
        .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_audiosock_app_NativeAudioEngine_nativeStartMic(
    mut env: JNIEnv,
    _class: JClass,
    pc_ip: JString,
    port: jint,
    enable_vad: jboolean,
    use_voice_comm_aec: jboolean,
) -> jboolean {
    let ip = env
        .get_string(&pc_ip)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if mic::start_mic(ip, port as u16, enable_vad != 0, use_voice_comm_aec != 0) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_audiosock_app_NativeAudioEngine_nativeStopMic(
    _env: JNIEnv,
    _class: JClass,
) {
    mic::stop_mic();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_audiosock_app_NativeAudioEngine_nativeGetMicState(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    mic::mic_state() as jint
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_audiosock_app_NativeAudioEngine_nativeGetMicPacketsSent(
    _env: JNIEnv,
    _class: JClass,
) -> jlong {
    mic::mic_packets_sent() as jlong
}
