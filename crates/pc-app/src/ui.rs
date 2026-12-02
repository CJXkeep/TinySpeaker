//! On-demand Slint Fluent UI process (`audio-sock.exe --ui --ipc-port <port>`).
//!
//! Uses Slint's pure software renderer (zero OpenGL/Skia/WebView driver overhead)
//! and exits completely when closed so the resident daemon holds ~0.4–2 MB RAM.

use crate::ipc::IpcClient;
use audio_proto::{Codec, DEFAULT_MIC_PORT, DEFAULT_PORT, PowerMode, TransportMode};
use pc_core::mic::MicStatus;
use pc_core::{AudioDeviceInfo, StreamStatus};
use qrcode::{Color, QrCode};
use slint::{
    CloseRequestResponse, Image, Model, ModelRc, PhysicalPosition, Rgb8Pixel, SharedPixelBuffer,
    SharedString, Timer, TimerMode, VecModel,
};
use std::cell::{Cell, RefCell};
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
                Rgb8Pixel::new(18, 22, 30)
            } else {
                Rgb8Pixel::new(255, 255, 255)
            };
            slice[y * total + x] = px;
        }
    }
    Image::from_rgb8(pixel_buf)
}

/// Compute a visually pleasing 12-bar VU equalizer profile from current RMS/peak level.
fn compute_vu_bars(peak: f32, active: bool, tick: u32) -> Vec<f32> {
    const PROFILE: [f32; 12] = [
        0.55, 0.78, 0.94, 1.00, 0.90, 0.98, 0.86, 0.95, 0.80, 0.68, 0.54, 0.40,
    ];
    if !active || peak < 0.004 {
        return vec![0.07; 12];
    }
    // Gentle boost so normal speech/music (~0.08..0.4 peak) fills the meter dynamically.
    let boosted = (peak.sqrt() * 1.15).clamp(0.08, 1.0);
    let phase = (tick as f32) * 0.55;
    PROFILE
        .iter()
        .enumerate()
        .map(|(i, &base)| {
            let wave = 0.78 + 0.22 * (phase + i as f32 * 0.9).sin();
            (boosted * base * wave).clamp(0.08, 1.0)
        })
        .collect()
}

pub fn run_ui(ipc_port: u16) {
    let ipc = IpcClient::new(ipc_port);
    let app = AppWindow::new().expect("Failed to initialize Slint Fluent UI");

    let local_ip = pc_core::detect_local_ip();
    app.set_local_ip(SharedString::from(local_ip.as_str()));

    let device_list: Rc<RefCell<Vec<AudioDeviceInfo>>> = Rc::new(RefCell::new(Vec::new()));
    let known_phone_name: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let vu_model: Rc<VecModel<f32>> = Rc::new(VecModel::from(vec![0.07f32; 12]));
    app.set_vu_bars(ModelRc::from(vu_model.clone()));

    let load_devices = {
        let ipc = ipc.clone();
        let weak = app.as_weak();
        let device_list = Rc::clone(&device_list);
        move |selected_id: Option<String>, selected_mic_id: Option<String>| {
            if let Ok(devs) = ipc.devices() {
                let mut names = vec![SharedString::from("系统默认输出设备")];
                let mut mic_names = vec![SharedString::from("自动匹配虚拟声卡 (VB-Cable / VoiceMeeter)")];
                let mut selected_idx = 0i32;
                let mut selected_mic_idx = 0i32;
                let mut detected_cable_idx: Option<(i32, String)> = None;
                for (i, d) in devs.iter().enumerate() {
                    let label = if d.is_default {
                        format!("{} (默认)", d.name)
                    } else {
                        d.name.clone()
                    };
                    names.push(SharedString::from(label.as_str()));
                    mic_names.push(SharedString::from(d.name.as_str()));
                    if selected_id.as_deref() == Some(d.id.as_str()) {
                        selected_idx = (i + 1) as i32;
                    }
                    if selected_mic_id.as_deref() == Some(d.id.as_str()) {
                        selected_mic_idx = (i + 1) as i32;
                    }
                    if detected_cable_idx.is_none() && pc_core::is_true_virtual_cable_name(&d.name) {
                        detected_cable_idx = Some(((i + 1) as i32, d.name.clone()));
                    }
                }
                if selected_mic_idx == 0 {
                    if let Some((idx, _)) = &detected_cable_idx {
                        selected_mic_idx = *idx;
                    }
                }
                *device_list.borrow_mut() = devs;
                if let Some(ui) = weak.upgrade() {
                    ui.set_device_names(ModelRc::new(VecModel::from(names)));
                    ui.set_selected_device_idx(selected_idx);
                    ui.set_mic_device_names(ModelRc::new(VecModel::from(mic_names)));
                    ui.set_selected_mic_device_idx(selected_mic_idx);
                    ui.set_mic_virtual_cable_ready(detected_cable_idx.is_some());
                    if let Some((_, ref cable_name)) = detected_cable_idx {
                        if selected_mic_id.is_none() {
                            ui.set_hint_text(SharedString::from(format!(
                                "已自动绑定虚拟声卡：{cable_name}（微信/会议请选对应的 CABLE Output / 虚拟麦）"
                            )));
                        }
                    }
                }
            }
        }
    };

    app.set_autostart(ipc.get_autostart());
    let initial_mic_dev = if let Ok(ms) = ipc.mic_status() {
        app.set_mic_running(ms.is_running);
        app.set_mic_port(SharedString::from(ms.port.to_string()));
        app.set_mic_gain_percent(ms.gain_percent as f32);
        app.set_mic_echo_suppress(ms.echo_suppress);
        ms.device_id
    } else {
        None
    };

    if let Ok(snap) = ipc.status() {
        app.set_is_streaming(snap.is_streaming);
        app.set_target_ip(SharedString::from(snap.target_ip.as_str()));
        app.set_target_port(SharedString::from(snap.port.to_string()));
        app.set_power_mode(snap.power_mode as i32);
        app.set_codec_mode(snap.codec as i32);
        app.set_transport_mode(snap.transport as i32);
        app.set_sample_rate_idx(match snap.target_sample_rate {
            48_000 => 1,
            44_100 => 2,
            24_000 => 3,
            96_000 => 4,
            _ => 0,
        });
        app.set_channel_mode(snap.target_channels.clamp(1, 2) as i32);
        app.set_gain_percent(snap.gain_percent as f32);
        app.set_usb_prefer(snap.usb_prefer);
        app.set_auto_stream(snap.auto_stream);
        app.set_silence_sleep(snap.silence_sleep);
        app.set_error_text(SharedString::from(snap.last_error));
        let badge = if snap.transport == TransportMode::UsbTcp {
            "USB 零耗电通道".to_string()
        } else {
            format!("Wi-Fi · {}", snap.target_ip)
        };
        app.set_device_badge(SharedString::from(badge));
        let uri = pc_core::pairing_uri(&local_ip, snap.port, snap.power_mode, snap.codec);
        app.set_qr_image(render_qr_image(&uri));
        load_devices(snap.device_id, initial_mic_dev);
    } else {
        let uri = pc_core::pairing_uri(
            &local_ip,
            DEFAULT_PORT,
            PowerMode::PowerSaving,
            Codec::PcmI16Le,
        );
        app.set_qr_image(render_qr_image(&uri));
        load_devices(None, initial_mic_dev);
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
            let target_sr = match ui.get_sample_rate_idx() {
                1 => 48_000,
                2 => 44_100,
                3 => 24_000,
                4 => 96_000,
                _ => 0,
            };
            let target_ch = ui.get_channel_mode().clamp(1, 2) as u8;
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
                target_sr,
                target_ch,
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

    // Custom borderless titlebar drag & minimize handlers
    {
        let weak = app.as_weak();
        app.on_drag_window(move |dx, dy| {
            if let Some(ui) = weak.upgrade() {
                let win = ui.window();
                let scale = win.scale_factor();
                let pos = win.position();
                let new_x = pos.x + (dx * scale).round() as i32;
                let new_y = pos.y + (dy * scale).round() as i32;
                win.set_position(PhysicalPosition::new(new_x, new_y));
            }
        });
    }

    {
        let weak = app.as_weak();
        app.on_minimize_window(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().set_minimized(true);
            }
        });
    }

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
                ui.set_error_text(SharedString::from(""));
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
        let known_phone_name = Rc::clone(&known_phone_name);
        app.on_discover_phone(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            ui.set_error_text(SharedString::from(""));
            match ipc.discover() {
                Ok(phones) if !phones.is_empty() => {
                    let first = &phones[0];
                    *known_phone_name.borrow_mut() = Some(first.model.clone());
                    ui.set_transport_mode(0);
                    ui.set_target_ip(SharedString::from(first.ip.as_str()));
                    ui.set_target_port(SharedString::from(first.port.to_string()));
                    ui.set_device_badge(SharedString::from(format!("Wi-Fi · {}", first.model)));
                    ui.set_phone_max_sr(first.max_sample_rate as i32);
                    ui.set_phone_output_cap(SharedString::from(format!(
                        "{} · 上限 {} kHz",
                        first.output_label,
                        first.max_sample_rate / 1000
                    )));
                    ui.set_hint_text(SharedString::from(format!(
                        "已自动发现手机：{} ({}:{}) · {}",
                        first.model, first.ip, first.port, first.output_label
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
        let known_phone_name = Rc::clone(&known_phone_name);
        app.on_apply_usb_mode(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            match ipc.setup_usb() {
                Ok(model) => {
                    *known_phone_name.borrow_mut() = Some(model.clone());
                    ui.set_transport_mode(1);
                    ui.set_device_badge(SharedString::from(format!("USB · {model}")));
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
                ui.set_rtt_val(SharedString::from("-- ms"));
                ui.set_loss_val(SharedString::from("0.0%"));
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

    let push_mic_config = {
        let ipc = ipc.clone();
        let weak = app.as_weak();
        let device_list = Rc::clone(&device_list);
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let port = ui.get_mic_port().parse::<u16>().unwrap_or(DEFAULT_MIC_PORT);
            let gain = ui.get_mic_gain_percent().round().clamp(50.0, 200.0) as u16;
            let echo = ui.get_mic_echo_suppress();
            let idx = ui.get_selected_mic_device_idx();
            let dev_id = if idx > 0 {
                device_list
                    .borrow()
                    .get((idx - 1) as usize)
                    .map(|d| d.id.clone())
            } else {
                None
            };
            if let Err(e) = ipc.mic_update_config(port, gain, echo, dev_id.as_deref()) {
                ui.set_error_text(SharedString::from(e));
            } else {
                ui.set_error_text(SharedString::from(""));
            }
        }
    };

    {
        let load = load_devices.clone();
        let push_mic = push_mic_config.clone();
        app.on_refresh_devices(move || {
            load(None, None);
            push_mic();
        });
    }

    {
        let push_mic = push_mic_config.clone();
        app.on_mic_config_changed(move || push_mic());
    }

    {
        let ipc = ipc.clone();
        let weak = app.as_weak();
        let push_mic = push_mic_config.clone();
        app.on_toggle_mic(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_mic_running() {
                let _ = ipc.mic_stop();
                ui.set_mic_running(false);
                ui.set_mic_peak(0.0);
                ui.set_mic_test_state(0);
            } else {
                push_mic();
                match ipc.mic_start() {
                    Ok(()) => {
                        ui.set_mic_running(true);
                        ui.set_error_text(SharedString::from(""));
                        ui.set_hint_text(SharedString::from(
                            "手机麦克风接收已开启（端口 45680），可点击「试录 3 秒回放」直接试听人声效果",
                        ));
                    }
                    Err(e) => {
                        ui.set_error_text(SharedString::from(e));
                    }
                }
            }
        });
    }

    {
        let weak = app.as_weak();
        app.on_open_vbcable_page(move || {
            pc_core::open_url_in_browser("https://vb-audio.com/Cable/");
            if let Some(ui) = weak.upgrade() {
                ui.set_hint_text(SharedString::from(
                    "已打开 VB-Cable 官网，解压后以管理员身份安装，再点击「刷新」即可自动绑定",
                ));
            }
        });
    }

    {
        let ipc = ipc.clone();
        let weak = app.as_weak();
        app.on_test_mic(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            match ipc.mic_test() {
                Ok(()) => {
                    ui.set_mic_test_state(1);
                    ui.set_error_text(SharedString::from(""));
                    ui.set_hint_text(SharedString::from(
                        "正在试录手机麦克风 3 秒，请对着手机说话，录完将自动回放…",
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

    // Live UI telemetry + 12-bar VU meter (runs ONLY while window is open)
    let tick_counter = Rc::new(Cell::new(0u32));
    let poll_timer = Timer::default();
    {
        let ipc = ipc.clone();
        let weak = app.as_weak();
        let vu_model = Rc::clone(&vu_model);
        let known_phone_name = Rc::clone(&known_phone_name);
        let tick_counter = Rc::clone(&tick_counter);
        poll_timer.start(TimerMode::Repeated, Duration::from_millis(90), move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let t = tick_counter.get().wrapping_add(1);
            tick_counter.set(t);

            match ipc.status() {
                Ok(snap) => {
                    ui.set_is_streaming(snap.is_streaming);
                    ui.set_status_code(snap.status as i32);
                    ui.set_transport_mode(snap.transport as i32);
                    ui.set_power_mode(snap.power_mode as i32);

                    let badge_text = match snap.status {
                        StreamStatus::Stopped => "待机中",
                        StreamStatus::Streaming => "推流中",
                        StreamStatus::SilenceSleep => "静音休眠",
                        StreamStatus::Error => "异常",
                    };
                    ui.set_status_badge(SharedString::from(badge_text));

                    let mode_tag = if snap.transport == TransportMode::UsbTcp {
                        "USB"
                    } else {
                        "Wi-Fi"
                    };
                    let phone_label = known_phone_name
                        .borrow()
                        .clone()
                        .unwrap_or_else(|| snap.target_ip.clone());
                    ui.set_device_badge(SharedString::from(format!("{mode_tag} · {phone_label}")));

                    ui.set_bitrate_val(SharedString::from(format!("{} kbps", snap.kbps)));
                    let khz = if snap.sample_rate > 0 {
                        snap.sample_rate as f32 / 1000.0
                    } else {
                        48.0
                    };
                    let ch = if snap.channels > 0 { snap.channels } else { 2 };
                    ui.set_format_val(SharedString::from(format!("{khz:.0} kHz · {ch}ch")));

                    let active_vu = snap.status == StreamStatus::Streaming;
                    let bars = compute_vu_bars(snap.peak, active_vu, t);
                    for (i, v) in bars.into_iter().enumerate() {
                        vu_model.set_row_data(i, v);
                    }

                    if !snap.last_error.is_empty() {
                        ui.set_error_text(SharedString::from(snap.last_error));
                    }

                    // Poll independent mic telemetry at ~3 Hz (every 3rd UI tick)
                    if t % 3 == 0 {
                        if let Ok(ms) = ipc.mic_status() {
                            let prev_test = ui.get_mic_test_state();
                            ui.set_mic_running(ms.is_running);
                            ui.set_mic_status_code(ms.status as i32);
                            ui.set_mic_test_state(ms.test_state as i32);
                            if prev_test == 1 && ms.test_state == 2 {
                                ui.set_hint_text(SharedString::from(
                                    "试录完成，正在通过当前输出设备回放你的手机麦克风人声…",
                                ));
                            } else if prev_test == 2 && ms.test_state == 0 {
                                ui.set_hint_text(SharedString::from(
                                    "麦克风试录回放完成！可在上方微调增益或开启/关闭防回声",
                                ));
                            }
                            let label = match ms.status {
                                MicStatus::Stopped => "未开启 · 独立通道 (45680)",
                                MicStatus::Listening => "已就绪 · 静音省电待机 (VAD)",
                                MicStatus::Receiving => "正在接收手机麦克风语音",
                                MicStatus::Error => "麦克风接收异常",
                            };
                            ui.set_mic_status_text(SharedString::from(label));
                            ui.set_mic_kbps_text(SharedString::from(format!("{} kbps", ms.kbps)));
                            ui.set_mic_peak(ms.peak);
                            if !ms.last_error.is_empty() {
                                ui.set_error_text(SharedString::from(ms.last_error));
                            }
                        }
                    }
                }
                Err(_) => {
                    let _ = slint::quit_event_loop();
                }
            }
        });
    }

    // On-demand 1 Hz RTT/loss & hardware capability ping (stops immediately when UI closes -> 0 idle power)
    let ping_timer = Timer::default();
    {
        let ipc = ipc.clone();
        let weak = app.as_weak();
        ping_timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if let Some((rtt_ms, loss_pct, max_sr, label)) = ipc.ping() {
                ui.set_phone_max_sr(max_sr as i32);
                let cap_str = if max_sr >= 96_000 {
                    format!("{label} · 支持 96 kHz Hi-Res")
                } else {
                    format!("{label} · 原生上限 {} kHz", max_sr / 1000)
                };
                ui.set_phone_output_cap(SharedString::from(cap_str));

                if ui.get_is_streaming() {
                    let rtt_str = if ui.get_transport_mode() == 1 {
                        "<1 ms".to_string()
                    } else {
                        format!("{rtt_ms} ms")
                    };
                    ui.set_rtt_val(SharedString::from(rtt_str));
                    ui.set_loss_val(SharedString::from(format!("{loss_pct}%")));
                } else {
                    ui.set_rtt_val(SharedString::from("-- ms"));
                }
            } else if !ui.get_is_streaming() {
                ui.set_rtt_val(SharedString::from("-- ms"));
            }
        });
    }

    let _ = app.run();
    ipc.notify_ui_closed();
}
