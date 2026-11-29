#![windows_subsystem = "windows"]

mod host;

use host::HostBridge;
use serde::Deserialize;
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use tao::{
    dpi::{LogicalPosition, LogicalSize},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    platform::windows::WindowBuilderExtWindows,
    window::{Window, WindowBuilder},
};
use wry::{WebViewBuilder, WebViewBuilderExtWindows};

const WINDOW_W: f64 = 368.0;
const COMPACT_H: f64 = 48.0;
const EXPANDED_H: f64 = 266.0;

const ERROR_ALREADY_EXISTS: u32 = 183;
const SW_RESTORE: i32 = 9;
const MOD_CONTROL: u32 = 0x0002;
const MOD_SHIFT: u32 = 0x0004;
const MOD_NOREPEAT: u32 = 0x4000;
const WM_HOTKEY: u32 = 0x0312;
const VK_MEDIA_NEXT_TRACK: u32 = 0xB0;
const VK_MEDIA_PREV_TRACK: u32 = 0xB1;
const VK_MEDIA_PLAY_PAUSE: u32 = 0xB3;

#[repr(C)]
struct Msg {
    hwnd: *mut core::ffi::c_void,
    message: u32,
    w_param: usize,
    l_param: isize,
    time: u32,
    pt_x: i32,
    pt_y: i32,
}

#[link(name = "urlmon")]
unsafe extern "system" {
    fn URLDownloadToFileW(
        caller: *mut core::ffi::c_void,
        url: *const u16,
        file_name: *const u16,
        reserved: u32,
        callback: *mut core::ffi::c_void,
    ) -> i32;
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateMutexW(
        attrs: *mut core::ffi::c_void,
        initial_owner: i32,
        name: *const u16,
    ) -> *mut core::ffi::c_void;
    fn GetLastError() -> u32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn FindWindowW(class_name: *const u16, window_name: *const u16) -> *mut core::ffi::c_void;
    fn ShowWindow(hwnd: *mut core::ffi::c_void, cmd_show: i32) -> i32;
    fn SetForegroundWindow(hwnd: *mut core::ffi::c_void) -> i32;
    fn RegisterHotKey(
        hwnd: *mut core::ffi::c_void,
        id: i32,
        modifiers: u32,
        vk: u32,
    ) -> i32;
    fn UnregisterHotKey(hwnd: *mut core::ffi::c_void, id: i32) -> i32;
    fn GetMessageW(
        msg: *mut Msg,
        hwnd: *mut core::ffi::c_void,
        filter_min: u32,
        filter_max: u32,
    ) -> i32;
}

enum AppEvent {
    Expand,
    Shrink,
    Drag,
    SnapPos(u8),
    Toggle,
    MediaPlayPause,
    MediaNext,
    MediaPrev,
    HostCall(String),
    HostLine(String),
    Close,
}

#[derive(Deserialize)]
struct JsHostCall {
    #[serde(default)]
    id: Option<String>,
    method: String,
    #[serde(default)]
    params: Value,
}

/// Ensures only one instance runs; focuses the existing window if already open.
fn acquire_single_instance() -> Option<*mut core::ffi::c_void> {
    let mutex_name: Vec<u16> = "Local\\MetroWinDynamicIslandSingleInstance"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let handle = unsafe { CreateMutexW(core::ptr::null_mut(), 0, mutex_name.as_ptr()) };
    if !handle.is_null() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        let title: Vec<u16> = "MetroWin Dynamic Island"
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let hwnd = unsafe { FindWindowW(core::ptr::null(), title.as_ptr()) };
        if !hwnd.is_null() {
            unsafe {
                ShowWindow(hwnd, SW_RESTORE);
                SetForegroundWindow(hwnd);
            }
        }
        return None;
    }
    Some(handle)
}

fn audio_cache_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("MetroWin").join("audio-cache");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn serve_cached_audio(dir: &Path, req: &wry::http::Request<Vec<u8>>) -> wry::http::Response<Vec<u8>> {
    let name = req.uri().path().trim_start_matches('/');
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return wry::http::Response::builder().status(400).body(Vec::new()).unwrap();
    }
    let path = dir.join(name);
    let Ok(mut file) = std::fs::File::open(&path) else {
        return wry::http::Response::builder().status(404).body(Vec::new()).unwrap();
    };
    let Ok(meta) = file.metadata() else {
        return wry::http::Response::builder().status(500).body(Vec::new()).unwrap();
    };
    let total = meta.len();
    let mime = match path.extension().and_then(|e| e.to_str()) {
        Some("webm") => "audio/webm",
        Some("opus") => "audio/ogg",
        Some("mp3") => "audio/mpeg",
        _ => "audio/mp4",
    };

    let range_hdr = req
        .headers()
        .get("range")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("bytes="));

    if let Some(spec) = range_hdr
        && let Some((s, e)) = spec.split_once('-')
        && total > 0
    {
        let start = s.parse::<u64>().unwrap_or(0).min(total - 1);
        let end = if e.is_empty() {
            (start + 1_048_575).min(total - 1)
        } else {
            e.parse::<u64>().unwrap_or(total - 1).min(total - 1)
        };
        let len = (end - start + 1) as usize;
        let mut buf = vec![0u8; len];
        if file.seek(SeekFrom::Start(start)).is_ok() && file.read_exact(&mut buf).is_ok() {
            return wry::http::Response::builder()
                .status(206)
                .header("Content-Type", mime)
                .header("Accept-Ranges", "bytes")
                .header("Content-Range", format!("bytes {start}-{end}/{total}"))
                .header("Content-Length", len.to_string())
                .body(buf)
                .unwrap();
        }
    }

    let mut buf = Vec::with_capacity(total as usize);
    let _ = file.read_to_end(&mut buf);
    wry::http::Response::builder()
        .status(200)
        .header("Content-Type", mime)
        .header("Accept-Ranges", "bytes")
        .header("Content-Length", buf.len().to_string())
        .body(buf)
        .unwrap()
}

fn img_cache_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("MetroWinIsland").join("img-cache");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn cache_key(url: &str) -> String {
    let mut h = DefaultHasher::new();
    url.hash(&mut h);
    format!("{:016x}_{}", h.finish(), url.len())
}

fn decode_query_url(uri: &str) -> Option<String> {
    let query = uri.split_once("?url=")?.1;
    let raw = query.split('&').next()?;
    let mut out = Vec::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn sniff_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        "image/jpeg"
    }
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

// shortcut: img-cache has no LRU eviction; add size-based pruning if disk usage grows
fn fetch_or_load_image(cache_dir: &Path, url: &str) -> Option<Vec<u8>> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return None;
    }
    let key = cache_key(url);
    let path = cache_dir.join(format!("{key}.img"));
    if let Ok(bytes) = std::fs::read(&path)
        && !bytes.is_empty()
    {
        return Some(bytes);
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = cache_dir.join(format!("{key}.{seq}.tmp"));
    let url_w: Vec<u16> = url.encode_utf16().chain(Some(0)).collect();
    let tmp_w: Vec<u16> = tmp.to_string_lossy().encode_utf16().chain(Some(0)).collect();
    let hr = unsafe {
        URLDownloadToFileW(
            core::ptr::null_mut(),
            url_w.as_ptr(),
            tmp_w.as_ptr(),
            0,
            core::ptr::null_mut(),
        )
    };
    if hr == 0
        && let Ok(bytes) = std::fs::read(&tmp)
        && !bytes.is_empty()
    {
        let _ = std::fs::rename(&tmp, &path);
        return Some(bytes);
    }
    let _ = std::fs::remove_file(&tmp);
    None
}

fn snap_to_preset(window: &Window, preset: u8) {
    if let Some(monitor) = window.primary_monitor() {
        let scale = monitor.scale_factor();
        let mon_pos = monitor.position();
        let mon_size = monitor.size().to_logical::<f64>(scale);
        let size = window.inner_size().to_logical::<f64>(scale);
        let mx = mon_pos.x as f64 / scale;
        let my = mon_pos.y as f64 / scale;
        let (x, y) = match preset % 4 {
            0 => (mx + (mon_size.width - WINDOW_W) / 2.0, my + 8.0),                     // Top-Center
            1 => (mx + 12.0, my + 8.0),                                                  // Top-Left
            2 => (mx + mon_size.width - WINDOW_W - 12.0, my + 8.0),                      // Top-Right
            _ => (mx + (mon_size.width - WINDOW_W) / 2.0, my + mon_size.height - size.height - 56.0), // Bottom-Center
        };
        window.set_outer_position(LogicalPosition::new(x, y));
    }
}

fn position_top_center(window: &Window, width: f64, height: f64) {
    window.set_inner_size(LogicalSize::new(width, height));
    snap_to_preset(window, 0);
}

fn spawn_hotkey_listener(proxy: tao::event_loop::EventLoopProxy<AppEvent>) {
    thread::spawn(move || unsafe {
        let _ = RegisterHotKey(
            core::ptr::null_mut(),
            1,
            MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
            b'M' as u32,
        );
        let _ = RegisterHotKey(core::ptr::null_mut(), 2, MOD_NOREPEAT, VK_MEDIA_PLAY_PAUSE);
        let _ = RegisterHotKey(core::ptr::null_mut(), 3, MOD_NOREPEAT, VK_MEDIA_NEXT_TRACK);
        let _ = RegisterHotKey(core::ptr::null_mut(), 4, MOD_NOREPEAT, VK_MEDIA_PREV_TRACK);

        let mut msg = core::mem::zeroed::<Msg>();
        while GetMessageW(&mut msg, core::ptr::null_mut(), 0, 0) > 0 {
            if msg.message == WM_HOTKEY {
                match msg.w_param {
                    1 => {
                        let _ = proxy.send_event(AppEvent::Toggle);
                    }
                    2 => {
                        let _ = proxy.send_event(AppEvent::MediaPlayPause);
                    }
                    3 => {
                        let _ = proxy.send_event(AppEvent::MediaNext);
                    }
                    4 => {
                        let _ = proxy.send_event(AppEvent::MediaPrev);
                    }
                    _ => {}
                }
            }
        }
        for id in 1..=4 {
            UnregisterHotKey(core::ptr::null_mut(), id);
        }
    });
}

fn main() -> wry::Result<()> {
    let Some(_instance_guard) = acquire_single_instance() else {
        return Ok(());
    };

    let event_loop = EventLoopBuilder::<AppEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    spawn_hotkey_listener(proxy.clone());

    let host_proxy = proxy.clone();
    let host_bridge: Option<Arc<HostBridge>> = HostBridge::spawn(move |line| {
        let _ = host_proxy.send_event(AppEvent::HostLine(line));
    });

    if let Some(ref bridge) = host_bridge {
        let _ = bridge.call(None, "system.info", Value::Object(Default::default()));
    }

    let window = WindowBuilder::new()
        .with_title("MetroWin Dynamic Island")
        .with_inner_size(LogicalSize::new(WINDOW_W, COMPACT_H))
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_undecorated_shadow(false)
        .with_always_on_top(true)
        .with_skip_taskbar(true)
        .build(&event_loop)
        .expect("failed to create window");

    position_top_center(&window, WINDOW_W, COMPACT_H);

    let html = include_str!("ui.html");
    let ipc_proxy = proxy.clone();
    let cache_dir = img_cache_dir();
    let acache_dir = audio_cache_dir();
    let webview = WebViewBuilder::new()
        .with_transparent(true)
        .with_asynchronous_custom_protocol("audiocache".into(), move |_id, req, responder| {
            let dir = acache_dir.clone();
            thread::spawn(move || {
                responder.respond(serve_cached_audio(&dir, &req));
            });
        })
        .with_asynchronous_custom_protocol("imgcache".into(), move |_id, req, responder| {
            let uri = req.uri().to_string();
            let dir = cache_dir.clone();
            thread::spawn(move || {
                let resp: wry::http::Response<Vec<u8>> = if let Some(url) = decode_query_url(&uri)
                    && let Some(bytes) = fetch_or_load_image(&dir, &url)
                {
                    let mime = sniff_mime(&bytes);
                    wry::http::Response::builder()
                        .status(200)
                        .header("Content-Type", mime)
                        .header("Cache-Control", "public, max-age=31536000, immutable")
                        .body(bytes)
                        .unwrap()
                } else {
                    wry::http::Response::builder()
                        .status(404)
                        .body(Vec::new())
                        .unwrap()
                };
                responder.respond(resp);
            });
        })
        .with_additional_browser_args(
            "--autoplay-policy=no-user-gesture-required --enable-gpu-rasterization --enable-zero-copy --ignore-gpu-blocklist --enable-accelerated-2d-canvas",
        )
        .with_ipc_handler(move |req| {
            let body = req.body();
            if let Some(payload) = body.strip_prefix("host:") {
                let _ = ipc_proxy.send_event(AppEvent::HostCall(payload.to_string()));
                return;
            }
            if let Some(pos) = body.strip_prefix("snap:") {
                if let Ok(idx) = pos.parse::<u8>() {
                    let _ = ipc_proxy.send_event(AppEvent::SnapPos(idx));
                }
                return;
            }
            match body.as_str() {
                "expand" => {
                    let _ = ipc_proxy.send_event(AppEvent::Expand);
                }
                "shrink" => {
                    let _ = ipc_proxy.send_event(AppEvent::Shrink);
                }
                "drag" => {
                    let _ = ipc_proxy.send_event(AppEvent::Drag);
                }
                "close" => {
                    let _ = ipc_proxy.send_event(AppEvent::Close);
                }
                _ => {}
            }
        })
        .with_html(html)
        .build(&window)?;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(AppEvent::Expand) => {
                window.set_inner_size(LogicalSize::new(WINDOW_W, EXPANDED_H));
                window.set_focus();
            }
            Event::UserEvent(AppEvent::Shrink) => {
                window.set_inner_size(LogicalSize::new(WINDOW_W, COMPACT_H));
            }
            Event::UserEvent(AppEvent::Drag) => {
                let _ = window.drag_window();
            }
            Event::UserEvent(AppEvent::SnapPos(preset)) => {
                snap_to_preset(&window, preset);
            }
            Event::UserEvent(AppEvent::Toggle) => {
                let _ = webview.evaluate_script("window.__diToggle && window.__diToggle()");
            }
            Event::UserEvent(AppEvent::MediaPlayPause) => {
                let _ = webview.evaluate_script("window.__diMedia && window.__diMedia('playpause')");
            }
            Event::UserEvent(AppEvent::MediaNext) => {
                let _ = webview.evaluate_script("window.__diMedia && window.__diMedia('next')");
            }
            Event::UserEvent(AppEvent::MediaPrev) => {
                let _ = webview.evaluate_script("window.__diMedia && window.__diMedia('prev')");
            }
            Event::UserEvent(AppEvent::HostCall(raw)) => {
                if let (Some(bridge), Ok(parsed)) = (&host_bridge, serde_json::from_str::<JsHostCall>(&raw)) {
                    let _ = bridge.call(parsed.id.as_deref(), &parsed.method, parsed.params);
                }
            }
            Event::UserEvent(AppEvent::HostLine(line)) => {
                if let Ok(encoded) = serde_json::to_string(&line) {
                    let script = format!("window.__onHostMessage && window.__onHostMessage({encoded})");
                    let _ = webview.evaluate_script(&script);
                }
            }
            Event::WindowEvent {
                event: WindowEvent::Focused(false),
                ..
            } => {
                let _ = webview.evaluate_script("window.__diCollapse && window.__diCollapse()");
            }
            Event::UserEvent(AppEvent::Close)
            | Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if let Some(ref bridge) = host_bridge {
                    bridge.shutdown();
                }
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imgcache_helpers_decode_and_sniff() {
        let decoded = decode_query_url("http://imgcache.localhost/?url=https%3A%2F%2Fi.ytimg.com%2Fvi%2Fabc%2Fhq.jpg");
        assert_eq!(decoded.as_deref(), Some("https://i.ytimg.com/vi/abc/hq.jpg"));
        assert_eq!(sniff_mime(b"\x89PNG\r\n\x1a\nrest"), "image/png");
        assert_eq!(sniff_mime(b"RIFF\x00\x00\x00\x00WEBP"), "image/webp");
        assert_eq!(sniff_mime(b"\xff\xd8\xff\xe0"), "image/jpeg");
    }
}
