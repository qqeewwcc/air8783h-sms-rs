#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod daemon;
mod desktop;

use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use daemon::{Daemon, RpcFailure};
use desktop::{DesktopState, WallpaperImport};
use serde_json::{json, Value};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder, WindowEvent};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const ERROR_ALREADY_EXISTS: u32 = 183;
static EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);

struct AppState {
    daemon: Arc<Daemon>,
    app: AppHandle,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateMutexW(attributes: *mut c_void, initial_owner: i32, name: *const u16) -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn GetLastError() -> u32;
    fn SetLastError(error: u32);
}

#[link(name = "user32")]
extern "system" {
    fn FindWindowW(class: *const u16, title: *const u16) -> *mut c_void;
    fn ShowWindow(window: *mut c_void, command: i32) -> i32;
    fn SetForegroundWindow(window: *mut c_void) -> i32;
}

struct SingleInstance {
    _handle: *mut c_void,
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        // SAFETY: this handle was returned by CreateMutexW and is owned here.
        unsafe {
            CloseHandle(self._handle);
        }
    }
}

fn wake_existing_instance() {
    let title: Vec<u16> = "Air8783H 短信"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: title is a live NUL-terminated UTF-16 string. A stale or absent
    // window simply means there is nothing to restore.
    unsafe {
        let window = FindWindowW(std::ptr::null(), title.as_ptr());
        if !window.is_null() {
            ShowWindow(window, 9); // SW_RESTORE
            ShowWindow(window, 5); // SW_SHOW
            SetForegroundWindow(window);
        }
    }
}

fn boot_log(message: &str) {
    let dir = desktop::app_home().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("desktop.log"))
    {
        let _ = writeln!(file, "{message}");
    }
}

fn acquire_single_instance() -> Option<SingleInstance> {
    let name: Vec<u16> = "Local\\Air8783H-SMS-UI-v1"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // CreateMutexW only sets ERROR_ALREADY_EXISTS reliably when the thread's
    // previous error is cleared; optimized builds may otherwise inherit 183.
    let handle = unsafe {
        SetLastError(0);
        CreateMutexW(std::ptr::null_mut(), 1, name.as_ptr())
    };
    if handle.is_null() {
        return None;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // SAFETY: the duplicate handle is no longer needed.
        unsafe {
            CloseHandle(handle);
        }
        wake_existing_instance();
        return None;
    }
    Some(SingleInstance { _handle: handle })
}

#[tauri::command]
async fn daemon_call(
    state: State<'_, AppState>,
    method: String,
    params: Option<Value>,
) -> Result<Value, RpcFailure> {
    let daemon = Arc::clone(&state.daemon);
    tauri::async_runtime::spawn_blocking(move || {
        daemon.call(&method, params.unwrap_or_else(|| json!({})))
    })
    .await
    .map_err(|_| RpcFailure {
        code: "BRIDGE_ERROR".to_owned(),
        message: "后台调用线程异常".to_owned(),
        retryable: true,
    })?
}

#[tauri::command]
fn clipboard_write(text: String) -> Result<(), String> {
    desktop::clipboard_write(&text)
}

#[tauri::command]
fn desktop_get_state() -> DesktopState {
    desktop::desktop_state()
}

#[tauri::command]
fn desktop_set_autostart(enabled: bool) -> Result<DesktopState, String> {
    desktop::set_autostart(enabled)
}

#[tauri::command]
fn wallpaper_import() -> Result<WallpaperImport, String> {
    desktop::import_wallpaper()
}

#[tauri::command]
async fn desktop_close_decision(
    state: State<'_, AppState>,
    action: String,
    remember: bool,
) -> Result<(), String> {
    if !matches!(action.as_str(), "minimize" | "exit") {
        return Err("未知的关闭操作".to_owned());
    }
    if remember && (action == "minimize" || action == "exit") {
        let daemon = Arc::clone(&state.daemon);
        let action_for_save = action.clone();
        let saved = tauri::async_runtime::spawn_blocking(move || {
            daemon.call(
                "settings.update",
                json!({"patch": {"closeAction": action_for_save}}),
            )
        })
        .await
        .map_err(|_| "保存关闭偏好失败：后台线程异常".to_owned())?;
        saved.map_err(|error| format!("保存关闭偏好失败：{}", error.message))?;
    }
    if action == "minimize" {
        if let Some(window) = state.app.get_webview_window("main") {
            window.hide().map_err(|_| "无法最小化到托盘".to_owned())?;
        }
        return Ok(());
    }
    if action == "exit" {
        let daemon = Arc::clone(&state.daemon);
        let app = state.app.clone();
        let _ = tauri::async_runtime::spawn_blocking(move || {
            let _ = daemon.call("system.shutdown", json!({}));
            app.exit(0);
        })
        .await;
    }
    Ok(())
}

fn resolve_smsd() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(explicit) = std::env::var("AIR8783H_SMSD_EXE") {
        if !explicit.trim().is_empty() {
            candidates.push(PathBuf::from(explicit));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("smsd.exe"));
            candidates.push(dir.join("resources/smsd.exe"));
        }
    }
    #[cfg(debug_assertions)]
    {
        candidates
            .push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../target/debug/smsd.exe"));
    }
    candidates.into_iter().find(|path| path.is_file())
}

fn ensure_daemon() {
    if std::env::var("AIR8783H_SMSD_NO_SPAWN").ok().as_deref() == Some("1") {
        return;
    }
    match OpenOptions::new()
        .read(true)
        .write(true)
        .open(daemon::pipe_name())
    {
        Ok(_) => return, // already running; the probe connection closes harmlessly
        Err(error) if error.raw_os_error() == Some(231) => return, // ERROR_PIPE_BUSY
        Err(error) if error.raw_os_error() != Some(2) => return, // not simply absent
        Err(_) => {}
    }
    if let Some(executable) = resolve_smsd() {
        let _ = Command::new(executable)
            .arg("guard")
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
}

fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn quit_application(app: &AppHandle) {
    if EXIT_REQUESTED.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Some(state) = app.try_state::<AppState>() {
        let daemon = Arc::clone(&state.daemon);
        let handle = app.clone();
        thread::spawn(move || {
            let _ = daemon.call("system.shutdown", json!({}));
            handle.exit(0);
        });
    }
}

fn build_tray(app: &mut tauri::App) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "tray-show", "显示主窗口", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "tray-quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;
    let mut builder = TrayIconBuilder::with_id("air8783h-tray")
        .tooltip("Air8783H 短信 · 后台接收中")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        })
        .on_menu_event(|app, event| match event.id.as_ref() {
            "tray-show" => show_main(app),
            "tray-quit" => quit_application(app),
            _ => {}
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

fn main() {
    boot_log("main enter");
    let Some(_instance_guard) = acquire_single_instance() else {
        boot_log("single-instance: already running or CreateMutex failed");
        return;
    };
    boot_log("single-instance acquired");
    let autostart_launch = std::env::args().any(|arg| arg == "--autostart");
    let builder = tauri::Builder::default()
        .setup(move |app| {
            boot_log("setup enter");
            #[cfg(debug_assertions)]
            eprintln!("[setup] create webview window");
            let webview_dir = desktop::webview_data_dir();
            std::fs::create_dir_all(&webview_dir)?;
            let window =
                WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                    .title("Air8783H 短信")
                    .inner_size(1120.0, 740.0)
                    .min_inner_size(900.0, 520.0)
                    .resizable(true)
                    .center()
                    .data_directory(webview_dir)
                    .build()?;
            boot_log("setup window created");
            #[cfg(debug_assertions)]
            eprintln!("[setup] window created");
            #[cfg(debug_assertions)]
            eprintln!("[setup] ensure_daemon");
            ensure_daemon();
            boot_log("setup daemon ensured");
            #[cfg(debug_assertions)]
            eprintln!("[setup] start daemon client");
            let handle = app.handle().clone();
            let daemon = Daemon::start(handle.clone());
            app.manage(AppState {
                daemon,
                app: handle,
            });
            #[cfg(debug_assertions)]
            eprintln!("[setup] build tray");
            build_tray(app)?;
            boot_log("setup tray ready");
            #[cfg(debug_assertions)]
            eprintln!("[setup] tray ready");
            if autostart_launch {
                let _ = window.hide();
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let state = window.state::<AppState>();
                match state.daemon.close_action().as_str() {
                    "minimize" => {
                        api.prevent_close();
                        let _ = window.hide();
                    }
                    "exit" => {
                        api.prevent_close();
                        let daemon = Arc::clone(&state.daemon);
                        let app = state.app.clone();
                        thread::spawn(move || {
                            let _ = daemon.call("system.shutdown", json!({}));
                            app.exit(0);
                        });
                    }
                    _ => {
                        api.prevent_close();
                        let _ = window.emit("desktop-close-requested", ());
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            daemon_call,
            clipboard_write,
            desktop_get_state,
            desktop_set_autostart,
            wallpaper_import,
            desktop_close_decision
        ]);
    if let Err(error) = builder.run(tauri::generate_context!()) {
        eprintln!("Air8783H SMS desktop failed: {error}");
    }
}
