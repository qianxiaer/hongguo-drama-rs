use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::Arc;
use parking_lot::Mutex;
use serde_json::json;
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

const DPAPI_PREFIX: &str = "dpapi:";

pub const HOTKEY_ID_BOSS: i32 = 1;
pub const HOTKEY_ID_PASSTHROUGH: i32 = 2;

/// 解析 Electron 风格的全局快捷键字符串（如 CommandOrControl+Shift+T、F8）为 Win32 (modifiers, vk)。
pub fn parse_accelerator(acc: &str) -> Option<(u32, u32)> {
    let trimmed = acc.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = trimmed
        .split('+')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }

    let mut mods: u32 = 0x4000; // MOD_NOREPEAT
    let mut vk: Option<u32> = None;

    for (idx, part) in parts.iter().enumerate() {
        let lower = part.to_ascii_lowercase();
        let is_last = idx + 1 == parts.len();
        if !is_last {
            match lower.as_str() {
                "commandorcontrol" | "cmdorctrl" | "control" | "ctrl" => mods |= 0x0002, // MOD_CONTROL
                "alt" | "option" => mods |= 0x0001,                                   // MOD_ALT
                "shift" => mods |= 0x0004,                                            // MOD_SHIFT
                "command" | "cmd" | "super" | "meta" | "win" => mods |= 0x0008,       // MOD_WIN
                _ => return None,
            }
            continue;
        }
        vk = parse_vk(&lower);
    }

    vk.map(|code| (mods, code))
}

fn parse_vk(token: &str) -> Option<u32> {
    if token.len() == 1 {
        let ch = token.bytes().next()?;
        if ch.is_ascii_alphabetic() {
            return Some(ch.to_ascii_uppercase() as u32);
        }
        if ch.is_ascii_digit() {
            return Some(ch as u32);
        }
    }
    if let Some(rest) = token.strip_prefix('f') {
        if let Ok(n) = rest.parse::<u32>() {
            if (1..=24).contains(&n) {
                return Some(0x70 + (n - 1));
            }
        }
    }
    match token {
        "space" | " " => Some(0x20),
        "tab" => Some(0x09),
        "enter" | "return" => Some(0x0D),
        "escape" | "esc" => Some(0x1B),
        "backspace" => Some(0x08),
        "delete" | "del" => Some(0x2E),
        "insert" | "ins" => Some(0x2D),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" => Some(0x21),
        "pagedown" => Some(0x22),
        "up" => Some(0x26),
        "down" => Some(0x28),
        "left" => Some(0x25),
        "right" => Some(0x27),
        _ => None,
    }
}

/// Windows DPAPI 加密字符串；非 Windows 回退原文。
pub fn dpapi_encrypt(plain: &str) -> String {
    if plain.is_empty() {
        return String::new();
    }
    #[cfg(target_os = "windows")]
    {
        use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Cryptography::{
            CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        };

        unsafe {
            let mut input = CRYPT_INTEGER_BLOB {
                cbData: plain.len() as u32,
                pbData: plain.as_ptr() as *mut u8,
            };
            let mut output = CRYPT_INTEGER_BLOB {
                cbData: 0,
                pbData: std::ptr::null_mut(),
            };
            let ok = CryptProtectData(
                &mut input,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            );
            if ok != 0 && !output.pbData.is_null() {
                let slice = std::slice::from_raw_parts(output.pbData, output.cbData as usize);
                let encoded = format!("{}{}", DPAPI_PREFIX, B64.encode(slice));
                let _ = LocalFree(output.pbData as _);
                return encoded;
            }
        }
    }
    plain.to_string()
}

/// Windows DPAPI 解密（无 dpapi: 前缀视为历史明文无缝兼容）。
pub fn dpapi_decrypt(stored: &str) -> String {
    if stored.is_empty() {
        return String::new();
    }
    let Some(b64_part) = stored.strip_prefix(DPAPI_PREFIX) else {
        return stored.to_string();
    };
    #[cfg(target_os = "windows")]
    {
        use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Cryptography::{
            CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        };

        let Ok(mut cipher) = B64.decode(b64_part) else {
            return String::new();
        };
        unsafe {
            let mut input = CRYPT_INTEGER_BLOB {
                cbData: cipher.len() as u32,
                pbData: cipher.as_mut_ptr(),
            };
            let mut output = CRYPT_INTEGER_BLOB {
                cbData: 0,
                pbData: std::ptr::null_mut(),
            };
            let ok = CryptUnprotectData(
                &mut input,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            );
            if ok != 0 && !output.pbData.is_null() {
                let slice = std::slice::from_raw_parts(output.pbData, output.cbData as usize);
                let plain = String::from_utf8_lossy(slice).into_owned();
                let _ = LocalFree(output.pbData as _);
                return plain;
            }
        }
        String::new()
    }
    #[cfg(not(target_os = "windows"))]
    {
        b64_part.to_string()
    }
}

/// 应用窗口透明度（Windows WS_EX_LAYERED + SetLayeredWindowAttributes）。
pub fn apply_window_opacity(win: &WebviewWindow, opacity: f64) -> Result<(), String> {
    let clamped = opacity.clamp(0.25, 1.0);
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowLongW, SetLayeredWindowAttributes, SetWindowLongW, GWL_EXSTYLE, LWA_ALPHA,
            WS_EX_LAYERED,
        };
        let hwnd = win
            .hwnd()
            .map_err(|e| format!("获取窗口句柄失败: {}", e))?
            .0 as *mut std::ffi::c_void;
        let alpha = (clamped * 255.0).round().clamp(64.0, 255.0) as u8;
        unsafe {
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE);
            if clamped < 0.999 {
                SetWindowLongW(hwnd, GWL_EXSTYLE, ex | (WS_EX_LAYERED as i32));
                if SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA) == 0 {
                    return Err("设置窗口透明度失败".into());
                }
            } else if (ex & (WS_EX_LAYERED as i32)) != 0 {
                let _ = SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
                SetWindowLongW(hwnd, GWL_EXSTYLE, ex & !(WS_EX_LAYERED as i32));
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (win, clamped);
        Ok(())
    }
}

/// 固定线程防休眠管理器（Win32 SetThreadExecutionState 绑定调用线程）。
#[derive(Clone)]
pub struct KeepAwakeManager {
    tx: Arc<Mutex<Option<mpsc::Sender<bool>>>>,
}

impl Default for KeepAwakeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl KeepAwakeManager {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel::<bool>();
        std::thread::Builder::new()
            .name("keep-awake-worker".into())
            .spawn(move || {
                #[cfg(target_os = "windows")]
                {
                    use windows_sys::Win32::System::Power::{
                        SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED,
                        ES_SYSTEM_REQUIRED,
                    };
                    while let Ok(enabled) = rx.recv() {
                        unsafe {
                            if enabled {
                                SetThreadExecutionState(
                                    ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED,
                                );
                            } else {
                                SetThreadExecutionState(ES_CONTINUOUS);
                            }
                        }
                    }
                    unsafe {
                        SetThreadExecutionState(ES_CONTINUOUS);
                    }
                }
                #[cfg(not(target_os = "windows"))]
                {
                    while rx.recv().is_ok() {}
                }
            })
            .ok();
        Self {
            tx: Arc::new(Mutex::new(Some(tx))),
        }
    }

    pub fn set_enabled(&self, enabled: bool) -> bool {
        if let Some(sender) = self.tx.lock().as_ref() {
            return sender.send(enabled).is_ok();
        }
        false
    }
}

enum HotkeyReq {
    Update {
        id: i32,
        accelerator: String,
        reply: mpsc::Sender<Result<bool, String>>,
    },
}

/// Win32 单线程全局快捷键管理器。
#[derive(Clone)]
pub struct HotkeyManager {
    #[cfg(target_os = "windows")]
    thread_id: u32,
    pending: Arc<Mutex<Vec<HotkeyReq>>>,
}

impl HotkeyManager {
    pub fn start(app: AppHandle) -> Self {
        let pending = Arc::new(Mutex::new(Vec::new()));

        #[cfg(target_os = "windows")]
        let thread_id = {
            let (tid_tx, tid_rx) = mpsc::channel::<u32>();
            let pending_for_thread = pending.clone();
            std::thread::Builder::new()
                .name("win32-hotkey-loop".into())
                .spawn(move || {
                    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
                    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
                        RegisterHotKey, UnregisterHotKey,
                    };
                    use windows_sys::Win32::UI::WindowsAndMessaging::{
                        GetMessageW, PeekMessageW, MSG, PM_NOREMOVE, WM_APP, WM_HOTKEY,
                    };

                    const WM_APP_UPDATE: u32 = WM_APP + 1;
                    let mut msg: MSG = unsafe { std::mem::zeroed() };
                    // 预创建 Win32 消息队列后再通知主线程 TID
                    unsafe {
                        PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
                    }
                    let tid = unsafe { GetCurrentThreadId() };
                    let _ = tid_tx.send(tid);

                    let mut registered_ids: HashMap<i32, String> = HashMap::new();
                    let process_pending = |registered: &mut HashMap<i32, String>| {
                        let items: Vec<HotkeyReq> = pending_for_thread.lock().drain(..).collect();
                        for HotkeyReq::Update { id, accelerator, reply } in items {
                            unsafe {
                                UnregisterHotKey(std::ptr::null_mut(), id);
                            }
                            registered.remove(&id);
                            let trimmed = accelerator.trim().to_string();
                            if trimmed.is_empty() {
                                let _ = reply.send(Ok(false));
                                continue;
                            }
                            let Some((mods, vk)) = parse_accelerator(&trimmed) else {
                                let _ = reply.send(Err(format!("不支持的快捷键格式：{}", trimmed)));
                                continue;
                            };
                            let ok = unsafe { RegisterHotKey(std::ptr::null_mut(), id, mods, vk) };
                            if ok != 0 {
                                registered.insert(id, trimmed);
                                let _ = reply.send(Ok(true));
                            } else {
                                let _ = reply.send(Err(format!(
                                    "快捷键 {} 已被其他程序占用，请换一个组合",
                                    trimmed
                                )));
                            }
                        }
                    };

                    loop {
                        process_pending(&mut registered_ids);
                        let ret = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
                        if ret <= 0 {
                            break;
                        }
                        if msg.message == WM_APP_UPDATE {
                            process_pending(&mut registered_ids);
                        } else if msg.message == WM_HOTKEY {
                            let hotkey_id = msg.wParam as i32;
                            handle_hotkey_triggered(&app, hotkey_id);
                        }
                    }

                    for id in registered_ids.keys() {
                        unsafe {
                            UnregisterHotKey(std::ptr::null_mut(), *id);
                        }
                    }
                })
                .ok();
            tid_rx.recv().unwrap_or(0)
        };

        #[cfg(not(target_os = "windows"))]
        {
            let _ = &app;
        }

        Self {
            #[cfg(target_os = "windows")]
            thread_id,
            pending,
        }
    }

    /// 更新或注销指定全局快捷键，返回 `Ok(true)` 表示已注册，`Ok(false)` 表示清空禁用。
    pub fn update_hotkey(&self, id: i32, accelerator: &str) -> Result<bool, String> {
        #[cfg(target_os = "windows")]
        {
            use windows_sys::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_APP};
            if self.thread_id == 0 {
                return Err("快捷键服务未启动".into());
            }
            let (reply_tx, reply_rx) = mpsc::channel();
            let req = HotkeyReq::Update {
                id,
                accelerator: accelerator.to_string(),
                reply: reply_tx,
            };
            self.pending.lock().push(req);
            unsafe {
                PostThreadMessageW(self.thread_id, WM_APP + 1, 0, 0);
            }
            reply_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap_or_else(|_| Err("快捷键更新超时".into()))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (id, accelerator);
            Ok(false)
        }
    }
}

fn handle_hotkey_triggered(app: &AppHandle, hotkey_id: i32) {
    let Some(state) = app.try_state::<crate::commands::AppState>() else {
        return;
    };
    if hotkey_id == HOTKEY_ID_BOSS {
        if let Some(win) = app.get_webview_window("main") {
            let currently_visible = win.is_visible().unwrap_or(true);
            if currently_visible {
                let _ = app.emit("boss-key-state", json!({ "hidden": true }));
                let _ = win.hide();
                if let Some(label) = state.floating_window_label.lock().clone() {
                    if let Some(fwin) = app.get_webview_window(&label) {
                        let _ = fwin.hide();
                    }
                }
            } else {
                let _ = win.show();
                let _ = win.unminimize();
                let _ = win.set_focus();
                if let Some(label) = state.floating_window_label.lock().clone() {
                    if let Some(fwin) = app.get_webview_window(&label) {
                        let _ = fwin.show();
                    }
                }
                let _ = app.emit("boss-key-state", json!({ "hidden": false }));
            }
        }
    } else if hotkey_id == HOTKEY_ID_PASSTHROUGH {
        let next = {
            let mut guard = state.mouse_passthrough.lock();
            *guard = !*guard;
            *guard
        };
        if let Some(win) = app.get_webview_window("main") {
            let _ = win.set_ignore_cursor_events(next);
        }
        let key = state
            .store
            .get_settings()
            .get("mouse_passthrough_key")
            .and_then(|v| v.as_str())
            .unwrap_or("CommandOrControl+Shift+T")
            .to_string();
        let _ = app.emit(
            "mouse-passthrough-state",
            json!({ "enabled": next, "key": key }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_accelerator_supports_electron_modifiers_and_keys() {
        assert_eq!(parse_accelerator("CommandOrControl+Shift+T"), Some((0x4006, b'T' as u32)));
        assert_eq!(parse_accelerator("Control+Alt+Space"), Some((0x4003, 0x20)));
        assert_eq!(parse_accelerator("F8"), Some((0x4000, 0x77)));
        assert_eq!(parse_accelerator("   "), None);
        assert_eq!(parse_accelerator("UnknownMod+T"), None);
    }

    #[test]
    fn dpapi_roundtrip_and_legacy_plaintext_fallback() {
        assert_eq!(dpapi_decrypt("legacy_plain_pw"), "legacy_plain_pw");
        let enc = dpapi_encrypt("my-secret-proxy-pw!");
        assert!(enc.starts_with(DPAPI_PREFIX));
        assert_ne!(enc, "my-secret-proxy-pw!");
        assert_eq!(dpapi_decrypt(&enc), "my-secret-proxy-pw!");
    }
}
