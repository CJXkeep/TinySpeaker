//! On-demand Slint Fluent UI process (`audio-sock.exe --ui --ipc-port <port>`).
//!
//! Uses Slint's pure software renderer (zero OpenGL/Skia/WebView driver overhead)
//! and exits completely when closed so the resident daemon holds ~1–2 MB RAM.

use crate::ipc::IpcClient;
use audio_proto::{Codec, DEFAULT_PORT, PowerMode, TransportMode};
use pc_core::{AudioDeviceInfo, StreamStatus};
use qrcode::{Color, QrCode};
use slint::{
    CloseRequestResponse, Image, ModelRc, Rgb8Pixel, SharedPixelBuffer, SharedString, Timer,
    TimerMode, VecModel,
};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

slint::include_modules!();

fn render_qr_image(payload: &str) -> Image {
    let Ok(code) = QrCode::new(payload.as_bytes()) else {
        return Image::default();
    };
    let width = code.width();
    let quiet = 2usize;
    let total = width + quiet * 2;
    let mut pixel_buf = SharedPixelBuffer::<Rgb8Pixel>::new(total as u32, total as u32);
    let slice = pixel_buf.make_mut_slice();

    for y in 0..total {
        for x in 0..total {
            let dark = if x >= quiet && y >= quiet && x < width + quiet && y < width + quiet {
                code[(x - quiet, y - quiet)] == Color::Dark
            } else {
                false
            };
            let px = if dark {
                Rgb8Pixel::new(18, 18, 18)
            } else {
                Rgb8Pixel::new(255, 255, 255)
            };
            slice[y * total + x] = px;
        }
    }
    Image::from_rgb8(pixel_buf)
}

pub fn run_ui(ipc_port: u16) {
    let ipc = IpcClient::new(ipc_port);
    let app = AppWindow::new().expect("Failed to initialize Slint Fluent UI");

    let local_ip = pc_core::detect_local_ip();
    app.set_local_ip(SharedString::from(local_ip.as_str()));

    let device_list: Rc<RefCell<Vec<AudioDeviceInfo>>> = Rc::new(RefCell::new(Vec::new()));

    let load_devices = {
        let ipc = ipc.clone();
        let weak = app.as_weak();
        let device_list = Rc::clone(&device_list);
        move |selected_id: Option<String>| {
            if let Ok(devs) = ipc.devices() {
                let mut names = vec![SharedString::from("系统默认输出设备")];
                let mut selected_idx = 0i32;
                for (i, d) in devs.iter().enumerate() {
                    let label = if d.is_default {
                        format!("{} (默认)", d.name)
                    } else {
                        d.name.clone()
                    };
                    names.push(SharedString::from(label));
                    if selected_id.as_deref() == Some(d.id.as_str()) {
                        selected_idx = (i + 1) as i32;
                    }
                }
                *device_list.borrow_mut() = devs;
                if let Some(ui) = weak.upgrade() {
                    ui.set_device_names(ModelRc::new(VecModel::from(names)));
                    ui.set_selected_device_idx(selected_idx);
                }
            }
        }
    };

    app.set_autostart(ipc.get_autostart());
    if let Ok(snap) = ipc.status() {
        app.set_is_streaming(snap.is_streaming);
        app.set_target_ip(SharedString::from(snap.target_ip));
        app.set_target_port(SharedString::from(snap.port.to_string()));
        app.set_power_mode(snap.power_mode as i32);
        app.set_codec_mode(snap.codec as i32);
        app.set_transport_mode(snap.transport as i32);
        app.set_gain_percent(snap.gain_percent as f32);
        app.set_usb_prefer(snap.usb_prefer);
        app.set_auto_stream(snap.auto_stream);
        app.set_silence_sleep(snap.silence_sleep);
        app.set_error_text(SharedString::from(snap.last_error));
        let uri = pc_core::pairing_uri(&local_ip, snap.port, snap.power_mode, snap.codec);
        app.set_qr_image(render_qr_image(&uri));
        load_devices(snap.device_id);
    } else {
        let uri = pc_core::pairing_uri(
            &local_ip,
            DEFAULT_PORT,
            PowerMode::PowerSaving,
            Codec::PcmI16Le,
        );
        app.set_qr_image(render_qr_image(&uri));
        load_devices(None);
    }

    let push_config = {
        let ipc = ipc.clone();
        let weak = app.as_weak();
        let device_list = Rc::clone(&device_list);
        let local_ip = local_ip.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let ip = ui.get_target_ip().to_string();
            let port = ui.get_target_port().parse::<u16>().unwrap_or(DEFAULT_PORT);
            let power = PowerMode::from_u8(ui.get_power_mode() as u8);
            let codec = Codec::from_u8(ui.get_codec_mode() as u8).unwrap_or(Codec::PcmI16Le);
            let transport = TransportMode::from_u8(ui.get_transport_mode() as u8);
            let gain = ui.get_gain_percent().round().clamp(50.0, 200.0) as u16;
            let usb_prefer = ui.get_usb_prefer();
            let auto_stream = ui.get_auto_stream();
            let sleep = ui.get_silence_sleep();
            let idx = ui.get_selected_device_idx();
            let dev_id = if idx > 0 {
                device_list
                    .borrow()
                    .get((idx - 1) as usize)
                    .map(|d| d.id.clone())
            } else {
                None
            };

            let uri = pc_core::pairing_uri(&local_ip, port, power, codec);
            ui.set_qr_image(render_qr_image(&uri));

            if let Err(e) = ipc.update_config(
                &ip,
                port,
                power,
                codec,
                transport,
                gain,
                usb_prefer,
                auto_stream,
                sleep,
                dev_id.as_deref(),
            ) {
                ui.set_error_text(SharedString::from(e));
            } else {
                ui.set_error_text(SharedString::from(""));
            }
        }
    };

    {
        let push = push_config.clone();
        app.on_config_changed(move || push());
    }

    {
        let ipc = ipc.clone();
        let weak = app.as_weak();
        app.on_autostart_toggled(move |enabled| {
            if let Err(e) = ipc.set_autostart(enabled) {
                if let Some(ui) = weak.upgrade() {
                    ui.set_error_text(SharedString::from(e));
                    ui.set_autostart(!enabled);
                }
            } else if let Some(ui) = weak.upgrade() {
                ui.set_hint_text(SharedString::from(if enabled {
                    "已开启开机静默托盘自启"
                } else {
                    "已关闭开机自启"
                }));
            }
        });
    }

    {
        let ipc = ipc.clone();
        let weak = app.as_weak();
        let push = push_config.clone();
        app.on_discover_phone(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            ui.set_error_text(SharedString::from(""));
            match ipc.discover() {
                Ok(phones) if !phones.is_empty() => {
                    let first = &phones[0];
                    ui.set_transport_mode(0);
                    ui.set_target_ip(SharedString::from(first.ip.as_str()));
                    ui.set_target_port(SharedString::from(first.port.to_string()));
                    ui.set_hint_text(SharedString::from(format!(
                        "已自动发现手机：{} ({}:{})",
                        first.model, first.ip, first.port
                    )));
                    push();
                }
                Ok(_) => {
                    ui.set_hint_text(SharedString::from(""));
                    ui.set_error_text(SharedString::from(
                        "未发现局域网手机，请确认手机已点击「启动音箱接收」且与电脑在同一 Wi-Fi",
                    ));
                }
                Err(e) => {
                    ui.set_error_text(SharedString::from(e));
                }
            }
        });
    }

    {
        let ipc = ipc.clone();
        let weak = app.as_weak();
        app.on_apply_usb_mode(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            match ipc.setup_usb() {
                Ok(model) => {
                    ui.set_transport_mode(1);
                    ui.set_error_text(SharedString::from(""));
                    ui.set_hint_text(SharedString::from(format!(
                        "USB 隧道已打通：{model}（已保留 Wi-Fi IP 供拔线自动回落）"
                    )));
                }
                Err(e) => {
                    ui.set_hint_text(SharedString::from(""));
                    ui.set_error_text(SharedString::from(e));
                }
            }
        });
    }

    {
        let ipc = ipc.clone();
        let weak = app.as_weak();
        let push = push_config.clone();
        app.on_toggle_stream(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_is_streaming() {
                let _ = ipc.stop();
                ui.set_is_streaming(false);
                ui.set_latency_text(SharedString::from(""));
            } else {
                push();
                match ipc.start() {
                    Ok(()) => {
                        ui.set_is_streaming(true);
                        ui.set_error_text(SharedString::from(""));
                    }
                    Err(e) => {
                        ui.set_error_text(SharedString::from(e));
                    }
                }
            }
        });
    }

    {
        let load = load_devices.clone();
        app.on_refresh_devices(move || load(None));
    }

    {
        let ipc = ipc.clone();
        app.on_hide_to_tray(move || {
            ipc.notify_ui_closed();
            let _ = slint::quit_event_loop();
        });
    }

    {
        let ipc = ipc.clone();
        app.on_quit_daemon(move || {
            ipc.quit_daemon();
            let _ = slint::quit_event_loop();
        });
    }

    {
        let ipc = ipc.clone();
        app.window().on_close_requested(move || {
            ipc.notify_ui_closed();
            CloseRequestResponse::HideWindow
        });
    }

    // Fast UI telemetry poll (runs ONLY while window is open)
    let poll_timer = Timer::default();
    {
        let ipc = ipc.clone();
        let weak = app.as_weak();
        poll_timer.start(TimerMode::Repeated, Duration::from_millis(140), move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            match ipc.status() {
                Ok(snap) => {
                    ui.set_is_streaming(snap.is_streaming);
                    ui.set_status_code(snap.status as i32);
                    ui.set_transport_mode(snap.transport as i32);
                    ui.set_power_mode(snap.power_mode as i32);
                    let mode_tag = if snap.transport == TransportMode::UsbTcp {
                        "USB"
                    } else {
                        "Wi-Fi"
                    };
                    let status_label = match snap.status {
                        StreamStatus::Stopped => "已停止 · 待机中".to_string(),
                        StreamStatus::Streaming => format!("正在通过 {mode_tag} 推流到手机"),
                        StreamStatus::SilenceSleep => {
                            format!("{mode_tag} 静音自动休眠 · 手机 0% 耗电")
                        }
                        StreamStatus::Error => "推流异常".to_string(),
                    };
                    ui.set_status_text(SharedString::from(status_label));
                    let khz = if snap.sample_rate > 0 {
                        snap.sample_rate as f32 / 1000.0
                    } else {
                        48.0
                    };
                    let ch = if snap.channels > 0 { snap.channels } else { 2 };
                    ui.set_metric_text(SharedString::from(format!(
                        "{} kbps · {:.1} kHz · {}ch",
                        snap.kbps, khz, ch
                    )));
                    ui.set_peak_level(snap.peak);
                    if !snap.last_error.is_empty() {
                        ui.set_error_text(SharedString::from(snap.last_error));
                    }
                }
                Err(_) => {
                    let _ = slint::quit_event_loop();
                }
            }
        });
    }

    // On-demand 1 Hz RTT/loss ping (completely stops the instant the UI window closes -> 0 idle power)
    let ping_timer = Timer::default();
    {
        let ipc = ipc.clone();
        let weak = app.as_weak();
        ping_timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if !ui.get_is_streaming() {
                ui.set_latency_text(SharedString::from(""));
                return;
            }
            if let Some((rtt_ms, loss_pct)) = ipc.ping() {
                let buf_ms = PowerMode::from_u8(ui.get_power_mode() as u8).target_buffer_ms();
                ui.set_latency_text(SharedString::from(format!(
                    "链路 RTT: {} ms · 丢包率: {}% · 接收缓冲: {} ms",
                    rtt_ms, loss_pct, buf_ms
                )));
            }
        });
    }

    let _ = app.run();
    ipc.notify_ui_closed();
}
