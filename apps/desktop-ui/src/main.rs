#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use serde::Serialize;
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Manager, State};
use tokio::sync::{watch, Mutex};
use velodesk_capture::{has_screen_permission, request_screen_permission};
use velodesk_codec::DecoderDeviceTarget;
use velodesk_host::{
    generate_temp_password, run_host_supervisor, HostConfig, HostRuntimeStatus, LiveHostSettings,
    QualityPreset,
};
use velodesk_input::{has_accessibility_permission, request_accessibility_permission};
use velodesk_protocol::{ChromaFormat, DeviceId, InputEvent, ScalingMode, SpecialAction};
use velodesk_renderer::{HudHitRect, NativeRenderer, RenderSurfaceHandle};
use velodesk_viewer::{
    connect_viewer_with_device, ConnectParams, LiveTelemetry, RemoteDisplayState, ViewerHandle,
};

struct AppState {
    cfg_path: PathBuf,
    cfg: Mutex<HostConfig>,
    temp_password: Mutex<String>,
    settings_tx: watch::Sender<LiveHostSettings>,
    host_status_rx: watch::Receiver<HostRuntimeStatus>,
    active_viewer: Mutex<Option<Arc<ViewerHandle>>>,
    native_renderer: Arc<std::sync::Mutex<Option<NativeRenderer>>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ConnectResultDto {
    native_renderer: bool,
    native_input: bool,
    renderer_name: String,
}

impl AppState {
    async fn broadcast_live_settings(&self) {
        let cfg = self.cfg.lock().await.clone();
        let temp_password = self.temp_password.lock().await.clone();
        let _ = self.settings_tx.send(LiveHostSettings { cfg, temp_password });
    }
}

#[derive(Debug, Serialize)]
struct HostStateDto {
    online: bool,
    active_sessions: u32,
    device_id: String,
    temp_password: String,
    has_permanent_password: bool,
    signaling_url: String,
    stun_server: String,
    quality_preset: QualityPreset,
    screen_permission: bool,
    accessibility_permission: bool,
    os_name: &'static str,
    last_error: Option<String>,
}

#[tauri::command]
async fn get_host_state(state: State<'_, AppState>) -> Result<HostStateDto, String> {
    let cfg = state.cfg.lock().await;
    let status = state.host_status_rx.borrow().clone();
    let temp_pw = state.temp_password.lock().await.clone();
    let dev_id = status
        .device_id
        .or(cfg.device_id)
        .map(|d| d.to_string())
        .unwrap_or_else(|| "正在分配...".into());

    Ok(HostStateDto {
        online: status.online,
        active_sessions: status.active_sessions,
        device_id: dev_id,
        temp_password: temp_pw,
        has_permanent_password: cfg.permanent_verifier().is_some(),
        signaling_url: cfg.signaling_url.clone(),
        stun_server: cfg.stun_server.to_string(),
        quality_preset: cfg.quality_preset,
        screen_permission: has_screen_permission(),
        accessibility_permission: has_accessibility_permission(),
        os_name: std::env::consts::OS,
        last_error: status.last_error,
    })
}

#[tauri::command]
async fn rotate_temp_password(state: State<'_, AppState>) -> Result<String, String> {
    let next = generate_temp_password();
    *state.temp_password.lock().await = next.clone();
    state.broadcast_live_settings().await;
    Ok(next)
}

#[tauri::command]
async fn set_permanent_password(
    state: State<'_, AppState>,
    password: String,
) -> Result<bool, String> {
    let has_pw = {
        let mut cfg = state.cfg.lock().await;
        cfg.set_permanent_password(&password);
        cfg.save(&state.cfg_path).map_err(|e| e.to_string())?;
        cfg.permanent_verifier().is_some()
    };
    state.broadcast_live_settings().await;
    Ok(has_pw)
}

#[tauri::command]
async fn update_server_config(
    state: State<'_, AppState>,
    signaling_url: String,
    stun_server: String,
    quality_preset: QualityPreset,
) -> Result<(), String> {
    let stun_addr: SocketAddr = stun_server
        .parse()
        .map_err(|_| "STUN 地址格式应为 IP:端口 (如 101.132.112.12:3478)".to_string())?;
    {
        let mut cfg = state.cfg.lock().await;
        cfg.signaling_url = signaling_url;
        cfg.stun_server = stun_addr;
        cfg.quality_preset = quality_preset;
        cfg.save(&state.cfg_path).map_err(|e| e.to_string())?;
    }
    state.broadcast_live_settings().await;
    Ok(())
}

#[tauri::command]
async fn request_os_permissions() -> Result<(bool, bool), String> {
    let scr = request_screen_permission();
    let acc = request_accessibility_permission();
    Ok((scr, acc))
}

#[cfg(target_os = "macos")]
fn build_macos_menu(app: &AppHandle, remote_active: bool) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{Menu, PredefinedMenuItem, Submenu};
    if remote_active {
        // Remove Edit/File/Window accelerators (Cmd+C/V/X/A/Z/W/M/H) while controlling a remote
        // desktop so WKWebView receives raw keydown events instead of AppKit intercepting them.
        let about = PredefinedMenuItem::about(app, None, None)?;
        let sep = PredefinedMenuItem::separator(app)?;
        let quit = PredefinedMenuItem::quit(app, None)?;
        let app_menu = Submenu::with_items(app, "VeloDesk", true, &[&about, &sep, &quit])?;
        Menu::with_items(app, &[&app_menu])
    } else {
        // Restore standard macOS Edit menu on the dashboard so Cmd+C/V works inside <input> fields.
        Menu::default(app)
    }
}

#[cfg(target_os = "macos")]
fn set_macos_remote_menu(app: &AppHandle, remote_active: bool) {
    match build_macos_menu(app, remote_active) {
        Ok(menu) => {
            if let Err(e) = app.set_menu(menu) {
                tracing::warn!(error = %e, remote_active, "failed to switch macOS menu");
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, remote_active, "failed to build macOS menu");
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn set_macos_remote_menu(_app: &AppHandle, _remote_active: bool) {}

fn ensure_native_renderer(
    app: &AppHandle,
    slot: &Arc<std::sync::Mutex<Option<NativeRenderer>>>,
) -> Option<(DecoderDeviceTarget, String)> {
    if let Ok(guard) = slot.lock() {
        if let Some(r) = guard.as_ref() {
            return Some((r.decoder_device_target(), r.renderer_name().to_string()));
        }
    }

    let win = app.get_webview_window("main")?;
    let wh = win.window_handle().ok()?;
    let surface_handle = match wh.as_raw() {
        #[cfg(target_os = "macos")]
        RawWindowHandle::AppKit(h) => RenderSurfaceHandle::MacNsView(h.ns_view.as_ptr()),
        #[cfg(target_os = "windows")]
        RawWindowHandle::Win32(h) => RenderSurfaceHandle::WinHwnd(h.hwnd.get()),
        _ => return None,
    };

    // SAFETY: `surface_handle` comes from the live main Tauri window and outlives the renderer
    // (which is detached/dropped on window teardown).
    match unsafe { NativeRenderer::attach(surface_handle) } {
        Ok(renderer) => {
            let target = renderer.decoder_device_target();
            let name = renderer.renderer_name().to_string();
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(renderer);
            }
            Some((target, name))
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "native GPU renderer unavailable; falling back to WebGL2 canvas"
            );
            None
        }
    }
}

fn set_window_transparent_bg(app: &AppHandle, transparent: bool) {
    #[cfg(target_os = "windows")]
    if let Some(win) = app.get_webview_window("main") {
        let color = if transparent {
            tauri::window::Color(0, 0, 0, 0)
        } else {
            tauri::window::Color(246, 246, 244, 255)
        };
        let _ = win.set_background_color(Some(color));
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (app, transparent);
}

#[tauri::command]
async fn connect_remote(
    app: AppHandle,
    state: State<'_, AppState>,
    target_device_id: String,
    password: String,
    on_frame: Channel<InvokeResponseBody>,
) -> Result<ConnectResultDto, String> {
    let target = DeviceId::parse_str(&target_device_id)
        .map_err(|_| "请输入有效的 9 位数字设备码".to_string())?;
    let (signaling_url, stun_server) = {
        let cfg = state.cfg.lock().await;
        (cfg.signaling_url.clone(), cfg.stun_server)
    };

    // Disconnect any prior session cleanly.
    if let Some(prev) = state.active_viewer.lock().await.take() {
        prev.disconnect();
    }

    let native_info = ensure_native_renderer(&app, &state.native_renderer);
    let (decoder_device, use_native, renderer_name) = match native_info {
        Some((dev, name)) => (dev, true, name),
        None => (DecoderDeviceTarget::default(), false, "WebGL2".to_string()),
    };

    let mut handle = connect_viewer_with_device(
        ConnectParams {
            signaling_url,
            stun_server,
            target_device_id: target,
            password,
        },
        decoder_device,
        use_native,
    )
    .await
    .map_err(|e| e.to_string())?;

    let frame_rx = handle
        .take_frame_rx()
        .ok_or_else(|| "frame receiver already taken".to_string())?;
    let cursor_rx = handle.take_cursor_rx();
    let input_tx = handle.input_tx.clone();
    let shared = Arc::new(handle);
    *state.active_viewer.lock().await = Some(shared);
    set_macos_remote_menu(&app, true);

    if use_native {
        set_window_transparent_bg(&app, true);
        if let Ok(guard) = state.native_renderer.lock() {
            if let Some(r) = guard.as_ref() {
                let tx = input_tx.clone();
                r.set_input_callback(Some(Arc::new(move |ev| {
                    let _ = tx.send(ev);
                })));
                r.set_active(true);
            }
        }

        // Dedicated OS present thread: hands zero-copy GPU frames straight from VideoToolbox /
        // D3D11VA into Metal CAMetalLayer / DirectComposition Flip-Discard (0 bytes over Tauri IPC!).
        let renderer_for_frames = state.native_renderer.clone();
        let _ = std::thread::Builder::new()
            .name("velodesk-present".into())
            .spawn(move || {
                let mut frame_rx = frame_rx;
                while let Some(frame) = frame_rx.blocking_recv() {
                    if let Ok(mut guard) = renderer_for_frames.lock() {
                        if let Some(r) = guard.as_mut() {
                            if let Err(e) = r.present(&frame) {
                                tracing::debug!(error = %e, "native GPU present skipped frame");
                            }
                        }
                    }
                }
            });

        // Hardware 0ms OS cursor update loop (NSCursor on macOS, CreateIconIndirect/SetCursor on Windows).
        if let Some(mut cursor_rx) = cursor_rx {
            let renderer_for_cursor = state.native_renderer.clone();
            tokio::spawn(async move {
                while let Some(cursor) = cursor_rx.recv().await {
                    if let Ok(guard) = renderer_for_cursor.lock() {
                        if let Some(r) = guard.as_ref() {
                            r.apply_cursor(&cursor);
                        }
                    }
                }
            });
        }

        tracing::info!(renderer = %renderer_name, "zero-copy native GPU viewer rendering active");
        Ok(ConnectResultDto {
            native_renderer: true,
            native_input: true,
            renderer_name,
        })
    } else {
        // Fallback WebGL2 path if native GPU layer is unavailable.
        tokio::spawn(async move {
            let mut frame_rx = frame_rx;
            while let Some(frame) = frame_rx.recv().await {
                let mut packet = Vec::with_capacity(5 + frame.data.len());
                packet.extend_from_slice(&frame.width.to_be_bytes());
                packet.extend_from_slice(&frame.height.to_be_bytes());
                let fmt_byte = (frame.format as u8) | if frame.full_range { 0x80 } else { 0 };
                packet.push(fmt_byte);
                packet.extend_from_slice(&frame.data);
                if on_frame.send(InvokeResponseBody::Raw(packet)).is_err() {
                    break;
                }
            }
        });
        Ok(ConnectResultDto {
            native_renderer: false,
            native_input: false,
            renderer_name,
        })
    }
}

#[tauri::command]
async fn disconnect_remote(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    if let Some(v) = state.active_viewer.lock().await.take() {
        v.disconnect();
    }
    if let Ok(guard) = state.native_renderer.lock() {
        if let Some(r) = guard.as_ref() {
            r.set_input_callback(None);
            r.set_active(false);
            r.set_vsync_smooth(false);
            r.reset_cursor();
        }
    }
    set_window_transparent_bg(&app, false);
    set_macos_remote_menu(&app, false);
    Ok(())
}

#[tauri::command]
async fn set_cas_sharpness(state: State<'_, AppState>, sharpness: f32) -> Result<(), String> {
    if let Ok(guard) = state.native_renderer.lock() {
        if let Some(r) = guard.as_ref() {
            r.set_cas_sharpness(sharpness);
        }
    }
    Ok(())
}

#[tauri::command]
async fn set_vsync_smooth(state: State<'_, AppState>, smooth: bool) -> Result<(), String> {
    if let Ok(guard) = state.native_renderer.lock() {
        if let Some(r) = guard.as_ref() {
            r.set_vsync_smooth(smooth);
        }
    }
    Ok(())
}

#[tauri::command]
async fn set_hud_bounds(
    state: State<'_, AppState>,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    visible: bool,
) -> Result<(), String> {
    if let Ok(guard) = state.native_renderer.lock() {
        if let Some(r) = guard.as_ref() {
            r.set_hud_rect(HudHitRect {
                x,
                y,
                width,
                height,
                visible,
            });
        }
    }
    Ok(())
}

#[tauri::command]
async fn sync_clipboard_now(state: State<'_, AppState>) -> Result<(), String> {
    if let Some(v) = state.active_viewer.lock().await.as_ref() {
        v.sync_clipboard_now();
    }
    Ok(())
}

#[tauri::command]
async fn get_telemetry(state: State<'_, AppState>) -> Result<LiveTelemetry, String> {
    let guard = state.active_viewer.lock().await;
    if let Some(v) = guard.as_ref() {
        Ok(v.telemetry_rx.borrow().clone())
    } else {
        Ok(LiveTelemetry::default())
    }
}

#[tauri::command]
async fn get_remote_displays(state: State<'_, AppState>) -> Result<RemoteDisplayState, String> {
    let guard = state.active_viewer.lock().await;
    if let Some(v) = guard.as_ref() {
        Ok(v.displays_rx.borrow().clone())
    } else {
        Ok(RemoteDisplayState::default())
    }
}

#[tauri::command]
async fn select_remote_display(state: State<'_, AppState>, display_id: u32) -> Result<(), String> {
    if let Some(v) = state.active_viewer.lock().await.as_ref() {
        v.select_display(display_id);
    }
    Ok(())
}

#[tauri::command]
async fn set_remote_chroma(state: State<'_, AppState>, chroma: String) -> Result<(), String> {
    let fmt = match chroma.as_str() {
        "yuv420" => ChromaFormat::Yuv420,
        "p010" => ChromaFormat::Yuv420P10,
        "yuv422_10" => ChromaFormat::Yuv422P10,
        "yuv444" => ChromaFormat::Yuv444,
        _ => {
            return Err(
                "unknown chroma format (expected yuv420, p010, yuv422_10, or yuv444)".into(),
            )
        }
    };
    if let Some(v) = state.active_viewer.lock().await.as_ref() {
        v.request_chroma(fmt);
    }
    Ok(())
}

#[tauri::command]
async fn update_viewport(
    state: State<'_, AppState>,
    width: u16,
    height: u16,
    scale_factor_x100: u16,
    scaling_mode: String,
    max_fps: u8,
) -> Result<(), String> {
    let mode = match scaling_mode.as_str() {
        "fit" | "fit_viewport" => ScalingMode::FitViewport,
        "native" => ScalingMode::Native,
        _ => return Err("unknown scaling mode (expected fit or native)".into()),
    };
    if let Some(v) = state.active_viewer.lock().await.as_ref() {
        v.update_viewport(width, height, scale_factor_x100, mode, max_fps);
    }
    Ok(())
}

#[tauri::command]
async fn send_mouse_abs(
    state: State<'_, AppState>,
    x_norm: u16,
    y_norm: u16,
) -> Result<(), String> {
    if let Some(v) = state.active_viewer.lock().await.as_ref() {
        let _ = v.input_tx.send(InputEvent::MouseMoveAbs {
            display_id: 0,
            x_norm,
            y_norm,
        });
    }
    Ok(())
}

#[tauri::command]
async fn send_mouse_button(
    state: State<'_, AppState>,
    button: u8,
    pressed: bool,
) -> Result<(), String> {
    if let Some(v) = state.active_viewer.lock().await.as_ref() {
        let _ = v.input_tx.send(InputEvent::MouseButton { button, pressed });
    }
    Ok(())
}

#[tauri::command]
async fn send_mouse_wheel(
    state: State<'_, AppState>,
    dx: i16,
    dy: i16,
    smooth: bool,
) -> Result<(), String> {
    if let Some(v) = state.active_viewer.lock().await.as_ref() {
        let _ = v.input_tx.send(InputEvent::MouseWheel { dx, dy, smooth });
    }
    Ok(())
}

#[tauri::command]
async fn send_key_event(
    state: State<'_, AppState>,
    scancode: u32,
    pressed: bool,
    modifiers: u8,
) -> Result<(), String> {
    if let Some(v) = state.active_viewer.lock().await.as_ref() {
        let _ = v.input_tx.send(InputEvent::Key {
            scancode,
            pressed,
            modifiers,
        });
    }
    Ok(())
}

#[tauri::command]
async fn send_special_action(state: State<'_, AppState>, action: String) -> Result<(), String> {
    let act = match action.as_str() {
        "ctrl_alt_del" => SpecialAction::CtrlAltDel,
        "lock_screen" => SpecialAction::LockScreen,
        "switch_display" => SpecialAction::SwitchDisplay,
        _ => return Err("unknown special action".into()),
    };
    if let Some(v) = state.active_viewer.lock().await.as_ref() {
        let _ = v.input_tx.send(InputEvent::Special { action: act, arg: 0 });
    }
    Ok(())
}

struct TeeLogWriter(Arc<std::sync::Mutex<Option<std::fs::File>>>);

impl std::io::Write for TeeLogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stderr().write_all(buf);
        if let Ok(mut guard) = self.0.lock() {
            if let Some(file) = guard.as_mut() {
                let _ = file.write_all(buf);
                let _ = file.flush();
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = std::io::stderr().flush();
        if let Ok(mut guard) = self.0.lock() {
            if let Some(file) = guard.as_mut() {
                let _ = file.flush();
            }
        }
        Ok(())
    }
}

fn init_logging(cfg_path: &std::path::Path) -> PathBuf {
    let primary_log = cfg_path
        .parent()
        .map(|p| p.join("velodesk.log"))
        .unwrap_or_else(|| PathBuf::from("velodesk.log"));

    let open_log = |p: &std::path::Path| -> Option<std::fs::File> {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let truncate = std::fs::metadata(p).is_ok_and(|m| m.len() > 2 * 1024 * 1024);
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(!truncate)
            .truncate(truncate)
            .open(p)
            .ok()
    };

    let (chosen_path, file) = if let Some(f) = open_log(&primary_log) {
        (primary_log, Some(f))
    } else {
        let fallback = std::env::temp_dir().join("velodesk.log");
        let f = open_log(&fallback);
        (fallback, f)
    };

    let shared = Arc::new(std::sync::Mutex::new(file));
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || TeeLogWriter(shared.clone()))
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();
    chosen_path
}

fn main() {
    let cfg_path = HostConfig::default_config_path();
    let log_path = init_logging(&cfg_path);
    tracing::info!(
        config = %cfg_path.display(),
        log = %log_path.display(),
        version = env!("CARGO_PKG_VERSION"),
        "VeloDesk desktop application starting"
    );

    let cfg = HostConfig::load_or_init(&cfg_path).expect("failed to initialize VeloDesk host config");
    let temp_pw = generate_temp_password();

    let (status_tx, status_rx) = watch::channel(HostRuntimeStatus {
        online: false,
        device_id: cfg.device_id,
        temp_password: temp_pw.clone(),
        active_sessions: 0,
        last_error: None,
    });

    let (settings_tx, settings_rx) = watch::channel(LiveHostSettings {
        cfg: cfg.clone(),
        temp_password: temp_pw.clone(),
    });

    // Spawn the Host Supervisor inside Tauri's async runtime with live settings hot-reload.
    let bg_path = cfg_path.clone();

    tauri::Builder::default()
        .manage(AppState {
            cfg_path,
            cfg: Mutex::new(cfg),
            temp_password: Mutex::new(temp_pw),
            settings_tx,
            host_status_rx: status_rx,
            active_viewer: Mutex::new(None),
            native_renderer: Arc::new(std::sync::Mutex::new(None)),
        })
        .setup(move |_app| {
            tauri::async_runtime::spawn(async move {
                run_host_supervisor(settings_rx, bg_path, Some(status_tx), false).await;
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_host_state,
            rotate_temp_password,
            set_permanent_password,
            update_server_config,
            request_os_permissions,
            connect_remote,
            disconnect_remote,
            set_cas_sharpness,
            set_vsync_smooth,
            set_hud_bounds,
            get_telemetry,
            get_remote_displays,
            select_remote_display,
            set_remote_chroma,
            update_viewport,
            send_mouse_abs,
            send_mouse_button,
            send_mouse_wheel,
            send_key_event,
            send_special_action,
            sync_clipboard_now,
        ])
        .run(tauri::generate_context!())
        .expect("error running VeloDesk desktop application");
}
