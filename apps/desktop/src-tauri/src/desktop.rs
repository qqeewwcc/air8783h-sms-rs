//! Small OS integrations implemented without extra plugin dependencies.

use std::ffi::c_void;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "Air8783HSMS";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopState {
    pub autostart: bool,
    pub autostart_supported: bool,
    pub background_url: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WallpaperImport {
    pub background: String,
    pub url: Option<String>,
    pub canceled: bool,
}

pub fn app_home() -> PathBuf {
    if let Ok(home) = std::env::var("AIR8783H_SMSD_HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home);
        }
    }
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("Air8783H-SMS-RS")
}

pub fn desktop_state() -> DesktopState {
    DesktopState {
        autostart: autostart_enabled().unwrap_or(false),
        autostart_supported: true,
        background_url: current_background_url(),
    }
}

/// Explicit user-writable directory for WebView2's browser cache. It is
/// created before building the window and kept out of the installation folder.
pub fn webview_data_dir() -> PathBuf {
    app_home().join("webview2")
}

pub fn autostart_enabled() -> Result<bool, String> {
    let output = Command::new("reg.exe")
        .args(["query", RUN_KEY, "/v", RUN_VALUE])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|_| "无法查询开机自启动".to_owned())?;
    Ok(output.status.success())
}

pub fn set_autostart(enabled: bool) -> Result<DesktopState, String> {
    if enabled {
        let exe = std::env::current_exe().map_err(|_| "无法定位程序路径".to_owned())?;
        let value = format!("\"{}\" --autostart", exe.display());
        let status = Command::new("reg.exe")
            .args([
                "add", RUN_KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &value, "/f",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|_| "无法修改开机自启动".to_owned())?;
        if !status.success() {
            return Err("系统拒绝了开机自启动设置".to_owned());
        }
    } else {
        let output = Command::new("reg.exe")
            .args(["delete", RUN_KEY, "/v", RUN_VALUE, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|_| "无法修改开机自启动".to_owned())?;
        if !output.status.success() && autostart_enabled().unwrap_or(false) {
            return Err("无法删除开机自启动项".to_owned());
        }
    }
    Ok(desktop_state())
}

fn current_background_url() -> Option<String> {
    let dir = app_home().join("wallpapers");
    let mut entries: Vec<_> = fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_file())
        .collect();
    entries.sort_by_key(|entry| entry.metadata().and_then(|m| m.modified()).ok());
    let latest = entries.last()?.path();
    image_data_url(&latest)
}

fn image_data_url(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > 8 * 1024 * 1024 {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let mime = match path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "bmp" => "image/bmp",
        "webp" => "image/webp",
        _ => return None,
    };
    Some(format!("data:{mime};base64,{}", base64_encode(&bytes)))
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 63) as usize] as char);
        out.push(TABLE[((triple >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn choose_image_file() -> Result<Option<PathBuf>, String> {
    let script = "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); Add-Type -AssemblyName System.Windows.Forms; $d=New-Object System.Windows.Forms.OpenFileDialog; $d.Title='选择短信背景图片'; $d.Filter='图片|*.png;*.jpg;*.jpeg;*.bmp;*.webp|所有文件|*.*'; $d.CheckFileExists=$true; if($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK){[Console]::Out.Write($d.FileName)}";
    let output = Command::new("powershell.exe")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-STA",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|_| "无法打开图片选择窗口".to_owned())?;
    if !output.status.success() {
        return Err("图片选择窗口异常退出".to_owned());
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok((!text.is_empty()).then(|| PathBuf::from(text)))
}

pub fn import_wallpaper() -> Result<WallpaperImport, String> {
    let Some(source) = choose_image_file()? else {
        return Ok(WallpaperImport {
            background: String::new(),
            url: None,
            canceled: true,
        });
    };
    let extension = source
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(extension.as_str(), "png" | "jpg" | "jpeg" | "bmp" | "webp") {
        return Err("仅支持 png、jpg、jpeg、bmp、webp 图片".to_owned());
    }
    let meta = fs::metadata(&source).map_err(|_| "无法读取所选图片".to_owned())?;
    if meta.len() == 0 || meta.len() > 8 * 1024 * 1024 {
        return Err("图片必须大于 0 字节且不超过 8 MiB".to_owned());
    }
    let dir = app_home().join("wallpapers");
    fs::create_dir_all(&dir).map_err(|_| "无法创建壁纸目录".to_owned())?;
    // Keep only one user-imported wallpaper so stale private images are not retained.
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let _ = fs::remove_file(entry.path());
        }
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let name = format!("custom-{stamp}.{extension}");
    let target = dir.join(&name);
    fs::copy(&source, &target).map_err(|_| "无法保存所选图片".to_owned())?;
    let url = image_data_url(&target);
    Ok(WallpaperImport {
        background: name,
        url,
        canceled: false,
    })
}

#[link(name = "user32")]
extern "system" {
    fn OpenClipboard(owner: *mut c_void) -> i32;
    fn EmptyClipboard() -> i32;
    fn SetClipboardData(format: u32, memory: *mut c_void) -> *mut c_void;
    fn CloseClipboard() -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
    fn GlobalLock(memory: *mut c_void) -> *mut c_void;
    fn GlobalUnlock(memory: *mut c_void) -> i32;
    fn GlobalFree(memory: *mut c_void) -> *mut c_void;
}

pub fn clipboard_write(text: &str) -> Result<(), String> {
    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return Err("无法打开系统剪贴板".to_owned());
        }
        if EmptyClipboard() == 0 {
            CloseClipboard();
            return Err("无法清空系统剪贴板".to_owned());
        }
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if memory.is_null() {
            CloseClipboard();
            return Err("剪贴板内存分配失败".to_owned());
        }
        let target = GlobalLock(memory);
        if target.is_null() {
            GlobalFree(memory);
            CloseClipboard();
            return Err("剪贴板内存锁定失败".to_owned());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, target as *mut u8, bytes);
        GlobalUnlock(memory);
        if SetClipboardData(CF_UNICODETEXT, memory).is_null() {
            GlobalFree(memory);
            CloseClipboard();
            return Err("写入系统剪贴板失败".to_owned());
        }
        CloseClipboard();
    }
    Ok(())
}
