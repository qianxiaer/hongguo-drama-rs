use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use parking_lot::Mutex;
use reqwest::Client;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, LogicalSize, Manager, Size};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

use crate::download::manager::DownloadManager;
use crate::media::ffmpeg;
use crate::media::online_cache::{OnlinePlayManager, PrepareOnlineParams};
use crate::media::proxy_server::{MediaProxyState, StreamSource};
use crate::sources::{self, danmaku, hema, hongguo_app, hongguo_new_dramas, hongguo_web, source_pack, xifan};
use crate::storage::sqlite::SqliteStore;
use crate::storage::watch_history;
use crate::updater::{self, AppUpdater};
use crate::util::{build_http_client, build_loopback_client, command_no_window, sanitize_filename};
use crate::win_platform::{self, HotkeyManager, KeepAwakeManager, HOTKEY_ID_BOSS, HOTKEY_ID_PASSTHROUGH};

#[derive(Clone)]
pub struct AppState {
    pub store: SqliteStore,
    pub proxy: MediaProxyState,
    pub online_play: OnlinePlayManager,
    pub downloader: DownloadManager,
    pub updater: AppUpdater,
    pub client: Arc<Mutex<Client>>,
    pub hotkeys: HotkeyManager,
    pub keep_awake: KeepAwakeManager,
    pub quitting: Arc<std::sync::atomic::AtomicBool>,
    pub merge_tasks: Arc<Mutex<Vec<Value>>>,
    pub window_layout: Arc<Mutex<String>>,
    pub window_zoom: Arc<Mutex<f64>>,
    pub portrait_fitted: Arc<Mutex<bool>>,
    pub always_on_top: Arc<Mutex<bool>>,
    pub window_opacity: Arc<Mutex<f64>>,
    pub stealth_mode: Arc<Mutex<bool>>,
    pub mouse_passthrough: Arc<Mutex<bool>>,
    pub boss_key_registered: Arc<Mutex<bool>>,
    pub passthrough_key_registered: Arc<Mutex<bool>>,
    pub hevc_cache: Arc<Mutex<Value>>,
    pub episode_cache: Arc<Mutex<HashMap<String, Value>>>,
    pub floating_window_label: Arc<Mutex<Option<String>>>,
}

impl AppState {
    pub fn rebuild_http_client(&self) {
        let s = self.store.get_settings();
        let enabled = s.get("proxy_enabled").and_then(|v| v.as_bool()).unwrap_or(false);
        let mode = s.get("proxy_mode").and_then(|v| v.as_str()).unwrap_or("system");
        let host = s.get("proxy_host").and_then(|v| v.as_str()).unwrap_or("");
        let port = s.get("proxy_port").and_then(|v| v.as_u64()).unwrap_or(7890) as u16;
        let user = s.get("proxy_username").and_then(|v| v.as_str()).unwrap_or("");
        let pass = self.store.get_proxy_password();
        if let Ok(c) = build_http_client(enabled, mode, host, port, user, &pass, 20) {
            *self.client.lock() = c.clone();
            self.proxy.set_client(c.clone());
            self.downloader.set_client(c.clone());
            self.updater.set_client(c);
        }
    }

    pub fn client(&self) -> Client {
        self.client.lock().clone()
    }
}

fn source_order_from_settings(settings: &Value) -> Vec<String> {
    settings
        .get("source_order")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_else(|| vec!["app_race".into(), "app".into(), "web".into()])
}

#[tauri::command]
pub fn get_app_info(state: tauri::State<'_, AppState>) -> Value {
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "appName": "红果短剧",
        "brand": "hongguo-drama-rs",
        "platform": "win32",
        "preview": false,
        "dataDir": state.store.app_data_dir.to_string_lossy().into_owned(),
        "configMode": "standard",
    })
}

#[tauri::command]
pub fn get_playback_gpu_state() -> Value {
    json!({ "webgpu": true, "hardwareAcceleration": true })
}

#[tauri::command]
pub fn set_interface_language(state: tauri::State<'_, AppState>, language: String) -> Value {
    let _ = state.store.save_settings(&json!({ "language": language }));
    json!({ "success": true, "language": language })
}

#[tauri::command]
pub fn open_external_url(app: AppHandle, url: String) -> Value {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return json!({ "success": false, "error": "仅支持打开 http/https 链接" });
    }
    match app.opener().open_url(&url, None::<&str>) {
        Ok(_) => json!({ "success": true }),
        Err(e) => json!({ "success": false, "error": e.to_string() }),
    }
}

// ===== 窗口与桌面体验 =====
#[tauri::command]
pub fn get_window_layout(state: tauri::State<'_, AppState>) -> String {
    state.window_layout.lock().clone()
}

#[tauri::command]
pub fn set_window_layout(app: AppHandle, state: tauri::State<'_, AppState>, mode: String) -> Value {
    let normalized = if mode == "portrait" { "portrait" } else { "landscape" };
    *state.window_layout.lock() = normalized.to_string();
    if let Some(win) = app.get_webview_window("main") {
        if normalized == "portrait" {
            let _ = win.set_size(Size::Logical(LogicalSize::new(500.0, 880.0)));
        } else if mode == "landscape" {
            let _ = win.set_size(Size::Logical(LogicalSize::new(1200.0, 800.0)));
        }
    }
    let _ = app.emit("window-layout-changed", normalized);
    json!({ "success": true, "mode": normalized })
}

#[tauri::command]
pub fn get_always_on_top(state: tauri::State<'_, AppState>) -> bool {
    *state.always_on_top.lock()
}

#[tauri::command]
pub fn set_always_on_top(app: AppHandle, state: tauri::State<'_, AppState>, value: bool) -> bool {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.set_always_on_top(value);
    }
    *state.always_on_top.lock() = value;
    value
}

#[tauri::command]
pub fn set_episode_panel_open(_value: bool) -> Value {
    json!({ "success": true })
}

#[tauri::command]
pub fn change_window_zoom(app: AppHandle, state: tauri::State<'_, AppState>, direction: String) -> Value {
    let cur = *state.window_zoom.lock();
    let next = match direction.trim() {
        "in" => cur + 0.1,
        "out" => cur - 0.1,
        "reset" => 1.0,
        other => other.parse::<f64>().unwrap_or(cur),
    };
    let rounded = ((next.clamp(0.5, 2.0)) * 10.0).round() / 10.0;
    if let Some(win) = app.get_webview_window("main") {
        if let Err(e) = win.set_zoom(rounded) {
            return json!({ "success": false, "error": e.to_string() });
        }
    }
    *state.window_zoom.lock() = rounded;
    let _ = state.store.save_settings(&json!({ "ui_zoom": rounded }));
    let _ = app.emit("interface-zoom-changed", json!(rounded));
    json!({ "success": true, "zoom": rounded })
}

#[tauri::command]
pub fn set_stealth_mode(app: AppHandle, state: tauri::State<'_, AppState>, enabled: bool) -> Value {
    *state.stealth_mode.lock() = enabled;
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.set_always_on_top(enabled || *state.always_on_top.lock());
    }
    let st = json!({ "success": true, "enabled": enabled });
    let _ = app.emit("stealth-state", &st);
    st
}

#[tauri::command]
pub fn get_window_opacity(state: tauri::State<'_, AppState>) -> Value {
    json!({ "success": true, "opacity": *state.window_opacity.lock() })
}

#[tauri::command]
pub fn set_window_opacity(app: AppHandle, state: tauri::State<'_, AppState>, value: f64) -> Value {
    let clamped = value.clamp(0.25, 1.0);
    if let Some(win) = app.get_webview_window("main") {
        if let Err(e) = win_platform::apply_window_opacity(&win, clamped) {
            return json!({ "success": false, "error": e });
        }
    }
    *state.window_opacity.lock() = clamped;
    let _ = app.emit("window-opacity-changed", json!({ "opacity": clamped }));
    json!({ "success": true, "opacity": clamped })
}

#[tauri::command]
pub fn get_mouse_passthrough(state: tauri::State<'_, AppState>) -> Value {
    let key = state
        .store
        .get_settings()
        .get("mouse_passthrough_key")
        .and_then(|v| v.as_str())
        .unwrap_or("CommandOrControl+Shift+T")
        .to_string();
    json!({
        "success": true,
        "enabled": *state.mouse_passthrough.lock(),
        "key": key,
        "registered": *state.passthrough_key_registered.lock(),
    })
}

#[tauri::command]
pub fn set_mouse_passthrough(app: AppHandle, state: tauri::State<'_, AppState>, enabled: bool) -> Value {
    *state.mouse_passthrough.lock() = enabled;
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.set_ignore_cursor_events(enabled);
    }
    let key = state
        .store
        .get_settings()
        .get("mouse_passthrough_key")
        .and_then(|v| v.as_str())
        .unwrap_or("CommandOrControl+Shift+T")
        .to_string();
    let st = json!({ "enabled": enabled, "key": key });
    let _ = app.emit("mouse-passthrough-state", &st);
    json!({ "success": true, "enabled": enabled, "key": key })
}

#[tauri::command]
pub fn toggle_mouse_passthrough(app: AppHandle, state: tauri::State<'_, AppState>) -> Value {
    let next = !*state.mouse_passthrough.lock();
    set_mouse_passthrough(app, state, next)
}

#[tauri::command]
pub fn set_mouse_passthrough_key(app: AppHandle, state: tauri::State<'_, AppState>, key: String) -> Value {
    let trimmed = key.trim().to_string();
    match state.hotkeys.update_hotkey(HOTKEY_ID_PASSTHROUGH, &trimmed) {
        Ok(reg) => {
            *state.passthrough_key_registered.lock() = reg;
            let _ = state.store.save_settings(&json!({ "mouse_passthrough_key": trimmed }));
            let enabled = *state.mouse_passthrough.lock();
            let _ = app.emit("mouse-passthrough-state", json!({ "enabled": enabled, "key": trimmed }));
            json!({ "success": true, "key": trimmed, "registered": reg })
        }
        Err(err) => json!({ "success": false, "error": err }),
    }
}

#[tauri::command]
pub fn set_keep_awake(state: tauri::State<'_, AppState>, enabled: bool) -> Value {
    let ok = state.keep_awake.set_enabled(enabled);
    json!({ "success": ok, "enabled": enabled })
}

#[tauri::command]
pub fn get_portrait_fit(state: tauri::State<'_, AppState>) -> Value {
    json!({ "success": true, "fitted": *state.portrait_fitted.lock() })
}

#[tauri::command]
pub fn fit_portrait_window(app: AppHandle, state: tauri::State<'_, AppState>, payload: Option<Value>) -> Value {
    let restore = payload
        .as_ref()
        .and_then(|p| p.get("restore"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if restore {
        *state.portrait_fitted.lock() = false;
        *state.window_layout.lock() = "landscape".to_string();
        if let Some(win) = app.get_webview_window("main") {
            let _ = win.set_size(Size::Logical(LogicalSize::new(1200.0, 800.0)));
        }
        let _ = app.emit("portrait-fit-state", json!({ "fitted": false }));
        let _ = app.emit("window-layout-changed", "landscape");
        return json!({ "success": true, "fitted": false });
    }

    let vw = payload
        .as_ref()
        .and_then(|p| p.get("videoWidth"))
        .and_then(|v| v.as_f64())
        .filter(|&w| w.is_finite() && w > 0.0)
        .unwrap_or(9.0);
    let vh = payload
        .as_ref()
        .and_then(|p| p.get("videoHeight"))
        .and_then(|v| v.as_f64())
        .filter(|&h| h.is_finite() && h > 0.0)
        .unwrap_or(16.0);
    let ratio = (vw / vh).clamp(0.4, 2.0);
    let target_h = 860.0_f64;
    let target_w = (target_h * ratio).clamp(420.0, 960.0);

    *state.portrait_fitted.lock() = true;
    *state.window_layout.lock() = "portrait".to_string();
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.set_size(Size::Logical(LogicalSize::new(target_w.round(), target_h.round())));
    }
    let _ = app.emit("portrait-fit-state", json!({ "fitted": true }));
    let _ = app.emit("window-layout-changed", "portrait");
    json!({ "success": true, "fitted": true })
}

#[tauri::command]
pub fn save_video_screenshot(state: tauri::State<'_, AppState>, payload: Value) -> Value {
    let Some(data_url) = payload.get("dataUrl").and_then(|v| v.as_str()) else {
        return json!({ "success": false, "error": "缺少截图数据" });
    };
    let b64_part = data_url.split(',').nth(1).unwrap_or(data_url);
    let Ok(bytes) = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64_part) else {
        return json!({ "success": false, "error": "截图解码失败" });
    };
    let settings = state.store.get_settings();
    let base_dir = settings
        .get("root")
        .or_else(|| settings.get("download_dir"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(state.store.default_download_dir()));
    let dir = base_dir.join("screenshots");
    if let Err(e) = fs::create_dir_all(&dir) {
        return json!({ "success": false, "error": e.to_string() });
    }
    let series_title = payload
        .get("seriesTitle")
        .and_then(|v| v.as_str())
        .map(sanitize_filename)
        .unwrap_or_default();
    let vid_index = payload.get("vidIndex").and_then(|v| v.as_i64()).unwrap_or(0);
    let ts = chrono::Utc::now().timestamp_millis();
    let file_name = if series_title.is_empty() {
        format!("shot_{}.png", ts)
    } else if vid_index > 0 {
        format!("{}_第{:03}集_{}.png", series_title, vid_index, ts)
    } else {
        format!("{}_{}.png", series_title, ts)
    };
    let file = dir.join(&file_name);
    match fs::write(&file, bytes) {
        Ok(_) => json!({
            "success": true,
            "filePath": file.to_string_lossy().into_owned(),
            "fileName": file_name,
        }),
        Err(e) => json!({ "success": false, "error": e.to_string() }),
    }
}

#[tauri::command]
pub fn hide_to_tray(app: AppHandle) -> Value {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.hide();
    }
    json!({ "success": true })
}

#[tauri::command]
pub fn set_floating_player_aspect_ratio(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    width: f64,
    height: f64,
) -> Value {
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return json!({ "success": false });
    }
    let ratio = (width / height).clamp(0.1, 10.0);
    let Some(label) = state.floating_window_label.lock().clone() else {
        return json!({ "success": false });
    };
    let Some(win) = app.get_webview_window(&label) else {
        return json!({ "success": false });
    };
    let scale = win.scale_factor().unwrap_or(1.0).max(0.5);
    let (cur_w, cur_h) = match win.inner_size() {
        Ok(sz) if sz.width > 0 && sz.height > 0 => (sz.width as f64 / scale, sz.height as f64 / scale),
        _ => (420.0, 740.0),
    };
    let area = (cur_w * cur_h).clamp(180.0 * 120.0, 720.0 * 860.0);
    let mut target_h = (area / ratio).sqrt().clamp(120.0, 860.0);
    let mut target_w = (target_h * ratio).clamp(180.0, 720.0);
    target_h = (target_w / ratio).clamp(120.0, 860.0);
    target_w = (target_h * ratio).clamp(180.0, 720.0);
    let _ = win.set_size(Size::Logical(LogicalSize::new(target_w.round(), target_h.round())));
    json!({ "success": true, "width": target_w.round(), "height": target_h.round() })
}

#[tauri::command]
pub fn get_boss_key_state(state: tauri::State<'_, AppState>) -> Value {
    let s = state.store.get_settings();
    let key = s.get("boss_key").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let enabled = s.get("boss_key_enabled").and_then(|v| v.as_bool()).unwrap_or(false) && !key.is_empty();
    let registered = *state.boss_key_registered.lock();
    json!({
        "success": true,
        "key": key,
        "accelerator": key,
        "enabled": enabled,
        "registered": registered,
        "error": "",
    })
}

#[tauri::command]
pub fn set_boss_key(app: AppHandle, state: tauri::State<'_, AppState>, value: Value) -> Value {
    let (enabled, accelerator) = match value {
        Value::Object(map) => {
            let acc = map
                .get("accelerator")
                .or_else(|| map.get("key"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let en = map.get("enabled").and_then(|v| v.as_bool()).unwrap_or(!acc.is_empty());
            (en, acc)
        }
        Value::String(s) => {
            let acc = s.trim().to_string();
            (!acc.is_empty(), acc)
        }
        _ => (false, String::new()),
    };

    if enabled && accelerator.is_empty() {
        return json!({ "success": false, "error": "请先录入老板键组合键" });
    }

    let reg_target = if enabled { accelerator.as_str() } else { "" };
    match state.hotkeys.update_hotkey(HOTKEY_ID_BOSS, reg_target) {
        Ok(reg) => {
            *state.boss_key_registered.lock() = reg;
            let _ = state.store.save_settings(&json!({
                "boss_key": accelerator,
                "boss_key_enabled": enabled,
            }));
            let st = json!({
                "success": true,
                "key": accelerator,
                "accelerator": accelerator,
                "enabled": enabled,
                "registered": reg,
            });
            let _ = app.emit("boss-key-state", &st);
            st
        }
        Err(err) => json!({ "success": false, "error": err }),
    }
}

// ===== 发现、榜单、搜索与剧集解析 =====
#[tauri::command]
pub fn browse_categories() -> Value {
    hongguo_web::browse_categories()
}

#[tauri::command]
pub fn get_media_sources(state: tauri::State<'_, AppState>) -> Value {
    sources::builtin_media_sources(&state.store.get_settings())
}

#[tauri::command]
pub fn set_builtin_source_enabled(app: AppHandle, state: tauri::State<'_, AppState>, id: String, enabled: bool) -> Value {
    let mut flags = state
        .store
        .get_settings()
        .get("builtin_sources")
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    flags.insert(id, json!(enabled));
    let _ = state.store.save_settings(&json!({ "builtin_sources": Value::Object(flags) }));
    let _ = app.emit("media-sources-changed", json!({}));
    get_media_sources(state)
}

#[tauri::command]
pub async fn browse_list(state: tauri::State<'_, AppState>, options: Option<Value>) -> Result<Value, String> {
    let opts = options.unwrap_or_else(|| json!({}));
    let source = opts.get("source").and_then(|v| v.as_str()).unwrap_or("hongguo");
    let category = opts.get("category").and_then(|v| v.as_str()).unwrap_or("real-drama");
    let genre = opts.get("genre").and_then(|v| v.as_str()).unwrap_or("");
    let page = opts.get("page").and_then(|v| v.as_i64()).unwrap_or(1);
    let force_refresh = opts.get("forceRefresh").and_then(|v| v.as_bool()).unwrap_or(false);
    let client = state.client();

    let res = match source {
        "xifan" => xifan::browse_list(&client, genre, page, force_refresh).await,
        "hema" => hema::browse_list(&client, genre, page, force_refresh).await,
        _ => hongguo_web::browse_list(&client, category, genre, page, force_refresh).await,
    };
    Ok(res)
}

#[tauri::command]
pub async fn new_dramas_recommend(state: tauri::State<'_, AppState>, options: Option<Value>) -> Result<Value, String> {
    let opts = options.unwrap_or_else(|| json!({}));
    Ok(hongguo_new_dramas::fetch_new_drama_recommendations(&state.client(), &opts).await)
}

#[tauri::command]
pub async fn new_dramas_calendar(state: tauri::State<'_, AppState>, options: Option<Value>) -> Result<Value, String> {
    let opts = options.unwrap_or_else(|| json!({}));
    Ok(hongguo_new_dramas::fetch_new_drama_calendar(&state.client(), &opts).await)
}

#[tauri::command]
pub async fn new_dramas_reservations(state: tauri::State<'_, AppState>, options: Option<Value>) -> Result<Value, String> {
    let opts = options.unwrap_or_else(|| json!({}));
    Ok(hongguo_new_dramas::fetch_new_drama_reservations(&state.client(), &opts).await)
}

#[tauri::command]
pub async fn search_series(state: tauri::State<'_, AppState>, keyword: String, options: Option<Value>) -> Result<Value, String> {
    let opts = options.unwrap_or_else(|| json!({}));
    let source = opts.get("source").and_then(|v| v.as_str()).unwrap_or("hongguo");
    let page = opts.get("page").and_then(|v| v.as_i64()).unwrap_or(1);
    let channel = opts.get("channel").and_then(|v| v.as_str()).unwrap_or("");
    let cursor = opts.get("cursor");
    let client = state.client();

    let search_hongguo = || async {
        if channel == "web" {
            return hongguo_web::search(&client, &keyword, page).await;
        }
        match hongguo_app::search_app(&client, &keyword, page, cursor).await {
            Ok(mut app_res) => {
                let mut merged = app_res.get("results").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                let mut seen: std::collections::HashSet<String> = merged
                    .iter()
                    .filter_map(|x| x.get("series_id").and_then(|s| s.as_str()).map(String::from))
                    .collect();
                let mut has_more = app_res.get("hasMore").and_then(|v| v.as_bool()).unwrap_or(false);
                let mut cur_cursor = app_res.get("cursor").cloned();
                let mut cur_page = page;

                // 首次搜索（第 1 页且无游标）若首屏返回不足 20 条，自动往后翻最多 2 页，对齐原版一次展现多部与续季结果
                if page == 1 && cursor.is_none() {
                    while merged.len() < 25 && has_more && cur_page < 3 {
                        cur_page += 1;
                        match hongguo_app::search_app(&client, &keyword, cur_page, cur_cursor.as_ref()).await {
                            Ok(next_res) => {
                                if let Some(arr) = next_res.get("results").and_then(|v| v.as_array()) {
                                    for item in arr {
                                        if let Some(sid) = item.get("series_id").and_then(|s| s.as_str()) {
                                            if seen.insert(sid.to_string()) {
                                                merged.push(item.clone());
                                            }
                                        }
                                    }
                                }
                                has_more = next_res.get("hasMore").and_then(|v| v.as_bool()).unwrap_or(false);
                                cur_cursor = next_res.get("cursor").cloned();
                            }
                            Err(_) => break,
                        }
                    }
                    if let Some(obj) = app_res.as_object_mut() {
                        obj.insert("results".into(), Value::Array(merged.clone()));
                        obj.insert("hasMore".into(), json!(has_more));
                        obj.insert("page".into(), json!(cur_page));
                        obj.insert("nextPage".into(), if has_more { json!(cur_page + 1) } else { Value::Null });
                        if let Some(c) = cur_cursor {
                            obj.insert("cursor".into(), c);
                        }
                    }
                }

                if !merged.is_empty() {
                    return app_res;
                }
                let web_res = hongguo_web::search(&client, &keyword, page).await;
                if web_res.get("success").and_then(|v| v.as_bool()) == Some(true) {
                    web_res
                } else {
                    app_res
                }
            }
            Err(_) => hongguo_web::search(&client, &keyword, page).await,
        }
    };

    let res = match source {
        "xifan" => xifan::search(&client, &keyword, page).await,
        "hema" => hema::search(&client, &keyword, page).await,
        "all" => {
            let (hg, xf, hm) = tokio::join!(
                search_hongguo(),
                xifan::search(&client, &keyword, page),
                hema::search(&client, &keyword, page),
            );
            let mut merged = Vec::new();
            for r in [&hg, &xf, &hm] {
                if let Some(arr) = r.get("results").and_then(|v| v.as_array()) {
                    merged.extend(arr.clone());
                }
            }
            json!({
                "success": !merged.is_empty() || hg.get("success").and_then(|v| v.as_bool()) == Some(true),
                "results": merged,
                "page": page,
                "hasMore": false,
            })
        }
        _ => search_hongguo().await,
    };
    Ok(res)
}

#[tauri::command]
pub async fn search_series_more(state: tauri::State<'_, AppState>, keyword: String, options: Option<Value>) -> Result<Value, String> {
    search_series(state, keyword, options).await
}

#[tauri::command]
pub async fn search_suggest(_keyword: String) -> Result<Value, String> {
    Ok(json!({ "success": true, "items": [] }))
}

#[tauri::command]
pub async fn resolve_share_link(state: tauri::State<'_, AppState>, text: String) -> Result<Value, String> {
    match hongguo_web::resolve_share_url(&state.client(), &text).await {
        Ok(sid) => Ok(json!({ "success": true, "seriesId": sid, "series_id": sid })),
        Err(e) => Ok(json!({ "success": false, "error": e.to_string() })),
    }
}

#[tauri::command]
pub fn generate_share_link(payload: Value) -> Value {
    let sid = payload.get("seriesId").or_else(|| payload.get("series_id")).and_then(|v| v.as_str()).unwrap_or("");
    let url = if sid.starts_with("hema:") {
        format!("https://www.kuaikaw.cn/drama/{}", sid.trim_start_matches("hema:"))
    } else {
        format!("https://hongguoduanju.com/detail?series_id={}", sid)
    };
    json!({ "success": true, "url": url })
}

const COMMENTS_NOTICE: &str = "官网仅提供本集部分评论，暂未提供可用的公开翻页接口；更多评论请到红果短剧 App 查看。";

fn is_valid_hg_id(s: &str) -> bool {
    (6..=30).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

#[tauri::command]
pub async fn find_series_sequels(
    state: tauri::State<'_, AppState>,
    series_id: String,
    options: Option<Value>,
) -> Result<Value, String> {
    let opts = options.unwrap_or_else(|| json!({}));
    let local_only = opts.get("localOnly").and_then(|v| v.as_bool()).unwrap_or(false);
    let direction = opts.get("direction").and_then(|v| v.as_str()).unwrap_or("next");
    let is_prev = direction == "prev";

    let mut title = state
        .episode_cache
        .lock()
        .get(&series_id)
        .and_then(|d| d.get("series_title").and_then(|v| v.as_str()).map(String::from))
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            state
                .store
                .get_kv("library_series")
                .and_then(|lib| lib.get(&series_id).and_then(|d| d.get("series_title")).and_then(|v| v.as_str()).map(String::from))
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            state
                .store
                .get_progress(&series_id)
                .and_then(|p| p.get("series_title").and_then(|v| v.as_str()).map(String::from))
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_default();

    if title.is_empty() && !local_only {
        if let Ok(detail) = sources::fetch_episode_list_unified(&state.client(), &series_id).await {
            if let Some(t) = detail.get("series_title").and_then(|v| v.as_str()) {
                title = t.to_string();
            }
        }
    }
    if title.is_empty() {
        return Ok(json!({ "success": true, "results": [], "atFirstSeason": false }));
    }

    let mut pool: Vec<Value> = collect_series_map(&state)
        .into_iter()
        .map(|(sid, d)| {
            json!({
                "series_id": sid,
                "series_title": d.get("series_title").and_then(|v| v.as_str()).unwrap_or(""),
            })
        })
        .collect();
    for p in state.store.list_progress(200) {
        if let (Some(sid), Some(t)) = (
            p.get("series_id").and_then(|v| v.as_str()),
            p.get("series_title").and_then(|v| v.as_str()),
        ) {
            pool.push(json!({ "series_id": sid, "series_title": t }));
        }
    }

    let (local_results, at_first_season) = if is_prev {
        watch_history::find_prequels(&series_id, &title, &pool)
    } else {
        (watch_history::find_sequels(&series_id, &title, &pool, 0), false)
    };

    if local_only || (is_prev && at_first_season) {
        return Ok(json!({
            "success": true,
            "results": local_results,
            "atFirstSeason": at_first_season,
            "partial": false,
        }));
    }

    match search_sequel_candidates(&state.client(), &series_id, &title).await {
        Ok(online) => {
            pool.extend(online);
            let (results, first) = if is_prev {
                watch_history::find_prequels(&series_id, &title, &pool)
            } else {
                (watch_history::find_sequels(&series_id, &title, &pool, 0), false)
            };
            Ok(json!({
                "success": true,
                "results": results,
                "atFirstSeason": first,
                "partial": false,
            }))
        }
        Err(err) => Ok(json!({
            "success": !local_results.is_empty(),
            "results": local_results,
            "atFirstSeason": false,
            "partial": !local_results.is_empty(),
            "error": err,
        })),
    }
}

#[tauri::command]
pub async fn search_resolve(state: tauri::State<'_, AppState>, series_id: String, _options: Option<Value>) -> Result<Value, String> {
    match sources::fetch_episode_list_unified(&state.client(), &series_id).await {
        Ok(mut detail) => {
            normalize_item_covers(&mut detail);
            state.episode_cache.lock().insert(series_id.clone(), detail.clone());
            upsert_library_series(&state.store, &series_id, &detail);
            Ok(json!({
                "success": true,
                "data": detail,
                "series": detail,
                "episodes": detail.get("episodes").cloned().unwrap_or(json!([]))
            }))
        }
        Err(e) => Ok(json!({ "success": false, "error": e.to_string() })),
    }
}

#[tauri::command]
pub async fn hongguo_resolve(state: tauri::State<'_, AppState>, input: String) -> Result<Value, String> {
    let sid = match hongguo_web::resolve_share_url(&state.client(), &input).await {
        Ok(s) => s,
        Err(e) => return Ok(json!({ "success": false, "error": e.to_string() })),
    };
    search_resolve(state, sid, None).await
}

#[tauri::command]
pub async fn play_series(app: AppHandle, state: tauri::State<'_, AppState>, payload: Value) -> Result<Value, String> {
    let sid = payload
        .get("seriesId")
        .or_else(|| payload.get("series_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if sid.is_empty() {
        return Ok(json!({ "success": false, "error": "缺少剧集 ID" }));
    }
    let need_resolve = match state.episode_cache.lock().get(&sid).cloned() {
        Some(cached) => is_incomplete_episode_cache(&cached),
        None => true,
    };
    if need_resolve {
        let resolved = search_resolve(state.clone(), sid.clone(), None).await?;
        if resolved.get("success").and_then(|v| v.as_bool()) != Some(true) {
            return Ok(json!({
                "success": false,
                "code": "SERIES_NOT_FOUND",
                "error": resolved.get("error").and_then(|v| v.as_str()).unwrap_or("加载剧集失败"),
            }));
        }
    }
    let _ = app.emit("navigate", json!({ "page": "player", "payload": payload }));
    Ok(json!({ "success": true }))
}

#[tauri::command]
pub async fn get_public_details(state: tauri::State<'_, AppState>, series_id: String, vid: Option<String>) -> Result<Value, String> {
    if sources::source_kind_of(&series_id) != "hongguo" {
        return Ok(json!({ "success": true, "series_id": series_id, "reviews": { "total": 0, "items": [] } }));
    }
    Ok(hongguo_web::fetch_public_details(&state.client(), &series_id, vid.as_deref().unwrap_or("")).await)
}

#[tauri::command]
pub async fn get_episode_comments(state: tauri::State<'_, AppState>, options: Option<Value>) -> Result<Value, String> {
    use sha2::{Digest, Sha256};

    let Some(opts) = options.filter(|v| v.is_object()) else {
        return Ok(json!({ "success": false, "error": "评论请求无效" }));
    };
    let series_id = opts.get("seriesId").or_else(|| opts.get("series_id")).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let episode_id = opts.get("episodeId").or_else(|| opts.get("episode_id")).or_else(|| opts.get("vid")).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let limit = opts.get("limit").and_then(|v| v.as_i64()).unwrap_or(30);
    let cursor = opts.get("cursor");

    if !is_valid_hg_id(&series_id) || !is_valid_hg_id(&episode_id) || !(1..=30).contains(&limit) {
        return Ok(json!({ "success": false, "error": "评论请求编号或条数无效" }));
    }
    if let Some(c) = cursor {
        if !c.is_null() {
            return Ok(json!({ "success": false, "source_limited": true, "error": COMMENTS_NOTICE }));
        }
    }

    let details = hongguo_web::fetch_public_details(&state.client(), &series_id, &episode_id).await;
    if details.get("success").and_then(|v| v.as_bool()) != Some(true) {
        return Ok(details);
    }

    let reviews = details
        .pointer("/episode_reviews/items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    let mut items = Vec::new();
    for rev in reviews {
        let content = rev.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if content.trim().is_empty() {
            continue;
        }
        let author = rev.get("author").cloned().unwrap_or(Value::String(String::new()));
        let created = rev.get("created_at").cloned().unwrap_or(Value::Null);
        let sig_json = serde_json::to_string(&json!([series_id, episode_id, author, created, content])).unwrap_or_default();
        let id = hex::encode(Sha256::digest(sig_json.as_bytes()));
        if !seen.insert(id.clone()) {
            continue;
        }
        items.push(json!({ "id": id, "content": content }));
        if items.len() >= limit as usize {
            break;
        }
    }

    let total = details
        .pointer("/episode_reviews/total")
        .cloned()
        .unwrap_or(Value::Null);
    Ok(json!({
        "success": true,
        "series_id": series_id,
        "episode_id": episode_id,
        "items": items,
        "next_cursor": Value::Null,
        "has_more": false,
        "total": total,
        "source_limited": true,
        "notice": COMMENTS_NOTICE,
    }))
}

#[tauri::command]
pub async fn get_episode_danmaku(state: tauri::State<'_, AppState>, options: Option<Value>) -> Result<Value, String> {
    let opts = options.unwrap_or_else(|| json!({}));
    let series_id = opts.get("seriesId").or_else(|| opts.get("series_id")).and_then(|v| v.as_str()).unwrap_or("");
    let vid = opts.get("vid").or_else(|| opts.get("episodeId")).or_else(|| opts.get("episode_id")).and_then(|v| v.as_str()).unwrap_or("");
    let limit = opts.get("limit").and_then(|v| v.as_u64()).unwrap_or(3000) as usize;
    let fresh = opts.get("fresh").and_then(|v| v.as_bool()).unwrap_or(false);
    Ok(danmaku::fetch_danmaku(&state.client(), &state.store, series_id, vid, limit, fresh).await)
}

fn normalize_item_covers(val: &mut Value) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    if let Some(raw_cover) = obj.get("cover").and_then(|v| v.as_str()).map(String::from) {
        obj.insert("cover".into(), json!(hongguo_web::normalize_cover_url(&raw_cover)));
    }
    if let Some(eps) = obj.get_mut("episodes").and_then(|v| v.as_array_mut()) {
        for ep in eps.iter_mut() {
            if let Some(ep_obj) = ep.as_object_mut() {
                if let Some(raw_ep_cover) = ep_obj.get("cover").and_then(|v| v.as_str()).map(String::from) {
                    ep_obj.insert("cover".into(), json!(hongguo_web::normalize_cover_url(&raw_ep_cover)));
                }
            }
        }
    }
}

fn upsert_library_series(store: &SqliteStore, series_id: &str, detail: &Value) {
    let mut normalized = detail.clone();
    normalize_item_covers(&mut normalized);
    let mut series_map = store
        .get_kv("library_series")
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    if let (Some(existing), Some(new_obj)) = (series_map.get(series_id).and_then(|v| v.as_object()), normalized.as_object_mut()) {
        for k in ["rating", "heat", "favorite_count", "play_count"] {
            if !new_obj.contains_key(k) {
                if let Some(val) = existing.get(k).filter(|v| !v.is_null()) {
                    new_obj.insert(k.into(), val.clone());
                }
            }
        }
    }
    series_map.insert(series_id.to_string(), normalized);
    let _ = store.set_kv("library_series", &Value::Object(series_map));
}

fn collect_series_map(state: &AppState) -> HashMap<String, Value> {
    let mut map: HashMap<String, Value> = state
        .store
        .get_kv("library_series")
        .and_then(|v| v.as_object().cloned())
        .map(|obj| obj.into_iter().collect())
        .unwrap_or_default();

    let ep_cache = state.episode_cache.lock().clone();
    for (sid, detail) in ep_cache {
        map.entry(sid).or_insert(detail);
    }

    for t in state.downloader.list_tasks() {
        let sid = t.get("series_id").and_then(|v| v.as_str()).unwrap_or("");
        if !sid.is_empty() && !map.contains_key(sid) {
            map.insert(
                sid.to_string(),
                json!({
                    "series_id": sid,
                    "series_title": t.get("series_title").cloned().unwrap_or(json!("未命名短剧")),
                    "cover": t.get("cover").cloned().unwrap_or(json!("")),
                    "episodes": [],
                }),
            );
        }
    }
    map
}

// ===== 剧库、观看记录与本地代理播放 =====
#[tauri::command]
pub fn get_series_list(state: tauri::State<'_, AppState>, options: Option<Value>) -> Value {
    let downloaded_only = options
        .as_ref()
        .and_then(|o| o.get("downloadedOnly"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut map = collect_series_map(&state);
    let mut progress_ts: HashMap<String, i64> = HashMap::new();
    for p in state.store.list_progress(200) {
        if let Some(sid) = p.get("series_id").and_then(|v| v.as_str()) {
            let ts = p.get("updatedAt").or_else(|| p.get("updated_at")).and_then(|v| v.as_i64()).unwrap_or(0);
            if ts > 0 {
                progress_ts.insert(sid.to_string(), ts);
            }
        }
    }
    let mut arr: Vec<Value> = map
        .drain()
        .filter(|(sid, _)| !downloaded_only || state.downloader.has_downloaded_files(sid))
        .map(|(_, v)| v)
        .collect();
    for item in &mut arr {
        normalize_item_covers(item);
        if let Some(obj) = item.as_object_mut() {
            let sid = obj.get("series_id").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(ts) = progress_ts.get(sid) {
                obj.entry("updatedAt").or_insert_with(|| json!(*ts));
            }
        }
    }
    arr.sort_by(|a, b| {
        let ta = a.get("updatedAt").and_then(|v| v.as_i64()).unwrap_or(0);
        let tb = b.get("updatedAt").and_then(|v| v.as_i64()).unwrap_or(0);
        tb.cmp(&ta)
    });
    Value::Array(arr)
}

#[tauri::command]
pub fn get_series_progress(state: tauri::State<'_, AppState>) -> Value {
    let list = state.store.list_progress(200);
    let mut map = serde_json::Map::new();
    for mut item in list {
        normalize_item_covers(&mut item);
        if let Some(sid) = item.get("series_id").and_then(|v| v.as_str()).map(String::from) {
            map.insert(sid, item);
        }
    }
    json!({ "success": true, "progress": Value::Object(map), "pending": [] })
}

#[tauri::command]
pub fn warm_series_progress(state: tauri::State<'_, AppState>, series_id: String) -> Value {
    state.store.get_progress(&series_id).unwrap_or(Value::Null)
}

fn is_incomplete_episode_cache(detail: &Value) -> bool {
    let eps_len = detail
        .get("episodes")
        .and_then(|v| v.as_array())
        .map(|a| a.len() as i64)
        .unwrap_or(0);
    if eps_len == 0 {
        return true;
    }
    if detail.get("complete").and_then(|v| v.as_bool()) == Some(false) {
        return true;
    }
    let expected = detail.get("episode_count").and_then(|v| v.as_i64()).unwrap_or(0);
    if expected > eps_len {
        return true;
    }
    let sid = detail.get("series_id").and_then(|v| v.as_str()).unwrap_or("");
    let src = detail.get("source").and_then(|v| v.as_str()).unwrap_or("");
    sources::source_kind_of(sid) == "hongguo" && src == "web" && eps_len <= 10
}

fn sync_progress_known_total(store: &SqliteStore, series_id: &str, detail: &Value) {
    let total = watch_history::total_episodes(detail);
    if total <= 0 {
        return;
    }
    if let Some(prev) = store.get_progress(series_id) {
        let prev_known = prev.get("knownTotal").and_then(|v| v.as_i64()).unwrap_or(0);
        if total > prev_known {
            let orig_ts = prev
                .get("updatedAt")
                .or_else(|| prev.get("updated_at"))
                .and_then(|v| v.as_i64())
                .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
            let vid = prev.get("vid").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let vid_index = prev.get("vid_index").and_then(|v| v.as_i64()).unwrap_or(1);
            let position = prev
                .get("currentTime")
                .or_else(|| prev.get("position"))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let duration = prev.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let mut next = prev;
            if let Some(obj) = next.as_object_mut() {
                obj.insert("total".into(), json!(total));
                obj.insert("knownTotal".into(), json!(total));
                obj.entry("acknowledgedTotal").or_insert_with(|| json!(total));
            }
            let _ = store.save_progress_with_ts(series_id, &vid, vid_index, position, duration, orig_ts, &next);
        }
    }
}

#[tauri::command]
pub async fn get_series_episodes(state: tauri::State<'_, AppState>, series_id: String) -> Result<Value, String> {
    let base_detail = if let Some(cached) = state.episode_cache.lock().get(&series_id).cloned() {
        if is_incomplete_episode_cache(&cached) { None } else { Some(cached) }
    } else if let Some(Value::Object(lib)) = state.store.get_kv("library_series") {
        lib.get(&series_id)
            .filter(|entry| !is_incomplete_episode_cache(entry))
            .cloned()
    } else {
        None
    };

    let mut detail = match base_detail {
        Some(d) => {
            state.episode_cache.lock().insert(series_id.clone(), d.clone());
            d
        }
        None => match sources::fetch_episode_list_unified(&state.client(), &series_id).await {
            Ok(mut d) => {
                normalize_item_covers(&mut d);
                state.episode_cache.lock().insert(series_id.clone(), d.clone());
                upsert_library_series(&state.store, &series_id, &d);
                sync_progress_known_total(&state.store, &series_id, &d);
                d
            }
            Err(e) => {
                let stale = state.episode_cache.lock().get(&series_id).cloned().or_else(|| {
                    state.store.get_kv("library_series").and_then(|v| v.get(&series_id).cloned())
                });
                if let Some(d) = stale.filter(|x| x.get("episodes").and_then(|e| e.as_array()).map(|a| !a.is_empty()).unwrap_or(false)) {
                    d
                } else {
                    return Ok(json!({ "success": false, "series_id": series_id, "error": e.to_string() }));
                }
            }
        },
    };

    let mut dl_map: HashMap<i64, Value> = HashMap::new();
    for t in state.downloader.list_tasks() {
        if t.get("series_id").and_then(|v| v.as_str()) == Some(series_id.as_str()) {
            if let Some(idx) = t.get("vid_index").and_then(|v| v.as_i64()) {
                dl_map.insert(idx, t);
            }
        }
    }

    if let Some(eps) = detail.get_mut("episodes").and_then(|v| v.as_array_mut()) {
        for ep in eps.iter_mut() {
            let idx = ep.get("vid_index").and_then(|v| v.as_i64()).unwrap_or(0);
            if let Some(task) = dl_map.get(&idx) {
                let status = task.get("status").and_then(|v| v.as_str()).unwrap_or("missing");
                let progress = task.get("progress").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let save_path = task.get("save_path").and_then(|v| v.as_str()).unwrap_or("");
                let file_url = if status == "completed" && !save_path.is_empty() && PathBuf::from(save_path).is_file() {
                    let key = format!("local_{}_{}", series_id.replace(':', "_"), idx);
                    Value::String(state.proxy.register_source(key, StreamSource::LocalFile { path: PathBuf::from(save_path) }))
                } else {
                    Value::Null
                };
                if let Some(obj) = ep.as_object_mut() {
                    obj.insert("status".into(), json!(status));
                    obj.insert("progress".into(), json!(progress));
                    obj.insert("fileUrl".into(), file_url);
                }
            } else if let Some(obj) = ep.as_object_mut() {
                obj.entry("status").or_insert(json!("missing"));
                obj.entry("progress").or_insert(json!(0));
                obj.entry("fileUrl").or_insert(Value::Null);
            }
        }
    }
    normalize_item_covers(&mut detail);
    Ok(json!({ "success": true, "data": detail }))
}

#[tauri::command]
pub fn save_playback_position(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    series_id: String,
    vid_index: i64,
    current_time: f64,
    metadata: Option<Value>,
) -> Value {
    if metadata
        .as_ref()
        .and_then(|m| m.get("syncOnly"))
        .and_then(|v| v.as_bool())
        == Some(true)
    {
        return json!({ "success": true });
    }
    if vid_index < 1 || !current_time.is_finite() || current_time < 0.0 {
        return json!({ "success": false, "error": "无效的播放进度" });
    }

    let previous = state.store.get_progress(&series_id);
    let series = state
        .episode_cache
        .lock()
        .get(&series_id)
        .cloned()
        .or_else(|| {
            state
                .store
                .get_kv("library_series")
                .and_then(|v| v.get(&series_id).cloned())
        });

    let now_ms = chrono::Utc::now().timestamp_millis();
    let updated = watch_history::record_playback(
        previous.as_ref(),
        series.as_ref(),
        vid_index,
        current_time,
        now_ms,
        metadata.as_ref(),
    );
    let vid = updated.get("vid").and_then(|v| v.as_str()).unwrap_or("");
    let duration = updated.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);

    match state
        .store
        .save_progress_with_ts(&series_id, vid, vid_index, current_time, duration, now_ms, &updated)
    {
        Ok(_) => {
            let _ = app.emit(
                "watch-history-updated",
                json!({ "playbackUpdated": true, "seriesId": series_id }),
            );
            json!({ "success": true })
        }
        Err(e) => json!({ "success": false, "error": e.to_string() }),
    }
}

#[tauri::command]
pub fn get_playback_position(state: tauri::State<'_, AppState>, series_id: String) -> Value {
    state.store.get_progress(&series_id).unwrap_or(Value::Null)
}

#[tauri::command]
pub async fn get_watch_history(state: tauri::State<'_, AppState>) -> Result<Value, String> {
    let progress_rows = state.store.list_progress(200);
    let mut series_map = collect_series_map(&state);
    let client = state.client();

    // 针对升级前已存在但缺少档案标题/总集数的历史记录，尽力按 series_id 自动补齐一次元数据
    let mut backfilled = 0usize;
    for rec in &progress_rows {
        if backfilled >= 10 {
            break;
        }
        let sid = rec.get("series_id").and_then(|v| v.as_str()).unwrap_or("");
        if sid.is_empty() {
            continue;
        }
        let has_meta = series_map
            .get(sid)
            .map(|s| {
                let title_ok = s
                    .get("series_title")
                    .and_then(|v| v.as_str())
                    .map(|t| !t.trim().is_empty() && t != "未命名短剧")
                    .unwrap_or(false);
                title_ok && watch_history::total_episodes(s) > 0 && !is_incomplete_episode_cache(s)
            })
            .unwrap_or(false);
        let rec_has_meta = rec
            .get("series_title")
            .and_then(|v| v.as_str())
            .map(|t| !t.trim().is_empty() && t != "未命名短剧")
            .unwrap_or(false)
            && rec.get("total").and_then(|v| v.as_i64()).unwrap_or(0) > 10;
        if has_meta || rec_has_meta {
            continue;
        }
        backfilled += 1;
        if let Ok(mut detail) = sources::fetch_episode_list_unified(&client, sid).await {
            normalize_item_covers(&mut detail);
            state.episode_cache.lock().insert(sid.to_string(), detail.clone());
            upsert_library_series(&state.store, sid, &detail);
            sync_progress_known_total(&state.store, sid, &detail);
            series_map.insert(sid.to_string(), detail);
        }
    }

    let show_sequels = state
        .store
        .get_settings()
        .get("watch_sequels_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let rows = watch_history::build_history_rows(&series_map, &progress_rows, show_sequels);
    Ok(json!({ "success": true, "results": rows }))
}

async fn search_sequel_candidates(client: &Client, series_id: &str, series_title: &str) -> Result<Vec<Value>, String> {
    let kw = watch_history::sequel_keyword(series_title);
    if kw.is_empty() {
        return Ok(Vec::new());
    }
    match watch_history::source_of(series_id) {
        Some("hongguo") => {
            if let Ok(app_res) = hongguo_app::search_app(client, &kw, 1, None).await {
                if let Some(arr) = app_res.get("results").and_then(|v| v.as_array()) {
                    if !arr.is_empty() {
                        return Ok(arr.clone());
                    }
                }
            }
            let web_res = hongguo_web::search(client, &kw, 1).await;
            if web_res.get("success").and_then(|v| v.as_bool()) == Some(true) {
                Ok(web_res.get("results").and_then(|v| v.as_array()).cloned().unwrap_or_default())
            } else {
                Err(web_res
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("红果续作搜索失败")
                    .to_string())
            }
        }
        Some("xifan") => {
            let res = xifan::search(client, &kw, 1).await;
            if res.get("success").and_then(|v| v.as_bool()) == Some(true) {
                Ok(res.get("results").and_then(|v| v.as_array()).cloned().unwrap_or_default())
            } else {
                Err("西饭续作搜索失败".to_string())
            }
        }
        Some("hema") => {
            let res = hema::search(client, &kw, 1).await;
            if res.get("success").and_then(|v| v.as_bool()) == Some(true) {
                Ok(res.get("results").and_then(|v| v.as_array()).cloned().unwrap_or_default())
            } else {
                Err("河马续作搜索失败".to_string())
            }
        }
        _ => Ok(Vec::new()),
    }
}

async fn check_single_watch_row(
    client: &Client,
    state: &AppState,
    row: &Value,
    all_rows: &[Value],
    sequel_cache: &mut HashMap<String, Result<Vec<Value>, String>>,
) -> (bool, Option<String>) {
    let sid = row.get("series_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let title = row.get("series_title").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if sid.is_empty() {
        return (false, Some("缺少剧集 ID".to_string()));
    }

    let Some(prev) = state.store.get_progress(&sid) else {
        return (false, Some("未找到这条观看记录".to_string()));
    };
    let orig_updated_at = prev
        .get("updatedAt")
        .or_else(|| prev.get("updated_at"))
        .and_then(|v| v.as_i64())
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    let vid = prev.get("vid").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let vid_index = prev.get("vid_index").and_then(|v| v.as_i64()).unwrap_or(1);
    let position = prev
        .get("currentTime")
        .or_else(|| prev.get("position"))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let duration = prev.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let now_ms = chrono::Utc::now().timestamp_millis();

    let fresh = match sources::fetch_episode_list_unified(client, &sid).await {
        Ok(mut d) => {
            normalize_item_covers(&mut d);
            state.episode_cache.lock().insert(sid.clone(), d.clone());
            upsert_library_series(&state.store, &sid, &d);
            d
        }
        Err(e) => {
            let msg = e.to_string();
            let mut failed_obj = prev.as_object().cloned().unwrap_or_default();
            failed_obj.insert("lastCheckedAt".into(), json!(now_ms));
            failed_obj.insert("lastEpisodeCheckError".into(), json!(&msg));
            failed_obj.insert("lastCheckError".into(), json!(&msg));
            let _ = state.store.save_progress_with_ts(
                &sid,
                &vid,
                vid_index,
                position,
                duration,
                orig_updated_at,
                &Value::Object(failed_obj),
            );
            return (false, Some(msg));
        }
    };

    let show_sequels = state
        .store
        .get_settings()
        .get("watch_sequels_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let mut sequel_err: Option<String> = None;
    let mut next_sequels: Option<Vec<Value>> = None;
    let mut next_similar: Option<Vec<Value>> = None;

    if show_sequels {
        let search_title = fresh
            .get("series_title")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&title);
        let fam = watch_history::family_key(&sid, search_title);
        let cache_key = if fam.is_empty() { format!("series:{}", sid) } else { fam.clone() };
        if !sequel_cache.contains_key(&cache_key) {
            let res = search_sequel_candidates(client, &sid, search_title).await;
            sequel_cache.insert(cache_key.clone(), res);
        }
        match sequel_cache.get(&cache_key) {
            Some(Ok(cands)) => {
                let max_season = all_rows
                    .iter()
                    .filter(|r| !fam.is_empty() && r.get("family").and_then(|v| v.as_str()) == Some(fam.as_str()))
                    .filter_map(|r| r.get("season").and_then(|v| v.as_i64()))
                    .max()
                    .unwrap_or(0);
                let mut combined = Vec::new();
                if let Some(prev_arr) = prev.get("sequels").and_then(|v| v.as_array()) {
                    combined.extend(prev_arr.iter().cloned());
                }
                combined.extend(cands.iter().cloned());
                let sequels = watch_history::find_sequels(&sid, search_title, &combined, max_season);

                let mut sim_pool = Vec::new();
                if let Some(prev_sim) = prev.get("similarSeries").and_then(|v| v.as_array()) {
                    sim_pool.extend(prev_sim.iter().cloned());
                }
                sim_pool.extend(cands.iter().cloned());
                let similar = watch_history::find_similar_series(&sid, search_title, &sim_pool);
                next_sequels = Some(sequels);
                next_similar = Some(similar);
            }
            Some(Err(err)) => {
                sequel_err = Some(err.clone());
            }
            None => {}
        }
    }

    let old_series = state.episode_cache.lock().get(&sid).cloned();
    let mut updated = watch_history::apply_episode_update(&prev, old_series.as_ref(), &fresh, now_ms);
    if let Some(obj) = updated.as_object_mut() {
        obj.insert("updatedAt".into(), json!(orig_updated_at));
        obj.insert("updated_at".into(), json!(orig_updated_at));
        if let Some(sq) = next_sequels {
            obj.insert("sequels".into(), json!(sq));
            obj.insert("lastSequelCheckError".into(), json!(""));
            obj.insert("lastSequelCheckAt".into(), json!(now_ms));
        }
        if let Some(sim) = next_similar {
            obj.insert("similarSeries".into(), json!(sim));
        }
        if let Some(ref err) = sequel_err {
            obj.insert("lastSequelCheckError".into(), json!(err));
            obj.insert("lastCheckError".into(), json!(format!("续作检查未完成：{}", err)));
        } else {
            obj.insert("lastCheckError".into(), json!(""));
        }
    }

    let _ = state.store.save_progress_with_ts(
        &sid,
        &vid,
        vid_index,
        position,
        duration,
        orig_updated_at,
        &updated,
    );
    (true, sequel_err)
}

#[tauri::command]
pub async fn refresh_watch_history(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    options: Option<Value>,
) -> Result<Value, String> {
    let scope = options
        .as_ref()
        .and_then(|v| v.get("scope"))
        .and_then(|v| v.as_str())
        .unwrap_or("all")
        .to_string();

    let progress_rows = state.store.list_progress(200);
    let series_map = collect_series_map(&state);
    let show_sequels = state
        .store
        .get_settings()
        .get("watch_sequels_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let all_rows = watch_history::build_history_rows(&series_map, &progress_rows, show_sequels);
    let eligible: Vec<Value> = all_rows
        .iter()
        .filter(|row| match scope.as_str() {
            "latest" => row.get("isLatestSeason").and_then(|v| v.as_bool()) == Some(true),
            "unfinished" => row.get("completed").and_then(|v| v.as_bool()) != Some(true),
            "skip-completed-low" => {
                let comp = row.get("completed").and_then(|v| v.as_bool()) == Some(true);
                let latest = row.get("isLatestSeason").and_then(|v| v.as_bool()) == Some(true);
                !(comp && !latest)
            }
            _ => true,
        })
        .cloned()
        .collect();

    let total = eligible.len();
    let mut checked = 0usize;
    let mut failed = 0usize;
    let _ = app.emit(
        "watch-history-progress",
        json!({ "phase": "start", "total": total, "checked": 0, "failed": 0, "current": "", "remaining": total }),
    );

    let client = state.client();
    let mut sequel_cache = HashMap::new();
    for (idx, row) in eligible.iter().enumerate() {
        let title = row.get("series_title").and_then(|v| v.as_str()).unwrap_or("");
        let (ok, err) = check_single_watch_row(&client, &state, row, &all_rows, &mut sequel_cache).await;
        if ok {
            checked += 1;
            if err.is_some() {
                failed += 1;
            }
        } else {
            failed += 1;
        }
        let remaining = total.saturating_sub(idx + 1);
        let _ = app.emit(
            "watch-history-progress",
            json!({
                "phase": "running",
                "total": total,
                "checked": checked,
                "failed": failed,
                "skipped": 0,
                "current": title,
                "remaining": remaining
            }),
        );
    }

    let _ = app.emit(
        "watch-history-progress",
        json!({ "phase": "done", "total": total, "checked": checked, "failed": failed, "skipped": 0, "current": "", "remaining": 0 }),
    );
    let _ = app.emit("watch-history-updated", json!({}));

    Ok(json!({
        "success": true,
        "checked": checked,
        "failed": failed,
        "skipped": 0,
        "remaining": 0,
        "total": total,
        "scope": scope
    }))
}

#[tauri::command]
pub async fn check_watch_history_item(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    series_id: String,
) -> Result<Value, String> {
    let progress_rows = state.store.list_progress(200);
    let series_map = collect_series_map(&state);
    let show_sequels = state
        .store
        .get_settings()
        .get("watch_sequels_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let all_rows = watch_history::build_history_rows(&series_map, &progress_rows, show_sequels);
    let Some(row) = all_rows
        .iter()
        .find(|r| r.get("series_id").and_then(|v| v.as_str()) == Some(series_id.as_str()))
        .cloned()
    else {
        return Ok(json!({ "success": false, "error": "未找到这条观看记录，请刷新后重试。" }));
    };

    let client = state.client();
    let mut sequel_cache = HashMap::new();
    let (ok, err) = check_single_watch_row(&client, &state, &row, &all_rows, &mut sequel_cache).await;
    let _ = app.emit("watch-history-updated", json!({}));

    let has_err = err.is_some();
    Ok(json!({
        "success": ok,
        "checked": if ok { 1 } else { 0 },
        "failed": if !ok || has_err { 1 } else { 0 },
        "status": if ok { "checked" } else { "failed" },
        "error": err.unwrap_or_default(),
    }))
}

#[tauri::command]
pub fn acknowledge_watch_updates(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    series_id: String,
    snapshot: Option<Value>,
) -> Value {
    if let Some(prev) = state.store.get_progress(&series_id) {
        let orig_updated_at = prev
            .get("updatedAt")
            .or_else(|| prev.get("updated_at"))
            .and_then(|v| v.as_i64())
            .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
        let vid = prev.get("vid").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let vid_index = prev.get("vid_index").and_then(|v| v.as_i64()).unwrap_or(1);
        let position = prev
            .get("currentTime")
            .or_else(|| prev.get("position"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let duration = prev.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let mut acked = watch_history::acknowledge_updates(&prev, snapshot.as_ref());
        if let Some(obj) = acked.as_object_mut() {
            obj.insert("updatedAt".into(), json!(orig_updated_at));
            obj.insert("updated_at".into(), json!(orig_updated_at));
        }
        let _ = state
            .store
            .save_progress_with_ts(&series_id, &vid, vid_index, position, duration, orig_updated_at, &acked);
    }
    let _ = app.emit("watch-history-updated", json!({}));
    json!({ "success": true })
}

#[tauri::command]
pub fn remove_watch_history(app: AppHandle, state: tauri::State<'_, AppState>, series_id: String) -> Value {
    match state.store.remove_progress(&series_id) {
        Ok(_) => {
            let _ = app.emit(
                "watch-history-updated",
                json!({ "removedSeriesId": series_id }),
            );
            json!({ "success": true })
        }
        Err(e) => json!({ "success": false, "error": e.to_string() }),
    }
}

#[tauri::command]
pub fn forget_series(state: tauri::State<'_, AppState>, series_id: String, _options: Option<Value>) -> Value {
    let _ = state.store.remove_progress(&series_id);
    if let Some(Value::Object(mut lib)) = state.store.get_kv("library_series") {
        lib.remove(&series_id);
        let _ = state.store.set_kv("library_series", &Value::Object(lib));
    }
    json!({ "success": true })
}

#[tauri::command]
pub fn forget_all_series(state: tauri::State<'_, AppState>, _options: Option<Value>) -> Value {
    let _ = state.store.set_kv("library_series", &json!({}));
    json!({ "success": true })
}

#[tauri::command]
pub fn remove_series(app: AppHandle, state: tauri::State<'_, AppState>, series_id: String) -> Value {
    state.downloader.delete_series_files(&app, &series_id);
    forget_series(state, series_id, None)
}

#[tauri::command]
pub fn cleanup_watched_episode(app: AppHandle, state: tauri::State<'_, AppState>, series_id: String, vid_index: i64) -> Value {
    let id = format!("{}:{}", series_id, vid_index);
    state.downloader.delete(&app, &id, true);
    json!({ "success": true })
}

#[tauri::command]
pub fn purge_empty_series() -> Value { json!({ "success": true, "removed": 0 }) }
#[tauri::command]
pub fn restore_dismissed_series() -> Value { json!({ "success": true, "restored": 0 }) }
#[tauri::command]
pub fn dismissed_count() -> Value { json!(0) }
#[tauri::command]
pub fn rescan_downloads(app: AppHandle, state: tauri::State<'_, AppState>) -> Value {
    let n = state.downloader.rescan_downloads(&app);
    json!({ "success": true, "count": n, "matched": n })
}

#[tauri::command]
pub fn dislike_series(state: tauri::State<'_, AppState>, series_id: String, disliked: bool) -> Value {
    let sid = series_id.trim().to_string();
    if sid.is_empty() {
        return json!({ "success": false, "error": "缺少剧集 ID" });
    }
    let mut ids: Vec<String> = state
        .store
        .get_settings()
        .get("disliked_series_ids")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    if disliked {
        if !ids.contains(&sid) {
            ids.push(sid);
        }
    } else {
        ids.retain(|x| x != &sid);
    }
    match state.store.save_settings(&json!({ "disliked_series_ids": ids })) {
        Ok(_) => json!({ "success": true }),
        Err(e) => json!({ "success": false, "error": e.to_string() }),
    }
}

fn parse_tag_tokens(val: Option<&Value>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    match val {
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    let t = s.trim().to_string();
                    if !t.is_empty() && seen.insert(t.clone()) {
                        out.push(t);
                    }
                }
            }
        }
        Some(Value::String(s)) => {
            for tok in s.split(|c| matches!(c, ',' | '，' | '、' | '\n' | '\r')) {
                let t = tok.trim().to_string();
                if !t.is_empty() && seen.insert(t.clone()) {
                    out.push(t);
                }
            }
        }
        _ => {}
    }
    out
}

#[tauri::command]
pub fn save_taste_preferences(state: tauri::State<'_, AppState>, payload: Value) -> Value {
    let prefer = parse_tag_tokens(
        payload.get("preferTags").or_else(|| payload.get("taste_prefer_tags")),
    );
    let block = parse_tag_tokens(
        payload.get("blockTags").or_else(|| payload.get("taste_block_tags")),
    );
    match state.store.save_settings(&json!({
        "taste_prefer_tags": prefer,
        "taste_block_tags": block,
    })) {
        Ok(_) => json!({ "success": true }),
        Err(e) => json!({ "success": false, "error": e.to_string() }),
    }
}

#[tauri::command]
pub async fn prepare_online_play(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    payload: Value,
) -> Result<Value, String> {
    let sid = payload
        .get("seriesId")
        .or_else(|| payload.get("series_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let vid = payload.get("vid").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let vid_index = payload
        .get("vidIndex")
        .or_else(|| payload.get("vid_index"))
        .and_then(|v| v.as_i64())
        .unwrap_or(1);
    let quality = payload
        .get("quality")
        .and_then(|v| v.as_str())
        .unwrap_or("auto")
        .to_string();
    let request_id = payload
        .get("requestId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let prefetch = payload.get("prefetch").and_then(|v| v.as_bool()).unwrap_or(false);
    let force = payload.get("force").and_then(|v| v.as_bool()).unwrap_or(false);

    // 1. 优先检查本地已下载文件
    let task_id = format!("{}:{}", sid, vid_index);
    if let Some(p) = state.downloader.get_task_path(&task_id) {
        if p.is_file() {
            let key = format!("local_{}_{}", sid, vid_index);
            let local_url = state.proxy.register_source(key.clone(), StreamSource::LocalFile { path: p });
            return Ok(json!({
                "success": true,
                "url": local_url,
                "streamId": key,
                "streamKey": key,
                "cached": true,
                "local": true,
                "source": "local",
                "playSource": "local",
            }));
        }
    }

    if vid.is_empty() {
        return Ok(json!({ "success": false, "error": "缺少分集 vid" }));
    }

    let settings = state.store.get_settings();
    let order = source_order_from_settings(&settings);
    let mut content_type = payload
        .get("contentType")
        .or_else(|| payload.get("content_type"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if content_type.is_empty() && !sid.is_empty() {
        let ep_ct = state
            .episode_cache
            .lock()
            .get(&sid)
            .and_then(|d| d.get("episodes").and_then(|e| e.as_array()))
            .and_then(|eps| {
                eps.iter()
                    .find(|ep| ep.get("vid").and_then(|v| v.as_str()) == Some(vid.as_str()))
                    .and_then(|ep| ep.get("content_type").and_then(|v| v.as_str()))
                    .map(String::from)
            });
        if let Some(ct) = ep_ct {
            content_type = ct;
        }
    }
    if content_type.is_empty() {
        content_type = "1004".to_string();
    }
    let prefer_h264 = payload
        .get("preferH264")
        .and_then(|v| v.as_bool())
        .unwrap_or_else(|| quality == "compat" || quality == "auto");

    let params = PrepareOnlineParams {
        request_id,
        vid,
        series_id: sid,
        vid_index,
        content_type,
        quality,
        prefer_h264,
        prefetch,
        force,
        source_order: order,
    };

    Ok(state
        .online_play
        .prepare(&app, &state.client(), &state.proxy, params)
        .await)
}

#[tauri::command]
pub fn promote_online_play(app: AppHandle, state: tauri::State<'_, AppState>, payload: Value) -> Value {
    let request_id = payload
        .get("requestId")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    state.online_play.promote(&app, request_id);
    json!({ "success": true })
}

#[tauri::command]
pub fn release_online_play(state: tauri::State<'_, AppState>, payload: Value) -> Value {
    let request_id = payload.get("requestId").and_then(|v| v.as_str());
    let stream_id = payload
        .get("streamId")
        .or_else(|| payload.get("streamKey"))
        .and_then(|v| v.as_str());
    state.online_play.release(&state.proxy, request_id, stream_id);
    json!({ "success": true })
}

#[tauri::command]
pub fn online_cache_status(state: tauri::State<'_, AppState>) -> Value {
    let (hits, misses, lru_bytes, streams) = state.proxy.stats();
    let (cache_count, cache_bytes) = state.online_play.stats();
    json!({
        "success": true,
        "count": cache_count,
        "bytes": cache_bytes + lru_bytes,
        "hits": hits,
        "misses": misses,
        "streams": streams,
    })
}

#[tauri::command]
pub fn clear_series_playback_cache(state: tauri::State<'_, AppState>, series_id: String) -> Value {
    state.online_play.clear_series(&state.proxy, &series_id);
    json!({ "success": true })
}

#[tauri::command]
pub fn clear_online_cache(state: tauri::State<'_, AppState>) -> Value {
    state.online_play.clear_all(&state.proxy);
    json!({ "success": true })
}

#[tauri::command]
pub async fn transcode_for_playback(state: tauri::State<'_, AppState>, payload: Value) -> Result<Value, String> {
    let src_path = payload.get("filePath").and_then(|v| v.as_str()).map(PathBuf::from);
    let Some(input) = src_path.filter(|p| p.is_file()) else {
        return Ok(json!({ "success": false, "error": "仅支持对本地视频文件执行兼容转码" }));
    };
    let settings = state.store.get_settings();
    let custom = settings.get("ffmpeg_path").and_then(|v| v.as_str());
    let paths = ffmpeg::resolve_ffmpeg(custom, &state.store.app_data_dir);
    let Some(ff) = paths.ffmpeg else {
        return Ok(json!({ "success": false, "error": "未找到 ffmpeg.exe" }));
    };
    let out_dir = state.store.app_data_dir.join("compat-cache");
    let out = out_dir.join(format!("compat_{}.mp4", chrono::Utc::now().timestamp_millis()));
    match ffmpeg::transcode_to_h264(&ff, &input, &out).await {
        Ok(_) => {
            let key = format!("compat_{}", chrono::Utc::now().timestamp_millis());
            let url = state.proxy.register_source(key.clone(), StreamSource::LocalFile { path: out });
            Ok(json!({ "success": true, "url": url, "streamKey": key }))
        }
        Err(e) => Ok(json!({ "success": false, "error": e.to_string() })),
    }
}

#[tauri::command]
pub fn promote_transcode_for_playback(_payload: Value) -> Value { json!({ "success": true }) }
#[tauri::command]
pub fn prepare_group_movie(_payload: Value) -> Value { json!({ "success": false, "error": "精简版暂未启用多集合一预处理" }) }
#[tauri::command]
pub fn release_group_movie(_id: String) -> Value { json!({ "success": true }) }
#[tauri::command]
pub fn check_compat_cache(_payload: Value) -> Value { json!({ "cached": false }) }
#[tauri::command]
pub fn cancel_transcode_for_playback(_payload: Value) -> Value { json!({ "success": true }) }

#[tauri::command]
pub fn compat_cache_status(state: tauri::State<'_, AppState>) -> Value {
    let dir = state.store.app_data_dir.join("compat-cache");
    let mut bytes = 0u64;
    let mut files = 0usize;
    if let Ok(rd) = fs::read_dir(&dir) {
        for ent in rd.flatten() {
            if let Ok(m) = ent.metadata() {
                if m.is_file() {
                    bytes += m.len();
                    files += 1;
                }
            }
        }
    }
    json!({ "success": true, "bytes": bytes, "files": files })
}

#[tauri::command]
pub fn clear_compat_cache(state: tauri::State<'_, AppState>) -> Value {
    let _ = fs::remove_dir_all(state.store.app_data_dir.join("compat-cache"));
    json!({ "success": true })
}

#[tauri::command]
pub fn app_cache_status(state: tauri::State<'_, AppState>) -> Value {
    let compat = compat_cache_status(state.clone());
    let (_, _, lru_bytes, _) = state.proxy.stats();
    let (cache_count, cache_bytes) = state.online_play.stats();
    let online_bytes = cache_bytes + lru_bytes;
    let cb = compat.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
    let cf = compat.get("files").and_then(|v| v.as_u64()).unwrap_or(0);
    json!({
        "success": true,
        "totalBytes": cb + online_bytes as u64,
        "totalFiles": cf + cache_count as u64,
        "categories": [
            { "id": "browser", "bytes": 0, "files": 0 },
            { "id": "compat", "bytes": cb, "files": cf },
            { "id": "online", "bytes": online_bytes, "files": cache_count },
        ]
    })
}

#[tauri::command]
pub fn clear_app_cache(state: tauri::State<'_, AppState>, target: Option<String>) -> Value {
    let before = app_cache_status(state.clone())
        .get("totalBytes")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let t = target.unwrap_or_else(|| "all".into());
    if t == "all" || t == "compat" {
        let _ = fs::remove_dir_all(state.store.app_data_dir.join("compat-cache"));
    }
    if t == "all" || t == "online" {
        state.online_play.clear_all(&state.proxy);
    }
    let status = app_cache_status(state);
    let remaining = status.get("totalBytes").and_then(|v| v.as_u64()).unwrap_or(0);
    let freed = before.saturating_sub(remaining);
    json!({
        "success": true,
        "freed": freed,
        "remainingBytes": remaining,
        "status": status,
    })
}

#[tauri::command]
pub fn decode_capability() -> Value {
    json!({ "h264": true, "hevc": true, "webcodecs": true, "wasm": true })
}

// ===== 下载管理与 FFmpeg 合并 =====
#[tauri::command]
pub fn get_download_tasks(state: tauri::State<'_, AppState>, _options: Option<Value>) -> Value {
    Value::Array(state.downloader.list_tasks())
}

#[tauri::command]
pub fn get_queue_status(state: tauri::State<'_, AppState>) -> Value {
    state.downloader.queue_status()
}

#[tauri::command]
pub async fn download_single_episode(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    series_id: String,
    vid_index: i64,
    quality: Option<String>,
    _options: Option<Value>,
) -> Result<Value, String> {
    let res = get_series_episodes(state.clone(), series_id.clone()).await?;
    let detail = res.get("data").cloned().unwrap_or(res);
    let series_title = detail.get("series_title").and_then(|v| v.as_str()).unwrap_or("未命名短剧").to_string();
    let cover = detail.get("cover").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let eps = detail.get("episodes").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let Some(ep) = eps.into_iter().find(|e| e.get("vid_index").and_then(|v| v.as_i64()) == Some(vid_index)) else {
        return Ok(json!({ "success": false, "error": "未找到对应集数" }));
    };
    let vid = ep.get("vid").and_then(|v| v.as_str()).unwrap_or("");
    let title = ep.get("title").and_then(|v| v.as_str()).unwrap_or("");
    let ct = ep.get("content_type").and_then(|v| v.as_str()).unwrap_or("1004");
    let default_q = state
        .store
        .get_settings()
        .get("download_quality")
        .and_then(|v| v.as_str())
        .unwrap_or("auto")
        .to_string();
    let q = quality
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_q);
    let task = state.downloader.enqueue(
        &app,
        &series_id,
        &series_title,
        vid,
        vid_index,
        title,
        &cover,
        &q,
        ct,
    );
    Ok(json!({ "success": true, "task": task }))
}

#[tauri::command]
pub async fn download_following_episodes(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    series_id: String,
    vid_index: i64,
    quality: Option<String>,
    _options: Option<Value>,
) -> Result<Value, String> {
    let res = get_series_episodes(state.clone(), series_id.clone()).await?;
    let detail = res.get("data").cloned().unwrap_or(res);
    let series_title = detail.get("series_title").and_then(|v| v.as_str()).unwrap_or("未命名短剧").to_string();
    let cover = detail.get("cover").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let eps = detail.get("episodes").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let default_q = state
        .store
        .get_settings()
        .get("download_quality")
        .and_then(|v| v.as_str())
        .unwrap_or("auto")
        .to_string();
    let q = quality
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_q);
    let mut count = 0usize;
    for ep in eps {
        let idx = ep.get("vid_index").and_then(|v| v.as_i64()).unwrap_or(0);
        if idx >= vid_index {
            let vid = ep.get("vid").and_then(|v| v.as_str()).unwrap_or("");
            let title = ep.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let ct = ep.get("content_type").and_then(|v| v.as_str()).unwrap_or("1004");
            state.downloader.enqueue(&app, &series_id, &series_title, vid, idx, title, &cover, &q, ct);
            count += 1;
        }
    }
    Ok(json!({ "success": true, "count": count }))
}

fn extract_selected_batch_filters(payload: &Value) -> (bool, std::collections::HashSet<i64>, std::collections::HashSet<String>) {
    let mut has_filter = false;
    let mut indices = std::collections::HashSet::new();
    let mut vids = std::collections::HashSet::new();
    for key in ["indices", "episodes"] {
        if let Some(arr) = payload.get(key).and_then(|v| v.as_array()) {
            has_filter = true;
            for item in arr {
                if let Some(i) = item.as_i64() {
                    if i > 0 {
                        indices.insert(i);
                    }
                } else if let Some(obj) = item.as_object() {
                    if let Some(idx) = obj.get("vid_index").and_then(|v| v.as_i64()) {
                        if idx > 0 {
                            indices.insert(idx);
                        }
                    }
                    if let Some(v) = obj.get("vid").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                        vids.insert(v.to_string());
                    }
                }
            }
        }
    }
    (has_filter, indices, vids)
}

#[tauri::command]
pub async fn hongguo_download_batch(app: AppHandle, state: tauri::State<'_, AppState>, payload: Value) -> Result<Value, String> {
    let sid = payload.get("seriesId").or_else(|| payload.get("series_id")).and_then(|v| v.as_str()).unwrap_or("").to_string();
    if sid.is_empty() {
        return Ok(json!({ "success": false, "error": "缺少剧集 ID" }));
    }
    let default_q = state
        .store
        .get_settings()
        .get("download_quality")
        .and_then(|v| v.as_str())
        .unwrap_or("auto")
        .to_string();
    let q = payload
        .get("quality")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .unwrap_or(default_q);

    let (has_filter, indices, vids) = extract_selected_batch_filters(&payload);
    if has_filter && indices.is_empty() && vids.is_empty() {
        return Ok(json!({ "success": false, "error": "请至少选择一集有效的分集" }));
    }

    let res = get_series_episodes(state.clone(), sid.clone()).await?;
    if res.get("success").and_then(|v| v.as_bool()) == Some(false) {
        return Ok(res);
    }
    let detail = res.get("data").cloned().unwrap_or(res);
    let series_title = detail.get("series_title").and_then(|v| v.as_str()).unwrap_or("未命名短剧").to_string();
    let cover = detail.get("cover").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let eps = detail.get("episodes").and_then(|v| v.as_array()).cloned().unwrap_or_default();

    let mut added = 0usize;
    for ep in eps {
        let idx = ep.get("vid_index").and_then(|v| v.as_i64()).unwrap_or(0);
        let vid = ep.get("vid").and_then(|v| v.as_str()).unwrap_or("");
        if has_filter && !indices.contains(&idx) && !vids.contains(vid) {
            continue;
        }
        let title = ep.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let ct = ep.get("content_type").and_then(|v| v.as_str()).unwrap_or("1004");
        state.downloader.enqueue(&app, &sid, &series_title, vid, idx, title, &cover, &q, ct);
        added += 1;
    }
    Ok(json!({ "success": true, "count": added }))
}

#[tauri::command]
pub fn stop_download(app: AppHandle, state: tauri::State<'_, AppState>, task_id: String) -> Value {
    state.downloader.stop(&app, &task_id);
    json!({ "success": true })
}
#[tauri::command]
pub fn retry_task(app: AppHandle, state: tauri::State<'_, AppState>, task_id: String) -> Value {
    let ok = state.downloader.retry(&app, &task_id);
    json!({ "success": ok })
}
#[tauri::command]
pub fn retry_tasks(app: AppHandle, state: tauri::State<'_, AppState>, task_ids: Vec<String>) -> Value {
    let mut count = 0usize;
    for id in task_ids {
        if state.downloader.retry(&app, &id) {
            count += 1;
        }
    }
    json!({ "success": true, "count": count })
}
#[tauri::command]
pub fn pause_all(app: AppHandle, state: tauri::State<'_, AppState>) -> Value {
    let count = state.downloader.pause_all(&app);
    json!({ "success": true, "count": count })
}
#[tauri::command]
pub fn resume_all(app: AppHandle, state: tauri::State<'_, AppState>) -> Value {
    let count = state.downloader.resume_all(&app);
    json!({ "success": true, "count": count })
}
#[tauri::command]
pub fn delete_task(app: AppHandle, state: tauri::State<'_, AppState>, task_id: String, options: Option<Value>) -> Value {
    let del_files = options.as_ref().and_then(|o| o.get("deleteFiles")).and_then(|v| v.as_bool()).unwrap_or(false);
    let (ok, freed) = state.downloader.delete(&app, &task_id, del_files);
    json!({ "success": true, "count": usize::from(ok), "freed": freed })
}
#[tauri::command]
pub fn delete_tasks(app: AppHandle, state: tauri::State<'_, AppState>, task_ids: Vec<String>, options: Option<Value>) -> Value {
    let del_files = options.as_ref().and_then(|o| o.get("deleteFiles")).and_then(|v| v.as_bool()).unwrap_or(false);
    let mut count = 0usize;
    let mut freed = 0u64;
    for id in task_ids {
        let (ok, b) = state.downloader.delete(&app, &id, del_files);
        if ok {
            count += 1;
            freed += b;
        }
    }
    json!({ "success": true, "count": count, "freed": freed })
}
#[tauri::command]
pub fn delete_series_files(app: AppHandle, state: tauri::State<'_, AppState>, series_id: String, _options: Option<Value>) -> Value {
    let (count, freed) = state.downloader.delete_series_files(&app, &series_id);
    json!({ "success": true, "count": count, "freed": freed })
}
#[tauri::command]
pub fn delete_episode_file(app: AppHandle, state: tauri::State<'_, AppState>, series_id: String, vid_index: i64) -> Value {
    let (ok, freed) = state.downloader.delete(&app, &format!("{}:{}", series_id, vid_index), true);
    json!({ "success": true, "count": usize::from(ok), "freed": freed })
}
#[tauri::command]
pub fn get_storage_usage(state: tauri::State<'_, AppState>) -> Value {
    state.downloader.storage_usage()
}
#[tauri::command]
pub fn delete_all_downloaded(app: AppHandle, state: tauri::State<'_, AppState>) -> Value {
    let (count, freed) = state.downloader.delete_all_downloaded(&app);
    json!({ "success": true, "count": count, "freed": freed })
}

#[tauri::command]
pub fn open_folder(app: AppHandle, state: tauri::State<'_, AppState>, task_id: String) -> Value {
    if let Some(p) = state.downloader.get_task_path(&task_id) {
        if let Some(dir) = p.parent() {
            let _ = app.opener().open_path(dir.to_string_lossy().to_string(), None::<&str>);
            return json!({ "success": true });
        }
    }
    json!({ "success": false })
}
#[tauri::command]
pub fn open_export_folder(app: AppHandle, dir_path: String) -> Value {
    let _ = app.opener().open_path(dir_path, None::<&str>);
    json!({ "success": true })
}
#[tauri::command]
pub fn show_in_folder(app: AppHandle, file_path: String) -> Value {
    let _ = app.opener().reveal_item_in_dir(file_path);
    json!({ "success": true })
}
#[tauri::command]
pub fn open_episode_external(app: AppHandle, state: tauri::State<'_, AppState>, series_id: String, vid_index: i64) -> Value {
    if let Some(p) = state.downloader.get_task_path(&format!("{}:{}", series_id, vid_index)) {
        let _ = app.opener().open_path(p.to_string_lossy().to_string(), None::<&str>);
        return json!({ "success": true });
    }
    json!({ "success": false, "error": "本地文件不存在" })
}

#[tauri::command]
pub fn export_danmaku_only(_payload: Value) -> Value { json!({ "success": false, "error": "精简版暂未启用离线弹幕导出" }) }
#[tauri::command]
pub fn pause_text_export(_request_id: String) -> Value { json!({ "success": true }) }
#[tauri::command]
pub fn resume_text_export(_request_id: String) -> Value { json!({ "success": true }) }
#[tauri::command]
pub fn cancel_text_export(_request_id: String) -> Value { json!({ "success": true }) }

// ===== FFmpeg 与整剧合并 =====
#[tauri::command]
pub fn get_ffmpeg_status(state: tauri::State<'_, AppState>) -> Value {
    let s = state.store.get_settings();
    let custom = s.get("ffmpeg_path").and_then(|v| v.as_str());
    ffmpeg::get_ffmpeg_status(custom, &state.store.app_data_dir)
}

#[tauri::command]
pub fn detect_hardware_encoders(state: tauri::State<'_, AppState>, _options: Option<Value>) -> Value {
    let s = state.store.get_settings();
    let custom = s.get("ffmpeg_path").and_then(|v| v.as_str());
    ffmpeg::detect_hardware_encoders(custom, &state.store.app_data_dir)
}

#[tauri::command]
pub fn inspect_merge_series(state: tauri::State<'_, AppState>, series_id: String) -> Value {
    let files = state.downloader.completed_files_for_series(&series_id);
    let downloaded_count = files.len();
    let pending_count = state.downloader.pending_count_for_series(&series_id);
    let expected_total = state
        .episode_cache
        .lock()
        .get(&series_id)
        .map(watch_history::total_episodes)
        .unwrap_or(0)
        .max(
            state
                .store
                .get_kv("library_series")
                .and_then(|v| v.get(&series_id).map(watch_history::total_episodes))
                .unwrap_or(0),
        );

    let have_indices: std::collections::HashSet<i64> = files.iter().map(|(idx, _)| *idx).collect();
    let upper = if expected_total > 0 {
        expected_total
    } else {
        files.iter().map(|(idx, _)| *idx).max().unwrap_or(0)
    };
    let missing_episodes: Vec<i64> = (1..=upper).filter(|i| !have_indices.contains(i)).collect();
    let missing_summary = if missing_episodes.is_empty() {
        String::new()
    } else {
        let preview: Vec<String> = missing_episodes.iter().take(6).map(|i| format!("第{}集", i)).collect();
        if missing_episodes.len() > 6 {
            format!("{} 等 {} 集", preview.join("、"), missing_episodes.len())
        } else {
            preview.join("、")
        }
    };

    json!({
        "success": true,
        "seriesId": series_id,
        "readyCount": downloaded_count,
        "downloadedCount": downloaded_count,
        "expectedTotal": expected_total,
        "missingEpisodes": missing_episodes,
        "missingSummary": missing_summary,
        "pendingCount": pending_count,
        "danmakuCount": 0,
        "canMerge": downloaded_count > 0,
    })
}

fn update_merge_task_entry(state: &AppState, task_id: &str, updated: Value) {
    let mut list = state.merge_tasks.lock();
    if let Some(slot) = list.iter_mut().find(|item| item.get("id").and_then(|v| v.as_str()) == Some(task_id)) {
        *slot = updated;
    } else {
        list.push(updated);
    }
}

#[tauri::command]
pub async fn merge_series(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    series_id: String,
    output_name: Option<String>,
    options: Option<Value>,
) -> Result<Value, String> {
    let files = state.downloader.completed_files_for_series(&series_id);
    if files.is_empty() {
        return Ok(json!({ "success": false, "error": "没有可合并的已下载分集" }));
    }
    let s = state.store.get_settings();
    let custom = s.get("ffmpeg_path").and_then(|v| v.as_str());
    let paths = ffmpeg::resolve_ffmpeg(custom, &state.store.app_data_dir);
    let Some(ff) = paths.ffmpeg else {
        return Ok(json!({ "success": false, "error": "未检测到 ffmpeg.exe" }));
    };

    let series_title = collect_series_map(&state)
        .get(&series_id)
        .and_then(|d| d.get("series_title").and_then(|v| v.as_str()))
        .filter(|t| !t.trim().is_empty())
        .map(String::from)
        .unwrap_or_else(|| format!("合集_{}", sanitize_filename(&series_id)));

    let base_dir = s
        .get("root")
        .or_else(|| s.get("download_dir"))
        .and_then(|v| v.as_str())
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(state.store.default_download_dir()));
    let name = output_name
        .filter(|n| !n.trim().is_empty())
        .map(|n| sanitize_filename(&n))
        .unwrap_or_else(|| sanitize_filename(&series_title));
    let out_file = base_dir.join(format!("{}_全集.mp4", name));
    let out_name = out_file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("merged.mp4")
        .to_string();
    let out_path_str = out_file.to_string_lossy().into_owned();

    let compatible = options
        .as_ref()
        .and_then(|o| o.get("compatible"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let delete_sources = options
        .as_ref()
        .and_then(|o| o.get("deleteSources"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let file_count = files.len();
    let total_input_bytes: u64 = files
        .iter()
        .filter_map(|(_, p)| fs::metadata(p).ok().map(|m| m.len()))
        .sum();
    let merged_indices: Vec<i64> = files.iter().map(|(idx, _)| *idx).collect();
    let inputs: Vec<PathBuf> = files.into_iter().map(|(_, p)| p).collect();

    let start_ms = chrono::Utc::now().timestamp_millis();
    let task_id = format!("merge_{}_{}", series_id, start_ms);
    let running_task = json!({
        "id": task_id,
        "series_id": series_id,
        "seriesTitle": series_title,
        "outputName": out_name,
        "output": out_path_str,
        "status": "running",
        "stageText": if compatible { "正在兼容转码合并" } else { "正在无损拼接" },
        "done": 0,
        "total": file_count,
        "progress": 20,
        "startTime": start_ms,
    });
    update_merge_task_entry(&state, &task_id, running_task.clone());
    let _ = app.emit("merge-task-added", &running_task);

    match ffmpeg::merge_mp4_files(&ff, &inputs, &out_file, compatible).await {
        Ok(_) => {
            let end_ms = chrono::Utc::now().timestamp_millis();
            let output_bytes = fs::metadata(&out_file).map(|m| m.len()).unwrap_or(total_input_bytes);
            let elapsed_seconds = ((end_ms - start_ms) as f64 / 1000.0).max(0.0);
            let mut cleaned_count = 0usize;
            if delete_sources {
                for idx in merged_indices {
                    let tid = format!("{}:{}", series_id, idx);
                    let (ok, _) = state.downloader.delete(&app, &tid, true);
                    if ok {
                        cleaned_count += 1;
                    }
                }
            }

            let done = json!({
                "id": task_id,
                "series_id": series_id,
                "seriesTitle": series_title,
                "outputName": out_name,
                "output": out_path_str,
                "path": out_path_str,
                "outputBytes": output_bytes,
                "status": "completed",
                "done": file_count,
                "total": file_count,
                "progress": 100,
                "startTime": start_ms,
                "endTime": end_ms,
                "elapsedSeconds": elapsed_seconds,
                "cleanedCount": cleaned_count,
            });
            update_merge_task_entry(&state, &task_id, done.clone());
            let _ = app.emit("merge-completed", &done);
            Ok(json!({
                "success": true,
                "id": task_id,
                "output": out_path_str,
                "path": out_path_str,
                "count": file_count,
                "totalBytes": total_input_bytes,
                "totalDuration": 0,
                "cleanedCount": cleaned_count,
            }))
        }
        Err(e) => {
            let end_ms = chrono::Utc::now().timestamp_millis();
            let err_msg = e.to_string();
            let failed_task = json!({
                "id": task_id,
                "series_id": series_id,
                "seriesTitle": series_title,
                "outputName": out_name,
                "output": out_path_str,
                "status": "failed",
                "done": 0,
                "total": file_count,
                "progress": 0,
                "startTime": start_ms,
                "endTime": end_ms,
                "error": err_msg,
            });
            update_merge_task_entry(&state, &task_id, failed_task.clone());
            let _ = app.emit("merge-failed", &failed_task);
            Ok(json!({ "success": false, "error": err_msg }))
        }
    }
}

#[tauri::command]
pub async fn merge_series_batch(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    series_ids: Vec<String>,
    options: Option<Value>,
) -> Result<Value, String> {
    let total = series_ids.len();
    let series_map = collect_series_map(&state);
    let mut done = 0usize;
    let mut succeeded = 0usize;
    let mut failed = 0usize;

    for sid in series_ids {
        let title = series_map
            .get(&sid)
            .and_then(|d| d.get("series_title").and_then(|v| v.as_str()))
            .unwrap_or(&sid)
            .to_string();
        let _ = app.emit(
            "merge-batch-progress",
            json!({
                "running": true,
                "total": total,
                "done": done,
                "succeeded": succeeded,
                "failed": failed,
                "cancelled": false,
                "currentSeriesTitle": title,
            }),
        );
        let r = merge_series(app.clone(), state.clone(), sid, None, options.clone()).await?;
        done += 1;
        if r.get("success").and_then(|v| v.as_bool()) == Some(true) {
            succeeded += 1;
        } else {
            failed += 1;
        }
    }
    let _ = app.emit(
        "merge-batch-progress",
        json!({
            "running": false,
            "total": total,
            "done": done,
            "succeeded": succeeded,
            "failed": failed,
            "cancelled": false,
            "currentSeriesTitle": "",
        }),
    );
    Ok(json!({
        "success": true,
        "total": total,
        "merged": succeeded,
        "succeeded": succeeded,
        "failed": failed,
    }))
}

#[tauri::command]
pub fn cancel_merge_batch() -> Value { json!({ "success": true }) }
#[tauri::command]
pub fn get_merge_batch_status() -> Value { json!({ "running": false }) }
#[tauri::command]
pub fn cancel_merge(_id: String) -> Value { json!({ "success": true }) }
#[tauri::command]
pub fn get_merge_tasks(state: tauri::State<'_, AppState>) -> Value { Value::Array(state.merge_tasks.lock().clone()) }
#[tauri::command]
pub fn delete_merge_task(state: tauri::State<'_, AppState>, id: String) -> Value {
    state.merge_tasks.lock().retain(|t| t.get("id").and_then(|v| v.as_str()) != Some(&id));
    json!({ "success": true })
}

// ===== 设置、代理、动态策略包与自定义来源 =====
#[tauri::command]
pub async fn select_folder(app: AppHandle) -> Result<Value, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog().file().pick_folder(move |folder| {
        let _ = tx.send(folder.map(|f| f.to_string()));
    });
    match rx.await {
        Ok(Some(path)) => Ok(json!({ "success": true, "path": path, "canceled": false })),
        _ => Ok(json!({ "success": false, "canceled": true })),
    }
}

#[tauri::command]
pub fn get_settings(state: tauri::State<'_, AppState>) -> Value {
    state.store.get_settings()
}

#[tauri::command]
pub fn save_settings(app: AppHandle, state: tauri::State<'_, AppState>, settings: Value) -> Value {
    let concurrency_patch = settings
        .get("max_concurrent")
        .or_else(|| settings.get("concurrency"))
        .and_then(|v| v.as_u64());
    let update_pref_patch = settings
        .get("app_updates_enabled")
        .or_else(|| settings.get("auto_update"))
        .and_then(|v| v.as_bool());

    match state.store.save_settings(&settings) {
        Ok(updated) => {
            state.rebuild_http_client();
            if let Some(c) = concurrency_patch {
                state.downloader.set_max_concurrent(c as usize);
            }
            if let Some(enabled) = update_pref_patch {
                let _ = app.emit("app-update-preference", json!(enabled));
            }
            json!({ "success": true, "settings": updated })
        }
        Err(e) => json!({ "success": false, "error": e.to_string() }),
    }
}

#[tauri::command]
pub fn retry_save_store() -> Value { json!({ "success": true }) }

#[tauri::command]
pub fn get_proxy_status(state: tauri::State<'_, AppState>) -> Value {
    let s = state.store.get_settings();
    json!({
        "enabled": s.get("proxy_enabled").and_then(|v| v.as_bool()).unwrap_or(false),
        "mode": s.get("proxy_mode").and_then(|v| v.as_str()).unwrap_or("system"),
    })
}

#[tauri::command]
pub async fn test_proxy(draft: Value) -> Result<Value, String> {
    let enabled = draft.get("proxy_enabled").and_then(|v| v.as_bool()).unwrap_or(false);
    let mode = draft.get("proxy_mode").and_then(|v| v.as_str()).unwrap_or("system");
    let host = draft.get("proxy_host").and_then(|v| v.as_str()).unwrap_or("");
    let port = draft.get("proxy_port").and_then(|v| v.as_u64()).unwrap_or(7890) as u16;
    let user = draft.get("proxy_username").and_then(|v| v.as_str()).unwrap_or("");
    let pass = draft.get("proxy_password").and_then(|v| v.as_str()).unwrap_or("");
    let client = match build_http_client(enabled, mode, host, port, user, pass, 8) {
        Ok(c) => c,
        Err(e) => return Ok(json!({ "success": false, "error": format!("代理参数无效: {}", e) })),
    };
    match client.get(hongguo_web::SITE_ORIGIN).send().await {
        Ok(r) => Ok(json!({
            "success": true,
            "message": format!("连接成功 (HTTP {})", r.status()),
            "via": if !enabled || mode == "direct" { "(直连)".into() } else if mode == "custom" { format!("{}:{}", host, port) } else { "系统代理".into() },
        })),
        Err(e) => Ok(json!({ "success": false, "error": format!("连接失败: {}", e) })),
    }
}

#[tauri::command]
pub fn get_source_pack_status(state: tauri::State<'_, AppState>) -> Value {
    source_pack::get_status(&state.store)
}

#[tauri::command]
pub fn set_source_pack_enabled(app: AppHandle, state: tauri::State<'_, AppState>, enabled: bool) -> Value {
    let st = source_pack::set_enabled(&state.store, enabled);
    let _ = app.emit("source-pack-status", &st);
    st
}

#[tauri::command]
pub async fn check_source_pack(app: AppHandle, state: tauri::State<'_, AppState>) -> Result<Value, String> {
    let st = source_pack::check_remote_pack(&state.client(), &state.store).await;
    let _ = app.emit("source-pack-status", &st);
    Ok(st)
}

#[tauri::command]
pub fn rollback_source_pack(app: AppHandle, state: tauri::State<'_, AppState>) -> Value {
    let st = source_pack::rollback(&state.store);
    let _ = app.emit("source-pack-status", &st);
    st
}

#[tauri::command]
pub fn get_playback_source_order(state: tauri::State<'_, AppState>) -> Value {
    let s = state.store.get_settings();
    json!({
        "order": source_order_from_settings(&s),
        "disabled": s.get("disabled_sources").cloned().unwrap_or(json!([])),
    })
}

#[tauri::command]
pub fn set_playback_source_order(state: tauri::State<'_, AppState>, order: Value) -> Value {
    let _ = state.store.save_settings(&json!({ "source_order": order }));
    get_playback_source_order(state)
}

#[tauri::command]
pub async fn test_playback_source(state: tauri::State<'_, AppState>, source_id: String) -> Result<Value, String> {
    let client = state.client();
    let ok = match source_id.as_str() {
        "web" => hongguo_web::browse_list(&client, "real-drama", "", 1, false).await.get("success").and_then(|v| v.as_bool()) == Some(true),
        _ => hongguo_web::search(&client, "短剧", 1).await.get("success").and_then(|v| v.as_bool()) == Some(true),
    };
    Ok(json!({ "success": ok, "sourceId": source_id }))
}

#[tauri::command]
pub fn get_custom_sources(state: tauri::State<'_, AppState>) -> Value {
    let list = state
        .store
        .get_kv("custom_sources")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    json!({ "success": true, "sources": list })
}

#[tauri::command]
pub fn save_custom_source(app: AppHandle, state: tauri::State<'_, AppState>, draft: Value) -> Value {
    let name = draft.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let url = draft.get("url").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if name.is_empty() || (!url.starts_with("https://") && !url.starts_with("http://")) {
        return json!({ "success": false, "error": "请填写有效的来源名称与 http/https 接口地址" });
    }
    let enabled = draft.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
    let given_id = draft.get("id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let id = if given_id.is_empty() {
        format!("custom:{}", uuid::Uuid::new_v4())
    } else {
        given_id
    };
    let entry = json!({
        "id": id,
        "name": name,
        "url": url,
        "enabled": enabled,
    });
    let mut list = state.store.get_kv("custom_sources").and_then(|v| v.as_array().cloned()).unwrap_or_default();
    if let Some(pos) = list.iter().position(|x| x.get("id").and_then(|v| v.as_str()) == Some(entry["id"].as_str().unwrap_or(""))) {
        list[pos] = entry.clone();
    } else {
        list.push(entry.clone());
    }
    if let Err(e) = state.store.set_kv("custom_sources", &Value::Array(list)) {
        return json!({ "success": false, "error": e.to_string() });
    }
    let _ = app.emit("media-sources-changed", json!({}));
    json!({ "success": true, "source": entry })
}

#[tauri::command]
pub fn delete_custom_source(app: AppHandle, state: tauri::State<'_, AppState>, id: String) -> Value {
    let mut list = state.store.get_kv("custom_sources").and_then(|v| v.as_array().cloned()).unwrap_or_default();
    list.retain(|x| x.get("id").and_then(|v| v.as_str()) != Some(&id));
    let _ = state.store.set_kv("custom_sources", &Value::Array(list));
    let _ = app.emit("media-sources-changed", json!({}));
    json!({ "success": true })
}
#[tauri::command]
pub fn test_custom_source(_draft: Value) -> Value { json!({ "success": false, "error": "精简版暂未启用第三方 CMS 测试" }) }
#[tauri::command]
pub fn pick_custom_sources_import_file() -> Value { json!({ "canceled": true }) }
#[tauri::command]
pub fn preview_custom_sources_import(_text: String) -> Value { json!({ "success": false, "sources": [] }) }
#[tauri::command]
pub fn fetch_custom_sources_import_url(_url: String) -> Value { json!({ "success": false }) }
#[tauri::command]
pub fn import_custom_sources(_payload: Value) -> Value { json!({ "success": false }) }
#[tauri::command]
pub fn export_custom_sources(state: tauri::State<'_, AppState>) -> Value {
    let list = state
        .store
        .get_kv("custom_sources")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    json!({
        "success": true,
        "sources": list,
        "count": list.len(),
        "fileName": "hongguo-custom-sources.json",
    })
}

// ===== 诊断、回环检查、SQLite 状态 =====
#[tauri::command]
pub fn relink_downloads(_custom_dir: Option<String>) -> Value { json!({ "success": true, "relinked": 0 }) }
#[tauri::command]
pub async fn diagnose_local_play(state: tauri::State<'_, AppState>) -> Result<Value, String> {
    let url = format!("http://127.0.0.1:{}/stream/invalid/check", state.proxy.addr.port());
    let ok = match build_loopback_client(2) {
        Ok(c) => c.get(url).send().await.is_ok(),
        Err(_) => false,
    };
    Ok(json!({ "success": ok, "port": state.proxy.addr.port() }))
}
#[tauri::command]
pub fn rotate_device_fingerprint() -> Value {
    hongguo_app::rotate_device_identity();
    json!({ "success": true })
}
#[tauri::command]
pub fn fix_loopback_proxy() -> Value { json!({ "success": true }) }
#[tauri::command]
pub fn open_firewall_settings() -> Value {
    let _ = command_no_window("control").args(["/name", "Microsoft.WindowsFirewall"]).spawn();
    json!({ "success": true })
}
#[tauri::command]
pub fn hevc_cache_get(state: tauri::State<'_, AppState>) -> Value { state.hevc_cache.lock().clone() }
#[tauri::command]
pub fn hevc_cache_set(state: tauri::State<'_, AppState>, entry: Value) -> Value {
    *state.hevc_cache.lock() = entry;
    json!({ "success": true })
}
#[tauri::command]
pub fn media_stream_stats(state: tauri::State<'_, AppState>) -> Value {
    let (hits, misses, bytes, streams) = state.proxy.stats();
    json!({ "hits": hits, "misses": misses, "bytes": bytes, "streams": streams })
}
#[tauri::command]
pub fn sqlite_status(state: tauri::State<'_, AppState>) -> Value {
    serde_json::to_value(&state.store.health).unwrap_or(json!({}))
}

// ===== 公告与自更新 =====
#[tauri::command]
pub fn check_announcements(_options: Option<Value>) -> Value { json!({ "success": true, "announcement": Value::Null }) }
#[tauri::command]
pub fn get_current_announcement() -> Value { Value::Null }
#[tauri::command]
pub fn acknowledge_announcement(_payload: Value) -> Value { json!({ "success": true }) }
#[tauri::command]
pub fn dismiss_announcement(_payload: Value) -> Value { json!({ "success": true }) }
#[tauri::command]
pub fn get_announcement_preferences() -> Value { json!({ "enabled": false }) }
#[tauri::command]
pub fn set_announcement_preferences(_patch: Value) -> Value { json!({ "success": true }) }

#[tauri::command]
pub async fn check_app_update(app: AppHandle, state: tauri::State<'_, AppState>) -> Result<Value, String> {
    let s = state.store.get_settings();
    let enabled = s
        .get("app_updates_enabled")
        .or_else(|| s.get("auto_update"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if !enabled {
        return Ok(json!({ "enabled": false, "error": "更新检测已关闭，请在设置中开启并保存后重试。" }));
    }
    Ok(state.updater.check_for_updates(&app, env!("CARGO_PKG_VERSION")).await)
}

#[tauri::command]
pub fn open_app_update(app: AppHandle) -> Value {
    let repo = std::env::var("HONGGUO_UPDATE_REPO").unwrap_or_else(|_| updater::DEFAULT_GITHUB_REPO.to_string());
    open_external_url(app, format!("https://github.com/{}/releases/latest", repo))
}

#[tauri::command]
pub fn open_download_page(app: AppHandle) -> Value {
    open_app_update(app)
}

#[tauri::command]
pub fn get_app_update_state(state: tauri::State<'_, AppState>) -> Value {
    state.updater.get_state()
}

#[tauri::command]
pub async fn download_app_update(app: AppHandle, state: tauri::State<'_, AppState>) -> Result<Value, String> {
    Ok(state.updater.download_update(&app).await)
}

#[tauri::command]
pub fn cancel_app_update(app: AppHandle, state: tauri::State<'_, AppState>) -> Value {
    state.updater.cancel_update(&app)
}

#[tauri::command]
pub fn install_app_update(app: AppHandle, state: tauri::State<'_, AppState>) -> Value {
    state.updater.install_and_restart(&app)
}
