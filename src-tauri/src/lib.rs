#![recursion_limit = "256"]

pub mod commands;
pub mod download;
pub mod media;
pub mod sources;
pub mod storage;
pub mod updater;
pub mod util;
pub mod win_platform;

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use parking_lot::Mutex;
use serde_json::json;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager};

use commands::AppState;
use download::manager::DownloadManager;
use media::online_cache::OnlinePlayManager;
use media::proxy_server::start_media_proxy;
use storage::sqlite::SqliteStore;
use updater::AppUpdater;
use util::build_http_client;
use win_platform::{HotkeyManager, KeepAwakeManager, HOTKEY_ID_BOSS, HOTKEY_ID_PASSTHROUGH};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.show();
                let _ = win.unminimize();
                let _ = win.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let app_data_dir = app.path().app_data_dir()?;
            updater::spawn_cleanup_old_artifacts(app_data_dir.clone());

            let store = SqliteStore::open(&app_data_dir)?;
            let settings = store.get_settings();
            let enabled = settings.get("proxy_enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            let mode = settings.get("proxy_mode").and_then(|v| v.as_str()).unwrap_or("system");
            let host = settings.get("proxy_host").and_then(|v| v.as_str()).unwrap_or("");
            let port = settings.get("proxy_port").and_then(|v| v.as_u64()).unwrap_or(7890) as u16;
            let user = settings.get("proxy_username").and_then(|v| v.as_str()).unwrap_or("");
            let pass = store.get_proxy_password();
            let concurrency = settings
                .get("max_concurrent")
                .or_else(|| settings.get("concurrency"))
                .and_then(|v| v.as_u64())
                .unwrap_or(3) as usize;
            let saved_zoom = settings
                .get("ui_zoom")
                .and_then(|v| v.as_f64())
                .unwrap_or(1.0)
                .clamp(0.5, 2.0);
            let boss_enabled = settings.get("boss_key_enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            let boss_key = settings.get("boss_key").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let passthrough_key = settings
                .get("mouse_passthrough_key")
                .and_then(|v| v.as_str())
                .unwrap_or("CommandOrControl+Shift+T")
                .to_string();

            let client = build_http_client(enabled, mode, host, port, user, &pass, 20)?;
            let proxy = tauri::async_runtime::block_on(start_media_proxy(client.clone()))?;
            let downloader = DownloadManager::new(store.clone(), client.clone(), concurrency);
            let updater = AppUpdater::new(client.clone(), app_data_dir);
            let floating_window_label: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
            let hotkeys = HotkeyManager::start(app.handle().clone());
            let keep_awake = KeepAwakeManager::new();
            let quitting = Arc::new(AtomicBool::new(false));

            let boss_reg = if boss_enabled && !boss_key.trim().is_empty() {
                hotkeys.update_hotkey(HOTKEY_ID_BOSS, &boss_key).unwrap_or(false)
            } else {
                false
            };
            let pt_reg = if !passthrough_key.trim().is_empty() {
                hotkeys.update_hotkey(HOTKEY_ID_PASSTHROUGH, &passthrough_key).unwrap_or(false)
            } else {
                false
            };

            app.manage(AppState {
                store,
                proxy,
                online_play: OnlinePlayManager::new(),
                downloader,
                updater,
                client: Arc::new(Mutex::new(client)),
                hotkeys,
                keep_awake,
                quitting: quitting.clone(),
                merge_tasks: Arc::new(Mutex::new(Vec::new())),
                window_layout: Arc::new(Mutex::new("landscape".to_string())),
                window_zoom: Arc::new(Mutex::new(saved_zoom)),
                portrait_fitted: Arc::new(Mutex::new(false)),
                always_on_top: Arc::new(Mutex::new(false)),
                window_opacity: Arc::new(Mutex::new(1.0)),
                stealth_mode: Arc::new(Mutex::new(false)),
                mouse_passthrough: Arc::new(Mutex::new(false)),
                boss_key_registered: Arc::new(Mutex::new(boss_reg)),
                passthrough_key_registered: Arc::new(Mutex::new(pt_reg)),
                hevc_cache: Arc::new(Mutex::new(json!({ "status": "ok" }))),
                episode_cache: Arc::new(Mutex::new(HashMap::new())),
                floating_window_label: floating_window_label.clone(),
            });

            // 注册系统托盘（确保隐藏到托盘及鼠标穿透后可随时恢复）
            let tray_show = MenuItem::with_id(app, "show", "显示 / 恢复窗口", true, None::<&str>)?;
            let tray_unpt = MenuItem::with_id(app, "unpassthrough", "关闭鼠标穿透", true, None::<&str>)?;
            let tray_quit = MenuItem::with_id(app, "quit", "退出红果短剧", true, None::<&str>)?;
            let tray_menu = Menu::with_items(app, &[&tray_show, &tray_unpt, &tray_quit])?;
            let quitting_for_tray = quitting.clone();
            let mut tray_builder = TrayIconBuilder::with_id("main-tray")
                .menu(&tray_menu)
                .tooltip("红果短剧")
                .on_menu_event(move |app_handle, event| {
                    match event.id().as_ref() {
                        "show" => {
                            if let Some(win) = app_handle.get_webview_window("main") {
                                let _ = win.show();
                                let _ = win.unminimize();
                                let _ = win.set_focus();
                            }
                        }
                        "unpassthrough" => {
                            if let Some(st) = app_handle.try_state::<AppState>() {
                                *st.mouse_passthrough.lock() = false;
                                if let Some(win) = app_handle.get_webview_window("main") {
                                    let _ = win.set_ignore_cursor_events(false);
                                }
                                let cur_key = st
                                    .store
                                    .get_settings()
                                    .get("mouse_passthrough_key")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("CommandOrControl+Shift+T")
                                    .to_string();
                                let _ = app_handle.emit(
                                    "mouse-passthrough-state",
                                    json!({ "enabled": false, "key": cur_key }),
                                );
                            }
                        }
                        "quit" => {
                            quitting_for_tray.store(true, std::sync::atomic::Ordering::Relaxed);
                            if let Some(st) = app_handle.try_state::<AppState>() {
                                if let Some(label) = st.floating_window_label.lock().take() {
                                    if let Some(fwin) = app_handle.get_webview_window(&label) {
                                        let _ = fwin.close();
                                    }
                                }
                            }
                            app_handle.exit(0);
                        }
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app_handle = tray.app_handle();
                        if let Some(win) = app_handle.get_webview_window("main") {
                            let _ = win.show();
                            let _ = win.unminimize();
                            let _ = win.set_focus();
                        }
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray_builder = tray_builder.icon(icon.clone());
            }
            let _tray = tray_builder.build(app)?;

            let main_cfg = app
                .config()
                .app
                .windows
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("缺少主窗口配置"))?;
            let app_for_popup = app.handle().clone();
            let floating_label_for_popup = floating_window_label.clone();
            let popup_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));

            let main_win = tauri::WebviewWindowBuilder::from_config(app, &main_cfg)?
                .on_new_window(move |url, features| {
                    if url.as_str() != "about:blank" {
                        return tauri::webview::NewWindowResponse::Deny;
                    }
                    if let Some(prev) = floating_label_for_popup.lock().take() {
                        if let Some(old_win) = app_for_popup.get_webview_window(&prev) {
                            let _ = old_win.close();
                        }
                    }
                    let seq = popup_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    let label = format!("floating-player-{}", seq);
                    let blank_url: tauri::Url = "about:blank".parse().expect("about:blank");
                    let builder = tauri::WebviewWindowBuilder::new(
                        &app_for_popup,
                        label.clone(),
                        tauri::WebviewUrl::External(blank_url),
                    )
                    .window_features(features)
                    .title("红果短剧")
                    .decorations(true)
                    .always_on_top(true)
                    .resizable(true)
                    .min_inner_size(180.0, 120.0)
                    .on_navigation(|nav_url| nav_url.as_str() == "about:blank")
                    .on_document_title_changed(|w, title| {
                        let _ = w.set_title(&title);
                    });

                    match builder.build() {
                        Ok(win) => {
                            *floating_label_for_popup.lock() = Some(label.clone());
                            let label_for_destroy = label.clone();
                            let slot_for_destroy = floating_label_for_popup.clone();
                            win.on_window_event(move |event| {
                                if matches!(event, tauri::WindowEvent::Destroyed) {
                                    let mut g = slot_for_destroy.lock();
                                    if g.as_deref() == Some(label_for_destroy.as_str()) {
                                        *g = None;
                                    }
                                }
                            });
                            tauri::webview::NewWindowResponse::Create { window: win }
                        }
                        Err(_) => tauri::webview::NewWindowResponse::Deny,
                    }
                })
                .build()?;

            if (saved_zoom - 1.0).abs() > 0.001 {
                let _ = main_win.set_zoom(saved_zoom);
            }

            let app_for_main_close = app.handle().clone();
            let floating_label_for_main_close = floating_window_label;
            let quitting_for_close = quitting;
            main_win.on_window_event(move |event| {
                match event {
                    tauri::WindowEvent::CloseRequested { api, .. } => {
                        let is_quitting = quitting_for_close.load(std::sync::atomic::Ordering::Relaxed);
                        let tray_enabled = app_for_main_close
                            .try_state::<AppState>()
                            .map(|st| {
                                st.store
                                    .get_settings()
                                    .get("tray_enabled")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false)
                            })
                            .unwrap_or(false);
                        if !is_quitting && tray_enabled {
                            api.prevent_close();
                            if let Some(win) = app_for_main_close.get_webview_window("main") {
                                let _ = win.hide();
                            }
                            return;
                        }
                        if let Some(label) = floating_label_for_main_close.lock().take() {
                            if let Some(fwin) = app_for_main_close.get_webview_window(&label) {
                                let _ = fwin.close();
                            }
                        }
                    }
                    tauri::WindowEvent::Destroyed => {
                        if let Some(label) = floating_label_for_main_close.lock().take() {
                            if let Some(fwin) = app_for_main_close.get_webview_window(&label) {
                                let _ = fwin.close();
                            }
                        }
                    }
                    _ => {}
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_app_info,
            commands::get_playback_gpu_state,
            commands::set_interface_language,
            commands::open_external_url,
            commands::get_window_layout,
            commands::set_window_layout,
            commands::get_always_on_top,
            commands::set_always_on_top,
            commands::set_episode_panel_open,
            commands::change_window_zoom,
            commands::set_stealth_mode,
            commands::get_window_opacity,
            commands::set_window_opacity,
            commands::get_mouse_passthrough,
            commands::set_mouse_passthrough,
            commands::toggle_mouse_passthrough,
            commands::set_mouse_passthrough_key,
            commands::set_keep_awake,
            commands::get_portrait_fit,
            commands::fit_portrait_window,
            commands::save_video_screenshot,
            commands::hide_to_tray,
            commands::set_floating_player_aspect_ratio,
            commands::get_boss_key_state,
            commands::set_boss_key,
            commands::browse_categories,
            commands::get_media_sources,
            commands::set_builtin_source_enabled,
            commands::browse_list,
            commands::new_dramas_recommend,
            commands::new_dramas_calendar,
            commands::new_dramas_reservations,
            commands::search_series,
            commands::search_series_more,
            commands::search_suggest,
            commands::resolve_share_link,
            commands::generate_share_link,
            commands::find_series_sequels,
            commands::search_resolve,
            commands::hongguo_resolve,
            commands::play_series,
            commands::get_public_details,
            commands::get_episode_comments,
            commands::get_episode_danmaku,
            commands::get_series_list,
            commands::get_series_progress,
            commands::warm_series_progress,
            commands::get_series_episodes,
            commands::save_playback_position,
            commands::get_playback_position,
            commands::get_watch_history,
            commands::refresh_watch_history,
            commands::check_watch_history_item,
            commands::acknowledge_watch_updates,
            commands::remove_watch_history,
            commands::forget_series,
            commands::forget_all_series,
            commands::remove_series,
            commands::cleanup_watched_episode,
            commands::purge_empty_series,
            commands::restore_dismissed_series,
            commands::dismissed_count,
            commands::rescan_downloads,
            commands::dislike_series,
            commands::save_taste_preferences,
            commands::prepare_online_play,
            commands::promote_online_play,
            commands::release_online_play,
            commands::online_cache_status,
            commands::clear_series_playback_cache,
            commands::clear_online_cache,
            commands::transcode_for_playback,
            commands::promote_transcode_for_playback,
            commands::prepare_group_movie,
            commands::release_group_movie,
            commands::check_compat_cache,
            commands::cancel_transcode_for_playback,
            commands::compat_cache_status,
            commands::clear_compat_cache,
            commands::app_cache_status,
            commands::clear_app_cache,
            commands::decode_capability,
            commands::get_download_tasks,
            commands::get_queue_status,
            commands::download_single_episode,
            commands::download_following_episodes,
            commands::hongguo_download_batch,
            commands::stop_download,
            commands::retry_task,
            commands::retry_tasks,
            commands::pause_all,
            commands::resume_all,
            commands::delete_task,
            commands::delete_tasks,
            commands::delete_series_files,
            commands::delete_episode_file,
            commands::get_storage_usage,
            commands::delete_all_downloaded,
            commands::open_folder,
            commands::open_export_folder,
            commands::show_in_folder,
            commands::open_episode_external,
            commands::export_danmaku_only,
            commands::pause_text_export,
            commands::resume_text_export,
            commands::cancel_text_export,
            commands::get_ffmpeg_status,
            commands::detect_hardware_encoders,
            commands::inspect_merge_series,
            commands::merge_series,
            commands::merge_series_batch,
            commands::cancel_merge_batch,
            commands::get_merge_batch_status,
            commands::cancel_merge,
            commands::get_merge_tasks,
            commands::delete_merge_task,
            commands::select_folder,
            commands::get_settings,
            commands::save_settings,
            commands::retry_save_store,
            commands::get_proxy_status,
            commands::test_proxy,
            commands::get_source_pack_status,
            commands::set_source_pack_enabled,
            commands::check_source_pack,
            commands::rollback_source_pack,
            commands::get_playback_source_order,
            commands::set_playback_source_order,
            commands::test_playback_source,
            commands::get_custom_sources,
            commands::save_custom_source,
            commands::delete_custom_source,
            commands::test_custom_source,
            commands::pick_custom_sources_import_file,
            commands::preview_custom_sources_import,
            commands::fetch_custom_sources_import_url,
            commands::import_custom_sources,
            commands::export_custom_sources,
            commands::relink_downloads,
            commands::diagnose_local_play,
            commands::rotate_device_fingerprint,
            commands::fix_loopback_proxy,
            commands::open_firewall_settings,
            commands::hevc_cache_get,
            commands::hevc_cache_set,
            commands::media_stream_stats,
            commands::sqlite_status,
            commands::check_announcements,
            commands::get_current_announcement,
            commands::acknowledge_announcement,
            commands::dismiss_announcement,
            commands::get_announcement_preferences,
            commands::set_announcement_preferences,
            commands::check_app_update,
            commands::open_app_update,
            commands::open_download_page,
            commands::get_app_update_state,
            commands::download_app_update,
            commands::cancel_app_update,
            commands::install_app_update,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
