//! Minimal zero-dependency localhost IPC between the resident daemon/tray process
//! and the on-demand Slint `--ui` process.

use audio_proto::{Codec, DEFAULT_MIC_PORT, PowerMode, TransportMode};
use pc_core::mic::{MicConfig, MicReceiver, MicStatus};
use pc_core::{AudioDeviceInfo, AudioStreamer, DiscoveredPhone, StreamConfig, StreamStatus};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct DaemonSnapshot {
    pub is_streaming: bool,
    pub status: StreamStatus,
    pub sample_rate: u32,
    pub channels: u32,
    pub kbps: u32,
    pub peak: f32,
    pub target_ip: String,
    pub port: u16,
    pub power_mode: PowerMode,
    pub codec: Codec,
    pub transport: TransportMode,
    pub gain_percent: u16,
    pub target_sample_rate: u32,
    pub target_channels: u8,
    pub usb_prefer: bool,
    pub auto_stream: bool,
    pub silence_sleep: bool,
    pub device_id: Option<String>,
    pub last_error: String,
}

#[derive(Debug, Clone)]
pub struct MicSnapshot {
    pub is_running: bool,
    pub status: MicStatus,
    pub kbps: u32,
    pub peak: f32,
    pub port: u16,
    pub gain_percent: u16,
    pub echo_suppress: bool,
    pub device_id: Option<String>,
    pub last_error: String,
    pub test_state: u8,
}

pub struct DaemonState {
    pub streamer: AudioStreamer,
    pub config: StreamConfig,
    pub mic: MicReceiver,
    pub mic_config: MicConfig,
    pub devices: Vec<AudioDeviceInfo>,
    pub quit_requested: bool,
}

impl DaemonState {
    pub fn new() -> Self {
        let devices = pc_core::list_output_devices();
        let config = StreamConfig::load_persisted();
        let mut mic_config = MicConfig::default();
        if let Some(virt) = pc_core::find_preferred_virtual_mic_render_device() {
            mic_config.render_device_id = Some(virt.id);
        }
        Self {
            streamer: AudioStreamer::new(),
            config,
            mic: MicReceiver::new(),
            mic_config,
            devices,
            quit_requested: false,
        }
    }
}

pub fn spawn_ipc_server(
    state: Arc<Mutex<DaemonState>>,
    on_open_ui: Box<dyn Fn(u16) + Send + Sync>,
    on_quit: Box<dyn Fn() + Send + Sync>,
) -> std::io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let on_open_ui = Arc::new(on_open_ui);
    let on_quit = Arc::new(on_quit);

    if let Some(port_file) = pc_core::daemon_port_file() {
        if let Some(parent) = port_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(port_file, port.to_string());
    }

    thread::Builder::new()
        .name("audio-sock-ipc".to_string())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = handle_connection(stream, port, &state, &on_open_ui, &on_quit);
            }
        })?;

    Ok(port)
}

fn handle_connection(
    mut stream: TcpStream,
    ipc_port: u16,
    state: &Arc<Mutex<DaemonState>>,
    on_open_ui: &Arc<Box<dyn Fn(u16) + Send + Sync>>,
    on_quit: &Arc<Box<dyn Fn() + Send + Sync>>,
) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let cmd = line.trim_end_matches(['\r', '\n']);

    let response = match cmd.split('\t').collect::<Vec<_>>().as_slice() {
        ["STATUS"] => {
            let guard = state.lock().unwrap();
            let stats = guard.streamer.stats();
            let cfg = &guard.config;
            format!(
                "OK\t{}\t{}\t{}\t{}\t{}\t{:.3}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                if guard.streamer.is_running() { 1 } else { 0 },
                stats.status as u8,
                stats.sample_rate,
                stats.channels,
                stats.kbps,
                stats.peak,
                sanitize(&cfg.target_ip),
                cfg.port,
                cfg.power_mode as u8,
                cfg.codec as u8,
                cfg.transport as u8,
                cfg.gain_percent,
                cfg.target_sample_rate,
                cfg.target_channels,
                if cfg.usb_prefer { 1 } else { 0 },
                if cfg.auto_stream { 1 } else { 0 },
                if cfg.silence_sleep { 1 } else { 0 },
                sanitize(cfg.device_id.as_deref().unwrap_or("")),
                sanitize(&stats.last_error),
            )
        }
        ["DEVICES"] => {
            let mut guard = state.lock().unwrap();
            guard.devices = pc_core::list_output_devices();
            let mut resp = String::from("OK");
            for d in &guard.devices {
                resp.push('\t');
                resp.push_str(&sanitize(&d.id));
                resp.push('|');
                resp.push_str(&sanitize(&d.name));
                resp.push('|');
                resp.push(if d.is_default { '1' } else { '0' });
            }
            resp.push('\n');
            resp
        }
        ["DISCOVER"] => {
            let phones = pc_core::discover_lan_phones(450);
            let mut resp = String::from("OK");
            for p in phones {
                resp.push('\t');
                resp.push_str(&sanitize(&p.ip));
                resp.push('|');
                resp.push_str(&p.port.to_string());
                resp.push('|');
                resp.push_str(&sanitize(&p.model));
                resp.push('|');
                resp.push_str(&p.max_sample_rate.to_string());
                resp.push('|');
                resp.push_str(&sanitize(&p.output_label));
            }
            resp.push('\n');
            resp
        }
        ["PING"] => {
            let (ip, transport) = {
                let guard = state.lock().unwrap();
                (guard.config.target_ip.clone(), guard.config.transport)
            };
            let is_usb = transport == TransportMode::UsbTcp;
            if let Some(tel) = pc_core::probe_phone_telemetry(&ip, is_usb) {
                format!(
                    "OK\t{}\t{:.1}\t{}\t{}\n",
                    tel.rtt_ms,
                    tel.loss_pct,
                    tel.max_sample_rate,
                    sanitize(&tel.output_label),
                )
            } else if is_usb {
                "OK\t1\t0.0\t48000\t内置扬声器\n".to_string()
            } else {
                "ERR\ttimeout\n".to_string()
            }
        }
        ["USB_SETUP"] => {
            let port = {
                let guard = state.lock().unwrap();
                guard.config.port
            };
            match pc_core::setup_usb_adb_tunnel(port) {
                Ok(model) => {
                    let mut guard = state.lock().unwrap();
                    guard.config.transport = TransportMode::UsbTcp;
                    // Preserve saved Wi-Fi IP (`target_ip`) for automatic unplug fallback!
                    guard.config.save_persisted();
                    if guard.streamer.is_running() {
                        let cfg = guard.config.clone();
                        let _ = guard.streamer.start(cfg);
                    }
                    format!("OK\t{}\n", sanitize(&model))
                }
                Err(e) => format!("ERR\t{}\n", sanitize(&e)),
            }
        }
        ["CONFIG", ip, port, power, codec, transport, gain, sr, ch, usb_prefer, auto_stream, sleep, dev_id] => {
            let mut guard = state.lock().unwrap();
            if !ip.trim().is_empty() && *ip != "127.0.0.1" {
                guard.config.target_ip = (*ip).to_string();
            }
            if let Ok(p) = port.parse::<u16>() {
                guard.config.port = p;
            }
            if let Ok(m) = power.parse::<u8>() {
                guard.config.power_mode = PowerMode::from_u8(m);
            }
            if let Ok(c) = codec.parse::<u8>() {
                if let Some(parsed) = Codec::from_u8(c) {
                    guard.config.codec = parsed;
                }
            }
            if let Ok(t) = transport.parse::<u8>() {
                guard.config.transport = TransportMode::from_u8(t);
            }
            if let Ok(g) = gain.parse::<u16>() {
                guard.config.gain_percent = g.clamp(50, 200);
            }
            if let Ok(rate) = sr.parse::<u32>() {
                guard.config.target_sample_rate = match rate {
                    96_000 | 48_000 | 44_100 | 24_000 => rate,
                    _ => 0,
                };
            }
            if let Ok(channels) = ch.parse::<u8>() {
                guard.config.target_channels = channels.clamp(1, 2);
            }
            guard.config.usb_prefer = *usb_prefer == "1";
            guard.config.auto_stream = *auto_stream == "1";
            guard.config.silence_sleep = *sleep == "1";
            guard.config.device_id = if dev_id.is_empty() {
                None
            } else {
                Some((*dev_id).to_string())
            };
            guard.config.save_persisted();

            if guard.streamer.is_running() {
                let cfg = guard.config.clone();
                if let Err(e) = guard.streamer.start(cfg) {
                    format!("ERR\t{}\n", sanitize(&e))
                } else {
                    "OK\n".to_string()
                }
            } else {
                "OK\n".to_string()
            }
        }
        ["START"] => {
            let mut guard = state.lock().unwrap();
            if guard.config.transport == TransportMode::UsbTcp {
                if let Err(e) = pc_core::setup_usb_adb_tunnel(guard.config.port) {
                    return stream.write_all(format!("ERR\t{}\n", sanitize(&e)).as_bytes());
                }
            }
            let cfg = guard.config.clone();
            match guard.streamer.start(cfg) {
                Ok(()) => "OK\n".to_string(),
                Err(e) => format!("ERR\t{}\n", sanitize(&e)),
            }
        }
        ["STOP"] => {
            let mut guard = state.lock().unwrap();
            guard.streamer.stop();
            pc_core::trim_working_set();
            "OK\n".to_string()
        }
        ["MIC_STATUS"] => {
            let guard = state.lock().unwrap();
            let st = guard.mic.stats();
            let mc = &guard.mic_config;
            format!(
                "OK\t{}\t{}\t{}\t{:.3}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                if guard.mic.is_running() { 1 } else { 0 },
                st.status as u8,
                st.kbps,
                st.peak,
                mc.port,
                mc.gain_percent,
                if mc.echo_suppress { 1 } else { 0 },
                sanitize(mc.render_device_id.as_deref().unwrap_or("")),
                sanitize(&st.last_error),
                st.test_state,
            )
        }
        ["MIC_CONFIG", port, gain, echo, dev_id] => {
            let mut guard = state.lock().unwrap();
            if let Ok(p) = port.parse::<u16>() {
                guard.mic_config.port = p;
            }
            if let Ok(g) = gain.parse::<u16>() {
                guard.mic_config.gain_percent = g.clamp(50, 200);
            }
            guard.mic_config.echo_suppress = *echo == "1";
            guard.mic_config.render_device_id = if dev_id.is_empty() {
                None
            } else {
                Some((*dev_id).to_string())
            };
            if guard.mic.is_running() {
                let mc = guard.mic_config.clone();
                let spk_ref = guard.streamer.speaker_peak_ref();
                match guard.mic.start(mc, spk_ref) {
                    Ok(()) => "OK\n".to_string(),
                    Err(e) => format!("ERR\t{}\n", sanitize(&e)),
                }
            } else {
                "OK\n".to_string()
            }
        }
        ["MIC_START"] => {
            let mut guard = state.lock().unwrap();
            let mc = guard.mic_config.clone();
            let spk_ref = guard.streamer.speaker_peak_ref();
            match guard.mic.start(mc, spk_ref) {
                Ok(()) => "OK\n".to_string(),
                Err(e) => format!("ERR\t{}\n", sanitize(&e)),
            }
        }
        ["MIC_STOP"] => {
            let mut guard = state.lock().unwrap();
            guard.mic.stop();
            pc_core::trim_working_set();
            "OK\n".to_string()
        }
        ["MIC_TEST"] => {
            let guard = state.lock().unwrap();
            let playback_dev = guard.config.device_id.clone();
            match guard.mic.start_self_test(playback_dev) {
                Ok(()) => "OK\n".to_string(),
                Err(e) => format!("ERR\t{}\n", sanitize(&e)),
            }
        }
        ["UI_CLOSED"] => {
            pc_core::trim_working_set();
            "OK\n".to_string()
        }
        ["OPEN_UI"] => {
            on_open_ui(ipc_port);
            "OK\n".to_string()
        }
        ["AUTOSTART_GET"] => {
            format!(
                "OK\t{}\n",
                if pc_core::is_autostart_enabled() { 1 } else { 0 }
            )
        }
        ["AUTOSTART_SET", val] => match pc_core::set_autostart_enabled(*val == "1") {
            Ok(()) => "OK\n".to_string(),
            Err(e) => format!("ERR\t{}\n", sanitize(&e)),
        },
        ["QUIT"] => {
            {
                let mut guard = state.lock().unwrap();
                guard.streamer.stop();
                guard.mic.stop();
                guard.quit_requested = true;
            }
            if let Some(port_file) = pc_core::daemon_port_file() {
                let _ = std::fs::remove_file(port_file);
            }
            on_quit();
            "OK\n".to_string()
        }
        _ => "ERR\tUnknown command\n".to_string(),
    };

    stream.write_all(response.as_bytes())?;
    Ok(())
}

fn sanitize(s: &str) -> String {
    s.replace(['\t', '\r', '\n', '|'], " ")
}

#[derive(Clone)]
pub struct IpcClient {
    port: u16,
}

impl IpcClient {
    pub fn new(port: u16) -> Self {
        Self { port }
    }

    fn send_cmd(&self, cmd: &str) -> Result<String, String> {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], self.port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(250))
            .map_err(|e| format!("Daemon unreachable: {e}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
        stream
            .write_all(cmd.as_bytes())
            .map_err(|e| format!("IPC write failed: {e}"))?;
        stream
            .write_all(b"\n")
            .map_err(|e| format!("IPC write failed: {e}"))?;

        let mut reader = BufReader::new(stream);
        let mut resp = String::new();
        reader
            .read_line(&mut resp)
            .map_err(|e| format!("IPC read failed: {e}"))?;
        Ok(resp.trim_end_matches(['\r', '\n']).to_string())
    }

    pub fn status(&self) -> Result<DaemonSnapshot, String> {
        let resp = self.send_cmd("STATUS")?;
        let parts: Vec<&str> = resp.split('\t').collect();
        if parts.first() != Some(&"OK") || parts.len() < 20 {
            return Err(format!("Malformed STATUS response: {resp}"));
        }
        Ok(DaemonSnapshot {
            is_streaming: parts[1] == "1",
            status: StreamStatus::from_u8(parts[2].parse().unwrap_or(0)),
            sample_rate: parts[3].parse().unwrap_or(48_000),
            channels: parts[4].parse().unwrap_or(2),
            kbps: parts[5].parse().unwrap_or(0),
            peak: parts[6].parse().unwrap_or(0.0),
            target_ip: parts[7].to_string(),
            port: parts[8].parse().unwrap_or(audio_proto::DEFAULT_PORT),
            power_mode: PowerMode::from_u8(parts[9].parse().unwrap_or(0)),
            codec: Codec::from_u8(parts[10].parse().unwrap_or(0)).unwrap_or(Codec::PcmI16Le),
            transport: TransportMode::from_u8(parts[11].parse().unwrap_or(0)),
            gain_percent: parts[12].parse().unwrap_or(100),
            target_sample_rate: parts[13].parse().unwrap_or(0),
            target_channels: parts[14].parse().unwrap_or(2),
            usb_prefer: parts[15] == "1",
            auto_stream: parts[16] == "1",
            silence_sleep: parts[17] == "1",
            device_id: if parts[18].is_empty() {
                None
            } else {
                Some(parts[18].to_string())
            },
            last_error: parts[19].to_string(),
        })
    }

    pub fn devices(&self) -> Result<Vec<AudioDeviceInfo>, String> {
        let resp = self.send_cmd("DEVICES")?;
        let mut parts = resp.split('\t');
        if parts.next() != Some("OK") {
            return Err(format!("DEVICES failed: {resp}"));
        }
        let mut out = Vec::new();
        for item in parts {
            let cols: Vec<&str> = item.split('|').collect();
            if cols.len() >= 3 {
                out.push(AudioDeviceInfo {
                    id: cols[0].to_string(),
                    name: cols[1].to_string(),
                    is_default: cols[2] == "1",
                });
            }
        }
        Ok(out)
    }

    pub fn discover(&self) -> Result<Vec<DiscoveredPhone>, String> {
        let resp = self.send_cmd("DISCOVER")?;
        let mut parts = resp.split('\t');
        if parts.next() != Some("OK") {
            return Err(format!("DISCOVER failed: {resp}"));
        }
        let mut out = Vec::new();
        for item in parts {
            let cols: Vec<&str> = item.split('|').collect();
            if cols.len() >= 3 {
                out.push(DiscoveredPhone {
                    ip: cols[0].to_string(),
                    port: cols[1].parse().unwrap_or(audio_proto::DEFAULT_PORT),
                    model: cols[2].to_string(),
                    max_sample_rate: cols.get(3).and_then(|s| s.parse().ok()).unwrap_or(48_000),
                    output_label: cols
                        .get(4)
                        .map(|s| (*s).to_string())
                        .unwrap_or_else(|| "内置扬声器".to_string()),
                });
            }
        }
        Ok(out)
    }

    pub fn ping(&self) -> Option<(u32, String, u32, String)> {
        let resp = self.send_cmd("PING").ok()?;
        let parts: Vec<&str> = resp.split('\t').collect();
        if parts.first() == Some(&"OK") && parts.len() >= 3 {
            let rtt = parts[1].parse().unwrap_or(0);
            let loss = parts[2].to_string();
            let max_sr = parts.get(3).and_then(|s| s.parse().ok()).unwrap_or(48_000);
            let label = parts
                .get(4)
                .map(|s| (*s).to_string())
                .unwrap_or_else(|| "内置扬声器".to_string());
            Some((rtt, loss, max_sr, label))
        } else {
            None
        }
    }

    pub fn setup_usb(&self) -> Result<String, String> {
        let resp = self.send_cmd("USB_SETUP")?;
        if let Some(model) = resp.strip_prefix("OK\t") {
            Ok(model.to_string())
        } else {
            Err(resp.strip_prefix("ERR\t").unwrap_or(&resp).to_string())
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_config(
        &self,
        ip: &str,
        port: u16,
        power: PowerMode,
        codec: Codec,
        transport: TransportMode,
        gain_percent: u16,
        target_sample_rate: u32,
        target_channels: u8,
        usb_prefer: bool,
        auto_stream: bool,
        silence_sleep: bool,
        device_id: Option<&str>,
    ) -> Result<(), String> {
        let cmd = format!(
            "CONFIG\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            sanitize(ip),
            port,
            power as u8,
            codec as u8,
            transport as u8,
            gain_percent.clamp(50, 200),
            target_sample_rate,
            target_channels.clamp(1, 2),
            if usb_prefer { 1 } else { 0 },
            if auto_stream { 1 } else { 0 },
            if silence_sleep { 1 } else { 0 },
            sanitize(device_id.unwrap_or("")),
        );
        let resp = self.send_cmd(&cmd)?;
        if resp.starts_with("OK") {
            Ok(())
        } else {
            Err(resp.strip_prefix("ERR\t").unwrap_or(&resp).to_string())
        }
    }

    pub fn start(&self) -> Result<(), String> {
        let resp = self.send_cmd("START")?;
        if resp.starts_with("OK") {
            Ok(())
        } else {
            Err(resp.strip_prefix("ERR\t").unwrap_or(&resp).to_string())
        }
    }

    pub fn stop(&self) -> Result<(), String> {
        let _ = self.send_cmd("STOP")?;
        Ok(())
    }

    pub fn mic_status(&self) -> Result<MicSnapshot, String> {
        let resp = self.send_cmd("MIC_STATUS")?;
        let parts: Vec<&str> = resp.split('\t').collect();
        if parts.first() != Some(&"OK") || parts.len() < 10 {
            return Err(format!("Malformed MIC_STATUS: {resp}"));
        }
        Ok(MicSnapshot {
            is_running: parts[1] == "1",
            status: MicStatus::from_u8(parts[2].parse().unwrap_or(0)),
            kbps: parts[3].parse().unwrap_or(0),
            peak: parts[4].parse().unwrap_or(0.0),
            port: parts[5].parse().unwrap_or(DEFAULT_MIC_PORT),
            gain_percent: parts[6].parse().unwrap_or(100),
            echo_suppress: parts[7] == "1",
            device_id: if parts[8].is_empty() {
                None
            } else {
                Some(parts[8].to_string())
            },
            last_error: parts[9].to_string(),
            test_state: parts.get(10).and_then(|s| s.parse().ok()).unwrap_or(0),
        })
    }

    pub fn mic_update_config(
        &self,
        port: u16,
        gain_percent: u16,
        echo_suppress: bool,
        device_id: Option<&str>,
    ) -> Result<(), String> {
        let cmd = format!(
            "MIC_CONFIG\t{}\t{}\t{}\t{}",
            port,
            gain_percent.clamp(50, 200),
            if echo_suppress { 1 } else { 0 },
            sanitize(device_id.unwrap_or("")),
        );
        let resp = self.send_cmd(&cmd)?;
        if resp.starts_with("OK") {
            Ok(())
        } else {
            Err(resp.strip_prefix("ERR\t").unwrap_or(&resp).to_string())
        }
    }

    pub fn mic_start(&self) -> Result<(), String> {
        let resp = self.send_cmd("MIC_START")?;
        if resp.starts_with("OK") {
            Ok(())
        } else {
            Err(resp.strip_prefix("ERR\t").unwrap_or(&resp).to_string())
        }
    }

    pub fn mic_stop(&self) -> Result<(), String> {
        let _ = self.send_cmd("MIC_STOP")?;
        Ok(())
    }

    pub fn mic_test(&self) -> Result<(), String> {
        let resp = self.send_cmd("MIC_TEST")?;
        if resp.starts_with("OK") {
            Ok(())
        } else {
            Err(resp.strip_prefix("ERR\t").unwrap_or(&resp).to_string())
        }
    }

    pub fn notify_ui_closed(&self) {
        let _ = self.send_cmd("UI_CLOSED");
    }

    pub fn open_ui(&self) -> bool {
        self.send_cmd("OPEN_UI")
            .map(|r| r.starts_with("OK"))
            .unwrap_or(false)
    }

    pub fn get_autostart(&self) -> bool {
        self.send_cmd("AUTOSTART_GET")
            .map(|r| r == "OK\t1")
            .unwrap_or(false)
    }

    pub fn set_autostart(&self, enabled: bool) -> Result<(), String> {
        let cmd = format!("AUTOSTART_SET\t{}", if enabled { 1 } else { 0 });
        let resp = self.send_cmd(&cmd)?;
        if resp.starts_with("OK") {
            Ok(())
        } else {
            Err(resp.strip_prefix("ERR\t").unwrap_or(&resp).to_string())
        }
    }

    pub fn quit_daemon(&self) {
        let _ = self.send_cmd("QUIT");
    }
}
