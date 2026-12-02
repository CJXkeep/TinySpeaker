//! Ultra-lightweight native Win32 system tray host for the resident daemon.
//!
//! Features:
//! - 3-color dynamic speaker icon (Gray=Idle, Green=Streaming, Cyan=SilenceSleep)
//! - Direct right-click quick switches (Start/Stop, Power Mode, Wi-Fi/USB)
//! - Zero-polling USB hotplug detection via `WM_DEVICECHANGE` (auto-switches to USB when preferred)
//! - Optional startup auto-stream (`auto_stream`)
//! - Never loads Slint/winit inside the daemon process (~1-2 MB idle RAM)

use crate::ipc::DaemonState;
use audio_proto::{PowerMode, TransportMode};
use pc_core::StreamStatus;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[cfg(windows)]
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
#[cfg(windows)]
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
#[cfg(windows)]
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIcon, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DispatchMessageW, GetCursorPos, GetMessageW, HICON, IDI_APPLICATION, KillTimer,
    LoadIconW, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, PostMessageW,
    PostQuitMessage, RegisterClassW, SetForegroundWindow, SetTimer, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP,
    WM_COMMAND, WM_DESTROY, WM_DEVICECHANGE, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP,
    WM_TIMER, WNDCLASSW,
};
#[cfg(windows)]
use windows::core::PCWSTR;

const WM_TRAYICON: u32 = WM_APP + 1;
const WM_QUIT_DAEMON: u32 = WM_APP + 2;
const TIMER_STATUS_SYNC: usize = 1;

const MENU_OPEN_UI: usize = 1001;
const MENU_TOGGLE_STREAM: usize = 1002;
const MENU_MODE_POWER: usize = 1010;
const MENU_MODE_BALANCED: usize = 1011;
const MENU_MODE_LOW_LATENCY: usize = 1012;
const MENU_TOGGLE_TRANSPORT: usize = 1020;
const MENU_EXIT: usize = 1099;

struct TrayIcons {
    idle: isize,
    streaming: isize,
    sleeping: isize,
}

struct TrayContext {
    state: Arc<Mutex<DaemonState>>,
    ipc_port: u16,
    ui_child: Mutex<Option<Child>>,
    hwnd: Mutex<isize>,
    icons: Mutex<TrayIcons>,
    last_visual_status: AtomicU8,
}

static TRAY_CTX: OnceLock<TrayContext> = OnceLock::new();

pub fn spawn_ui_window(ipc_port: u16) {
    if let Some(ctx) = TRAY_CTX.get() {
        if let Ok(mut guard) = ctx.ui_child.lock() {
            if let Some(child) = guard.as_mut() {
                if matches!(child.try_wait(), Ok(None)) {
                    return;
                }
            }
            if let Ok(exe) = std::env::current_exe() {
                if let Ok(child) = Command::new(exe)
                    .arg("--ui")
                    .arg("--ipc-port")
                    .arg(ipc_port.to_string())
                    .spawn()
                {
                    *guard = Some(child);
                }
            }
        }
    }
}

#[cfg(windows)]
pub fn request_tray_quit() {
    if let Some(ctx) = TRAY_CTX.get() {
        if let Ok(guard) = ctx.hwnd.lock() {
            let raw = *guard;
            if raw != 0 {
                unsafe {
                    let _ = PostMessageW(HWND(raw as *mut _), WM_QUIT_DAEMON, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
}

#[cfg(not(windows))]
pub fn request_tray_quit() {}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
unsafe fn create_colored_speaker_icon(r: u8, g: u8, b: u8) -> HICON {
    const GLYPH: [&str; 16] = [
        "................",
        "......##....#...",
        ".....###.....#..",
        "....####..#...#.",
        "..######...#..#.",
        ".#######...#...#",
        ".#######...#...#",
        ".#######...#...#",
        ".#######...#...#",
        ".#######...#...#",
        ".#######...#...#",
        "..######...#..#.",
        "....####..#...#.",
        ".....###.....#..",
        "......##....#...",
        "................",
    ];

    let mut xor_bits = [0u8; 16 * 16 * 4];
    let mut and_mask = [0xFFu8; 16 * 2];

    for (y, row) in GLYPH.iter().enumerate() {
        for (x, ch) in row.bytes().enumerate() {
            let idx = (y * 16 + x) * 4;
            if ch == b'#' {
                xor_bits[idx] = b;
                xor_bits[idx + 1] = g;
                xor_bits[idx + 2] = r;
                xor_bits[idx + 3] = 0xFF;
                and_mask[y * 2 + (x / 8)] &= !(1 << (7 - (x % 8)));
            }
        }
    }

    unsafe {
        CreateIcon(
            None,
            16,
            16,
            1,
            32,
            and_mask.as_ptr(),
            xor_bits.as_ptr(),
        )
        .unwrap_or_else(|_| LoadIconW(None, IDI_APPLICATION).unwrap_or_default())
    }
}

#[cfg(windows)]
unsafe fn sync_tray_visual(hwnd: HWND) {
    let Some(ctx) = TRAY_CTX.get() else {
        return;
    };
    let status = ctx
        .state
        .lock()
        .ok()
        .map(|g| g.streamer.stats().status)
        .unwrap_or(StreamStatus::Stopped);

    let code = status as u8;
    if ctx.last_visual_status.swap(code, Ordering::Relaxed) == code {
        return;
    }

    let (icon_raw, tip_str) = {
        let icons = ctx.icons.lock().unwrap();
        match status {
            StreamStatus::Streaming => (icons.streaming, "TinySpeaker · 正在推流到手机"),
            StreamStatus::SilenceSleep => (icons.sleeping, "TinySpeaker · 静音休眠（手机 0% 耗电）"),
            StreamStatus::Error => (icons.idle, "TinySpeaker · 连接异常"),
            StreamStatus::Stopped => (icons.idle, "TinySpeaker · 待机中（点击打开面板）"),
        }
    };

    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_TIP,
        hIcon: HICON(icon_raw as *mut _),
        ..Default::default()
    };
    let tip = wide_null(tip_str);
    let len = tip.len().min(nid.szTip.len());
    nid.szTip[..len].copy_from_slice(&tip[..len]);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

#[cfg(windows)]
pub fn run_tray_loop(state: Arc<Mutex<DaemonState>>, ipc_port: u16, open_ui_on_start: bool) {
    let icons = unsafe {
        TrayIcons {
            idle: create_colored_speaker_icon(0x9A, 0x9A, 0x9A).0 as isize,
            streaming: create_colored_speaker_icon(0x3F, 0xB9, 0x50).0 as isize,
            sleeping: create_colored_speaker_icon(0x4C, 0xC2, 0xFF).0 as isize,
        }
    };
    let initial_icon = icons.idle;

    let _ = TRAY_CTX.set(TrayContext {
        state: Arc::clone(&state),
        ipc_port,
        ui_child: Mutex::new(None),
        hwnd: Mutex::new(0),
        icons: Mutex::new(icons),
        last_visual_status: AtomicU8::new(StreamStatus::Stopped as u8),
    });

    // Optional auto-stream on daemon startup (e.g. silent Windows boot via --tray).
    {
        let st = Arc::clone(&state);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1200));
            let mut guard = st.lock().unwrap();
            if !guard.config.auto_stream || guard.streamer.is_running() {
                return;
            }
            if guard.config.usb_prefer && pc_core::setup_usb_adb_tunnel(guard.config.port).is_ok() {
                guard.config.transport = TransportMode::UsbTcp;
            }
            let cfg = guard.config.clone();
            let _ = guard.streamer.start(cfg);
        });
    }

    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name = wide_null("AudioSockTrayClass");

        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(wide_null("AudioSockDaemon").as_ptr()),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        )
        .expect("Failed to create hidden tray window");

        if let Some(ctx) = TRAY_CTX.get() {
            if let Ok(mut guard) = ctx.hwnd.lock() {
                *guard = hwnd.0 as isize;
            }
        }

        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAYICON,
            hIcon: HICON(initial_icon as *mut _),
            ..Default::default()
        };
        let tip = wide_null("TinySpeaker · 待机中（点击打开面板）");
        let len = tip.len().min(nid.szTip.len());
        nid.szTip[..len].copy_from_slice(&tip[..len]);
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);

        // Low-frequency timer only updates tray icon when state changes.
        let _ = SetTimer(hwnd, TIMER_STATUS_SYNC, 800, None);
        pc_core::trim_working_set();

        if open_ui_on_start {
            spawn_ui_window(ipc_port);
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(hwnd, TIMER_STATUS_SYNC);
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        if let Some(ctx) = TRAY_CTX.get() {
            if let Ok(mut child_guard) = ctx.ui_child.lock() {
                if let Some(mut child) = child_guard.take() {
                    let _ = child.kill();
                }
            }
            if let Ok(mut st) = ctx.state.lock() {
                st.streamer.stop();
                st.mic.stop();
            }
            if let Ok(ic) = ctx.icons.lock() {
                let _ = DestroyIcon(HICON(ic.idle as *mut _));
                let _ = DestroyIcon(HICON(ic.streaming as *mut _));
                let _ = DestroyIcon(HICON(ic.sleeping as *mut _));
            }
        }
    }
}

#[cfg(not(windows))]
pub fn run_tray_loop(_state: Arc<Mutex<DaemonState>>, _ipc_port: u16, _open_ui_on_start: bool) {}

fn handle_usb_hotplug_async() {
    let Some(ctx) = TRAY_CTX.get() else {
        return;
    };
    let state = Arc::clone(&ctx.state);
    std::thread::spawn(move || {
        // Brief settle delay after OS USB enumeration event.
        std::thread::sleep(Duration::from_millis(800));
        let (should_upgrade_to_usb, port) = {
            let guard = state.lock().unwrap();
            (
                guard.streamer.is_running()
                    && guard.config.usb_prefer
                    && guard.config.transport == TransportMode::WifiUdp,
                guard.config.port,
            )
        };

        if should_upgrade_to_usb && pc_core::setup_usb_adb_tunnel(port).is_ok() {
            let mut guard = state.lock().unwrap();
            if guard.streamer.is_running() && guard.config.usb_prefer {
                guard.config.transport = TransportMode::UsbTcp;
                guard.config.save_persisted();
                let cfg = guard.config.clone();
                let _ = guard.streamer.start(cfg);
            }
        }
    });
}

#[cfg(windows)]
unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_TIMER => {
                if wparam.0 == TIMER_STATUS_SYNC {
                    sync_tray_visual(hwnd);
                }
                LRESULT(0)
            }
            WM_DEVICECHANGE => {
                // DBT_DEVICEARRIVAL (0x8000) or DBT_DEVNODES_CHANGED (0x0007)
                if wparam.0 == 0x8000 || wparam.0 == 0x0007 {
                    handle_usb_hotplug_async();
                }
                LRESULT(0)
            }
            WM_TRAYICON => {
                let event = (lparam.0 as u32) & 0xFFFF;
                match event {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                        if let Some(ctx) = TRAY_CTX.get() {
                            spawn_ui_window(ctx.ipc_port);
                        }
                    }
                    WM_RBUTTONUP => {
                        show_context_menu(hwnd);
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                let cmd_id = wparam.0 & 0xFFFF;
                if let Some(ctx) = TRAY_CTX.get() {
                    match cmd_id {
                        MENU_OPEN_UI => spawn_ui_window(ctx.ipc_port),
                        MENU_TOGGLE_STREAM => {
                            if let Ok(mut guard) = ctx.state.lock() {
                                if guard.streamer.is_running() {
                                    guard.streamer.stop();
                                    pc_core::trim_working_set();
                                } else {
                                    if guard.config.transport == TransportMode::UsbTcp {
                                        let _ = pc_core::setup_usb_adb_tunnel(guard.config.port);
                                    }
                                    let cfg = guard.config.clone();
                                    let _ = guard.streamer.start(cfg);
                                }
                            }
                            sync_tray_visual(hwnd);
                        }
                        MENU_MODE_POWER | MENU_MODE_BALANCED | MENU_MODE_LOW_LATENCY => {
                            let new_mode = match cmd_id {
                                MENU_MODE_BALANCED => PowerMode::Balanced,
                                MENU_MODE_LOW_LATENCY => PowerMode::LowLatency,
                                _ => PowerMode::PowerSaving,
                            };
                            if let Ok(mut guard) = ctx.state.lock() {
                                guard.config.power_mode = new_mode;
                                guard.config.save_persisted();
                                if guard.streamer.is_running() {
                                    let cfg = guard.config.clone();
                                    let _ = guard.streamer.start(cfg);
                                }
                            }
                        }
                        MENU_TOGGLE_TRANSPORT => {
                            if let Ok(mut guard) = ctx.state.lock() {
                                if guard.config.transport == TransportMode::UsbTcp {
                                    guard.config.transport = TransportMode::WifiUdp;
                                } else if pc_core::setup_usb_adb_tunnel(guard.config.port).is_ok() {
                                    guard.config.transport = TransportMode::UsbTcp;
                                }
                                guard.config.save_persisted();
                                if guard.streamer.is_running() {
                                    let cfg = guard.config.clone();
                                    let _ = guard.streamer.start(cfg);
                                }
                            }
                        }
                        MENU_EXIT => {
                            PostQuitMessage(0);
                        }
                        _ => {}
                    }
                }
                LRESULT(0)
            }
            WM_QUIT_DAEMON | WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(windows)]
unsafe fn show_context_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };

        let (is_streaming, power_mode, transport) = TRAY_CTX
            .get()
            .and_then(|c| c.state.lock().ok())
            .map(|g| {
                (
                    g.streamer.is_running(),
                    g.config.power_mode,
                    g.config.transport,
                )
            })
            .unwrap_or((false, PowerMode::PowerSaving, TransportMode::WifiUdp));

        let open_label = wide_null("打开控制面板");
        let toggle_label = wide_null(if is_streaming {
            "停止推流"
        } else {
            "开始推流"
        });
        let m_power = wide_null("省电听歌 (40ms)");
        let m_bal = wide_null("均衡模式 (20ms)");
        let m_low = wide_null("低延迟 (10ms)");
        let transport_label = wide_null(if transport == TransportMode::UsbTcp {
            "切换到 Wi-Fi 无线模式"
        } else {
            "切换到 USB 有线零耗电模式"
        });
        let exit_label = wide_null("完全退出 TinySpeaker");

        let chk = |cond: bool| {
            MF_STRING
                | if cond {
                    MF_CHECKED
                } else {
                    MF_UNCHECKED
                }
        };

        let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN_UI, PCWSTR(open_label.as_ptr()));
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            MENU_TOGGLE_STREAM,
            PCWSTR(toggle_label.as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            menu,
            chk(power_mode == PowerMode::PowerSaving),
            MENU_MODE_POWER,
            PCWSTR(m_power.as_ptr()),
        );
        let _ = AppendMenuW(
            menu,
            chk(power_mode == PowerMode::Balanced),
            MENU_MODE_BALANCED,
            PCWSTR(m_bal.as_ptr()),
        );
        let _ = AppendMenuW(
            menu,
            chk(power_mode == PowerMode::LowLatency),
            MENU_MODE_LOW_LATENCY,
            PCWSTR(m_low.as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            MENU_TOGGLE_TRANSPORT,
            PCWSTR(transport_label.as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_EXIT, PCWSTR(exit_label.as_ptr()));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
    }
}
