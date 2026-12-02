#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ipc;
mod tray;
mod ui;

use audio_proto::{Codec, DEFAULT_PORT, PowerMode, TransportMode};
use ipc::DaemonState;
use pc_core::{AudioStreamer, StreamConfig};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // Mode 1: On-demand Slint Fluent UI subprocess (`audio-sock --ui --ipc-port <port>`)
    if args.iter().any(|a| a == "--ui") {
        let port = args
            .windows(2)
            .find(|w| w[0] == "--ipc-port")
            .and_then(|w| w[1].parse::<u16>().ok())
            .unwrap_or(0);
        if port > 0 {
            ui::run_ui(port);
        }
        return;
    }

    // Mode 2: Headless CLI test mode (`audio-sock --cli <target_ip> [port]`)
    if let Some(pos) = args.iter().position(|a| a == "--cli") {
        let ip = args
            .get(pos + 1)
            .cloned()
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let port = args
            .get(pos + 2)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(DEFAULT_PORT);
        let mut streamer = AudioStreamer::new();
        let cfg = StreamConfig {
            target_ip: ip,
            port,
            device_id: None,
            codec: Codec::PcmI16Le,
            power_mode: PowerMode::PowerSaving,
            transport: TransportMode::WifiUdp,
            gain_percent: 100,
            target_sample_rate: 0,
            target_channels: 2,
            usb_prefer: false,
            auto_stream: false,
            silence_sleep: true,
            silence_hangover_ms: 2000,
        };
        if let Err(e) = streamer.start(cfg) {
            eprintln!("audio-sock CLI error: {e}");
            return;
        }
        loop {
            std::thread::sleep(Duration::from_secs(1));
            if !streamer.is_running() {
                break;
            }
        }
        return;
    }

    // Mode 3 (Default): Ultra-low-memory resident daemon + Win32 system tray
    let silent_start = args.iter().any(|a| a == "--tray");

    // Single-instance check: if an existing daemon is already running, wake its UI and exit.
    if let Some(port_file) = pc_core::daemon_port_file() {
        if let Ok(port_str) = std::fs::read_to_string(&port_file) {
            if let Ok(existing_port) = port_str.trim().parse::<u16>() {
                let existing = ipc::IpcClient::new(existing_port);
                if existing.status().is_ok() {
                    if !silent_start {
                        let _ = existing.open_ui();
                    }
                    return;
                }
            }
        }
    }

    let state = Arc::new(Mutex::new(DaemonState::new()));
    let ipc_port = ipc::spawn_ipc_server(
        Arc::clone(&state),
        Box::new(tray::spawn_ui_window),
        Box::new(tray::request_tray_quit),
    )
    .expect("Failed to start local IPC server");

    tray::run_tray_loop(state, ipc_port, !silent_start);
}
