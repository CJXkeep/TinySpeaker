//! Independent full-duplex Android -> PC Microphone capture & uplink (`crates/android-core/src/mic.rs`).
//!
//! Completely isolated from the Speaker receiver (zero shared locks, independent Oboe Input
//! stream, independent lock-free SPSC ring buffer, independent UDP/USB-TCP socket on port 45680).

use audio_proto::adpcm;
use audio_proto::dtx::{DtxAction, SilenceDetector};
use audio_proto::ring::SpscRingBuffer;
use audio_proto::{
    Codec, DEFAULT_MIC_PORT, HEADER_SIZE, MAX_UDP_PACKET_SIZE, PacketHeader, PacketType, PowerMode,
};
use oboe::{
    AudioInputCallback, AudioInputStreamSafe, AudioStream, AudioStreamAsync, AudioStreamBuilder,
    DataCallbackResult, Input, InputPreset, Mono, PerformanceMode, SharingMode,
};
use std::io::Write;
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub const MIC_STATE_STOPPED: u32 = 0;
pub const MIC_STATE_VAD_SLEEP: u32 = 1;
pub const MIC_STATE_SENDING: u32 = 2;

/// Last observed PC IPv4 address from incoming Speaker/Discover/Ping packets (zero manual IP typing!).
static LAST_PC_IP: OnceLock<Mutex<String>> = OnceLock::new();

pub fn remember_pc_ip(ip: std::net::IpAddr) {
    if let std::net::IpAddr::V4(v4) = ip {
        if !v4.is_loopback() && !v4.is_unspecified() {
            let lock = LAST_PC_IP.get_or_init(|| Mutex::new(String::new()));
            if let Ok(mut g) = lock.lock() {
                *g = v4.to_string();
            }
        }
    }
}

pub fn get_last_pc_ip() -> String {
    LAST_PC_IP
        .get()
        .and_then(|l| l.lock().ok().map(|g| g.clone()))
        .unwrap_or_default()
}

struct OboeMicCallback {
    ring: Arc<SpscRingBuffer>,
}

impl AudioInputCallback for OboeMicCallback {
    type FrameType = (i16, Mono);

    fn on_audio_ready(
        &mut self,
        _stream: &mut dyn AudioInputStreamSafe,
        frames: &[i16],
    ) -> DataCallbackResult {
        self.ring.push_slice(frames);
        DataCallbackResult::Continue
    }
}

enum MicUplink {
    UsbTcp(TcpStream),
    WifiUdp(UdpSocket),
}

impl MicUplink {
    /// Prefer USB `adb reverse` (`127.0.0.1:<port>`) if connected (0% Wi-Fi power);
    /// otherwise fall back seamlessly to Wi-Fi UDP to the PC's IP.
    fn connect(pc_ip: &str, port: u16) -> Option<Self> {
        let usb_addr = SocketAddr::from(([127, 0, 0, 1], port));
        if let Ok(s) = TcpStream::connect_timeout(&usb_addr, Duration::from_millis(180)) {
            let _ = s.set_nodelay(true);
            let _ = s.set_write_timeout(Some(Duration::from_millis(300)));
            return Some(Self::UsbTcp(s));
        }

        let ip = pc_ip.trim();
        if !ip.is_empty() && ip != "127.0.0.1" {
            if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
                if sock.connect((ip, port)).is_ok() {
                    return Some(Self::WifiUdp(sock));
                }
            }
        }
        None
    }

    fn send(&mut self, pkt: &[u8]) -> bool {
        match self {
            Self::UsbTcp(s) => {
                let len = (pkt.len() as u16).to_le_bytes();
                s.write_all(&len).is_ok() && s.write_all(pkt).is_ok()
            }
            Self::WifiUdp(sock) => sock.send(pkt).is_ok(),
        }
    }
}

struct MicRuntime {
    running: Arc<AtomicBool>,
    state: Arc<AtomicU32>,
    packets_tx: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
}

static MIC_RUNTIME: OnceLock<Mutex<Option<MicRuntime>>> = OnceLock::new();

fn mic_lock() -> &'static Mutex<Option<MicRuntime>> {
    MIC_RUNTIME.get_or_init(|| Mutex::new(None))
}

fn open_mic_stream(
    sample_rate: u32,
    use_voice_comm_aec: bool,
    ring: Arc<SpscRingBuffer>,
) -> Result<AudioStreamAsync<Input, OboeMicCallback>, oboe::Error> {
    let preset = if use_voice_comm_aec {
        InputPreset::VoiceCommunication
    } else {
        InputPreset::Generic
    };

    AudioStreamBuilder::default()
        .set_direction::<Input>()
        .set_sharing_mode(SharingMode::Shared)
        .set_performance_mode(PerformanceMode::LowLatency)
        .set_input_preset(preset)
        .set_sample_rate(sample_rate as i32)
        .set_mono()
        .set_i16()
        .set_callback(OboeMicCallback { ring })
        .open_stream()
}

fn mic_tx_loop(
    explicit_pc_ip: String,
    port: u16,
    enable_vad: bool,
    use_voice_comm_aec: bool,
    running: Arc<AtomicBool>,
    state: Arc<AtomicU32>,
    packets_tx: Arc<AtomicU64>,
) {
    let sample_rate = 48_000u32;
    let ring = Arc::new(SpscRingBuffer::with_capacity(16_384));

    let Ok(mut stream) = open_mic_stream(sample_rate, use_voice_comm_aec, Arc::clone(&ring)) else {
        state.store(MIC_STATE_STOPPED, Ordering::Relaxed);
        running.store(false, Ordering::Release);
        return;
    };
    if stream.request_start().is_err() {
        let _ = stream.stop();
        state.store(MIC_STATE_STOPPED, Ordering::Relaxed);
        running.store(false, Ordering::Release);
        return;
    }

    // 20ms mono @ 48 kHz = 960 samples -> ADPCM encodes to 484 bytes (1 tiny packet!)
    const CHUNK_SAMPLES: usize = 960;
    let mut pcm_chunk = [0i16; CHUNK_SAMPLES];
    let mut pkt_buf = [0u8; MAX_UDP_PACKET_SIZE];
    let mut seq: u32 = 0;

    let mut vad = SilenceDetector::new(sample_rate, 1500, 120);
    if !enable_vad {
        vad.reset_active();
    }

    let mut uplink: Option<MicUplink> = None;
    state.store(MIC_STATE_VAD_SLEEP, Ordering::Relaxed);

    while running.load(Ordering::Acquire) {
        if ring.len() < CHUNK_SAMPLES {
            thread::sleep(Duration::from_millis(8));
            continue;
        }
        let read = ring.pop_slice(&mut pcm_chunk);
        if read < CHUNK_SAMPLES {
            continue;
        }

        // Lazily establish/re-establish USB TCP or Wi-Fi UDP uplink
        if uplink.is_none() {
            let target_ip = if !explicit_pc_ip.trim().is_empty() {
                explicit_pc_ip.clone()
            } else {
                get_last_pc_ip()
            };
            uplink = MicUplink::connect(&target_ip, port);
        }

        let action = if enable_vad {
            vad.process(&pcm_chunk, 1)
        } else {
            DtxAction::SendAudio
        };

        match action {
            DtxAction::SendAudio => {
                state.store(MIC_STATE_SENDING, Ordering::Relaxed);
                let hdr = PacketHeader {
                    packet_type: PacketType::Data,
                    codec: Codec::ImaAdpcm,
                    channels: 1,
                    power_mode: PowerMode::LowLatency,
                    sample_rate,
                    seq,
                };
                seq = seq.wrapping_add(1);
                if hdr.encode(&mut pkt_buf).is_some() {
                    let payload_len = adpcm::encode_block(&pcm_chunk, 1, &mut pkt_buf[HEADER_SIZE..]);
                    let total = HEADER_SIZE + payload_len;
                    if let Some(link) = uplink.as_mut() {
                        if link.send(&pkt_buf[..total]) {
                            packets_tx.fetch_add(1, Ordering::Relaxed);
                        } else {
                            uplink = None;
                        }
                    }
                }
            }
            DtxAction::EmitPause => {
                state.store(MIC_STATE_VAD_SLEEP, Ordering::Relaxed);
                let hdr = PacketHeader {
                    packet_type: PacketType::Pause,
                    codec: Codec::ImaAdpcm,
                    channels: 1,
                    power_mode: PowerMode::LowLatency,
                    sample_rate,
                    seq,
                };
                seq = seq.wrapping_add(1);
                if let Some(n) = hdr.encode(&mut pkt_buf) {
                    if let Some(link) = uplink.as_mut() {
                        if !link.send(&pkt_buf[..n]) {
                            uplink = None;
                        }
                    }
                }
            }
            DtxAction::Silent => {
                state.store(MIC_STATE_VAD_SLEEP, Ordering::Relaxed);
            }
        }
    }

    let _ = stream.stop();
    state.store(MIC_STATE_STOPPED, Ordering::Relaxed);
}

pub fn start_mic(
    pc_ip: String,
    port: u16,
    enable_vad: bool,
    use_voice_comm_aec: bool,
) -> bool {
    let mut guard = mic_lock().lock().unwrap();
    if let Some(mut old) = guard.take() {
        old.running.store(false, Ordering::Release);
        if let Some(h) = old.worker.take() {
            let _ = h.join();
        }
    }

    let running = Arc::new(AtomicBool::new(true));
    let state = Arc::new(AtomicU32::new(MIC_STATE_VAD_SLEEP));
    let packets_tx = Arc::new(AtomicU64::new(0));
    let bind_port = if port < 1024 { DEFAULT_MIC_PORT } else { port };

    let r = Arc::clone(&running);
    let s = Arc::clone(&state);
    let p = Arc::clone(&packets_tx);

    match thread::Builder::new()
        .name("tinyspeaker-mic-tx".to_string())
        .spawn(move || mic_tx_loop(pc_ip, bind_port, enable_vad, use_voice_comm_aec, r, s, p))
    {
        Ok(h) => {
            *guard = Some(MicRuntime {
                running,
                state,
                packets_tx,
                worker: Some(h),
            });
            true
        }
        Err(_) => false,
    }
}

pub fn stop_mic() {
    if let Ok(mut guard) = mic_lock().lock() {
        if let Some(mut old) = guard.take() {
            old.running.store(false, Ordering::Release);
            if let Some(h) = old.worker.take() {
                let _ = h.join();
            }
        }
    }
}

pub fn mic_state() -> u32 {
    mic_lock()
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|rt| rt.state.load(Ordering::Relaxed)))
        .unwrap_or(MIC_STATE_STOPPED)
}

pub fn mic_packets_sent() -> u64 {
    mic_lock()
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|rt| rt.packets_tx.load(Ordering::Relaxed)))
        .unwrap_or(0)
}
