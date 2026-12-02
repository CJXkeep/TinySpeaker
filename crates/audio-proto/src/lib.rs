//! Zero-dependency, zero-allocation-hot-path audio streaming protocol shared
//! between the Windows PC sender (`pc-core`) and Android receiver (`android-core`).

pub mod adpcm;
pub mod aec;
pub mod dtx;
pub mod ring;

/// 4-byte wire magic: "ASCK" (Audio-Sock).
pub const MAGIC: [u8; 4] = *b"ASCK";

/// Discovery probe magic sent by PC via LAN UDP broadcast (zero periodic radio wakeup on Android).
pub const DISCOVER_REQ: &[u8] = b"ASCK_DISCOVER_V1";

/// Discovery reply prefix sent by Android receiver:
/// `ASCK_HERE_V1|<port>|<model>[|<max_sr>|<output_label>]`
pub const DISCOVER_RESP_PREFIX: &str = "ASCK_HERE_V1|";

/// On-demand RTT/loss/capability ping prefix sent by PC ONLY while UI is open: `ASCK_PING|<nonce_us>`
pub const PING_PREFIX: &str = "ASCK_PING|";

/// Pong reply prefix from Android:
/// `ASCK_PONG|<nonce_us>|<rx_pkts>|<lost_pkts>[|<max_sr>|<output_label>]`
pub const PONG_PREFIX: &str = "ASCK_PONG|";

/// UDP port used exclusively for passive LAN device discovery.
pub const DISCOVERY_PORT: u16 = 45679;

/// Current wire protocol version (4 bits).
pub const PROTOCOL_VERSION: u8 = 1;

/// Fixed 16-byte packet header size.
pub const HEADER_SIZE: usize = 16;

/// Default audio streaming port for PC -> Android speaker (UDP & USB ADB TCP).
pub const DEFAULT_PORT: u16 = 45678;

/// Default independent uplink port for Android -> PC microphone (UDP & USB ADB reverse TCP).
pub const DEFAULT_MIC_PORT: u16 = 45680;

/// Maximum single packet size (keeps UDP safely below 1500B MTU and bounds TCP frame buffers).
pub const MAX_UDP_PACKET_SIZE: usize = 1440;

/// Maximum payload bytes per single packet.
pub const MAX_PAYLOAD_SIZE: usize = MAX_UDP_PACKET_SIZE - HEADER_SIZE;

/// Transport mode between PC and Android.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TransportMode {
    /// LAN Wi-Fi UDP: zero ACK overhead, best wireless battery efficiency.
    WifiUdp = 0,
    /// Wired USB via `adb forward tcp:<port> tcp:<port>`: zero Wi-Fi power, zero packet loss.
    UsbTcp = 1,
}

impl TransportMode {
    #[inline]
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::UsbTcp,
            _ => Self::WifiUdp,
        }
    }
}

/// Packet types encoded in the low 4 bits of `version_flags`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketType {
    /// Audio payload frame.
    Data = 1,
    /// Silence sleep notification: receiver should pause audio hardware immediately.
    Pause = 2,
    /// Keepalive / latency probe.
    Heartbeat = 3,
}

impl PacketType {
    #[inline]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Data),
            2 => Some(Self::Pause),
            3 => Some(Self::Heartbeat),
            _ => None,
        }
    }
}

/// Wire audio codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Codec {
    /// Uncompressed signed 16-bit little-endian interleaved PCM (0% decode CPU on Android).
    PcmI16Le = 0,
    /// Per-packet IMA-ADPCM (4:1 bandwidth reduction, negligible integer CPU overhead,
    /// packet-loss independent because predictor state is carried in each packet).
    ImaAdpcm = 1,
}

impl Codec {
    #[inline]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::PcmI16Le),
            1 => Some(Self::ImaAdpcm),
            _ => None,
        }
    }
}

/// Power / latency preset shared across PC and Android.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PowerMode {
    /// Maximum battery efficiency (music / casual listening):
    /// 40ms packetization + Android PowerSaving audio stream + larger jitter buffer.
    PowerSaving = 0,
    /// Balanced latency & battery (videos / everyday use):
    /// 20ms packetization + Normal audio stream.
    Balanced = 1,
    /// Minimum latency (gaming / lip-sync critical):
    /// 10ms packetization + Android LowLatency audio stream.
    LowLatency = 2,
}

impl PowerMode {
    #[inline]
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Balanced,
            2 => Self::LowLatency,
            _ => Self::PowerSaving,
        }
    }

    /// Target audio duration per flush cycle in milliseconds.
    #[inline]
    pub const fn packet_duration_ms(self) -> u32 {
        match self {
            Self::PowerSaving => 40,
            Self::Balanced => 20,
            Self::LowLatency => 10,
        }
    }

    /// Recommended receiver jitter buffer target in milliseconds.
    #[inline]
    pub const fn target_buffer_ms(self) -> u32 {
        match self {
            Self::PowerSaving => 80,
            Self::Balanced => 40,
            Self::LowLatency => 20,
        }
    }
}

/// Compact 16-byte packet header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketHeader {
    pub packet_type: PacketType,
    pub codec: Codec,
    pub channels: u8,
    pub power_mode: PowerMode,
    pub sample_rate: u32,
    pub seq: u32,
}

impl PacketHeader {
    #[inline]
    pub fn encode(&self, dst: &mut [u8]) -> Option<usize> {
        if dst.len() < HEADER_SIZE {
            return None;
        }
        dst[0..4].copy_from_slice(&MAGIC);
        dst[4] = (PROTOCOL_VERSION << 4) | (self.packet_type as u8 & 0x0F);
        dst[5] = self.codec as u8;
        dst[6] = self.channels;
        dst[7] = self.power_mode as u8;
        dst[8..12].copy_from_slice(&self.sample_rate.to_le_bytes());
        dst[12..16].copy_from_slice(&self.seq.to_le_bytes());
        Some(HEADER_SIZE)
    }

    #[inline]
    pub fn decode(src: &[u8]) -> Option<Self> {
        if src.len() < HEADER_SIZE || src[0..4] != MAGIC {
            return None;
        }
        let version = src[4] >> 4;
        if version != PROTOCOL_VERSION {
            return None;
        }
        let packet_type = PacketType::from_u8(src[4] & 0x0F)?;
        let codec = Codec::from_u8(src[5])?;
        let channels = src[6];
        if channels == 0 || channels > 2 {
            return None;
        }
        let power_mode = PowerMode::from_u8(src[7]);
        let sample_rate = u32::from_le_bytes([src[8], src[9], src[10], src[11]]);
        let seq = u32::from_le_bytes([src[12], src[13], src[14], src[15]]);
        Some(Self {
            packet_type,
            codec,
            channels,
            power_mode,
            sample_rate,
            seq,
        })
    }
}

/// Parsed Android LAN discovery response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoverInfo {
    pub port: u16,
    pub model: String,
    pub max_sample_rate: u32,
    pub output_label: String,
}

/// Parsed Android on-demand telemetry pong response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PongInfo {
    pub nonce: u64,
    pub rx_packets: u64,
    pub lost_packets: u64,
    pub max_sample_rate: u32,
    pub output_label: String,
}

/// Parse an Android LAN discovery response `ASCK_HERE_V1|<port>|<model>[|<max_sr>|<output_label>]`.
pub fn parse_discover_response(data: &[u8]) -> Option<DiscoverInfo> {
    let text = core::str::from_utf8(data).ok()?;
    let rest = text.strip_prefix(DISCOVER_RESP_PREFIX)?;
    let mut parts = rest.split('|');
    let port = parts.next()?.parse::<u16>().ok()?;
    let model = parts.next()?.trim().to_string();
    let max_sample_rate = parts
        .next()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(48_000);
    let output_label = parts
        .next()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "内置扬声器".to_string());
    Some(DiscoverInfo {
        port,
        model,
        max_sample_rate,
        output_label,
    })
}

/// Parse an Android RTT/loss/capability pong `ASCK_PONG|<nonce_us>|<rx>|<lost>[|<max_sr>|<output_label>]`.
pub fn parse_pong_response(data: &[u8]) -> Option<PongInfo> {
    let text = core::str::from_utf8(data).ok()?;
    let rest = text.strip_prefix(PONG_PREFIX)?;
    let mut parts = rest.split('|');
    let nonce = parts.next()?.parse::<u64>().ok()?;
    let rx_packets = parts.next()?.parse::<u64>().ok()?;
    let lost_packets = parts.next()?.parse::<u64>().ok()?;
    let max_sample_rate = parts
        .next()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(48_000);
    let output_label = parts
        .next()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "内置扬声器".to_string());
    Some(PongInfo {
        nonce,
        rx_packets,
        lost_packets,
        max_sample_rate,
        output_label,
    })
}

/// Apply software gain (50..=200%) with smooth cubic soft-clipping to prevent harsh digital distortion.
#[inline]
pub fn apply_gain_soft_clip(sample: f32, gain: f32) -> i16 {
    let x = sample * gain;
    let limited = if x <= -1.5 {
        -1.0
    } else if x >= 1.5 {
        1.0
    } else if x.abs() > 0.75 {
        // Smooth soft-knee saturation above -2.5 dBFS
        x - (x * x * x) * (4.0 / 27.0)
    } else {
        x
    };
    (limited.clamp(-1.0, 1.0) * 32767.0) as i16
}

/// Encode interleaved `i16` PCM samples as little-endian bytes into `dst`.
#[inline]
pub fn encode_pcm_i16(samples: &[i16], dst: &mut [u8]) -> usize {
    let max_samples = samples.len().min(dst.len() / 2);
    for (i, &s) in samples[..max_samples].iter().enumerate() {
        let bytes = s.to_le_bytes();
        dst[i * 2] = bytes[0];
        dst[i * 2 + 1] = bytes[1];
    }
    max_samples * 2
}

/// Decode little-endian bytes into interleaved `i16` PCM samples in `dst`.
#[inline]
pub fn decode_pcm_i16(src: &[u8], dst: &mut [i16]) -> usize {
    let max_samples = (src.len() / 2).min(dst.len());
    for i in 0..max_samples {
        dst[i] = i16::from_le_bytes([src[i * 2], src[i * 2 + 1]]);
    }
    max_samples
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip() {
        let hdr = PacketHeader {
            packet_type: PacketType::Data,
            codec: Codec::ImaAdpcm,
            channels: 2,
            power_mode: PowerMode::PowerSaving,
            sample_rate: 48_000,
            seq: 123_456,
        };
        let mut buf = [0u8; HEADER_SIZE];
        assert_eq!(hdr.encode(&mut buf), Some(HEADER_SIZE));
        assert_eq!(PacketHeader::decode(&buf), Some(hdr));
    }

    #[test]
    fn header_rejects_bad_magic() {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0..4].copy_from_slice(b"NOPE");
        assert_eq!(PacketHeader::decode(&buf), None);
    }

    #[test]
    fn pcm_roundtrip() {
        let input = [-32768i16, -1, 0, 1, 12345, 32767];
        let mut bytes = [0u8; 12];
        assert_eq!(encode_pcm_i16(&input, &mut bytes), 12);
        let mut out = [0i16; 6];
        assert_eq!(decode_pcm_i16(&bytes, &mut out), 6);
        assert_eq!(input, out);
    }

    #[test]
    fn discover_response_parsing() {
        let raw = b"ASCK_HERE_V1|45678|OPPO PKB110|96000|USB DAC";
        let info = parse_discover_response(raw).unwrap();
        assert_eq!(info.port, 45678);
        assert_eq!(info.model, "OPPO PKB110");
        assert_eq!(info.max_sample_rate, 96_000);
        assert_eq!(info.output_label, "USB DAC");
    }

    #[test]
    fn pong_response_parsing_and_soft_clip() {
        let raw = b"ASCK_PONG|987654|1200|3|96000|Wired";
        let pong = parse_pong_response(raw).unwrap();
        assert_eq!(pong.nonce, 987654);
        assert_eq!(pong.rx_packets, 1200);
        assert_eq!(pong.lost_packets, 3);
        assert_eq!(pong.max_sample_rate, 96_000);
        assert_eq!(pong.output_label, "Wired");
        assert_eq!(apply_gain_soft_clip(0.0, 1.5), 0);
        assert_eq!(apply_gain_soft_clip(2.0, 2.0), 32767);
        assert_eq!(apply_gain_soft_clip(-2.0, 2.0), -32767);
        // 0.5 * 1.0 stays strictly linear
        assert!((apply_gain_soft_clip(0.5, 1.0) as i32 - 16383).abs() <= 1);
    }
}
