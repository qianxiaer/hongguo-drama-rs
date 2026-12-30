use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use futures_util::StreamExt;
use parking_lot::Mutex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;

use crate::media::decrypt_mp4::{decrypt_mp4_file, derive_key};
use crate::sources::fetch_play_url_unified;
use crate::storage::sqlite::SqliteStore;
use crate::util::sanitize_filename;

fn default_content_type() -> String {
    "1004".to_string()
}

pub fn normalize_task_status(status: &str) -> &'static str {
    match status {
        "queued" | "pending" => "pending",
        "downloading" => "downloading",
        "completed" => "completed",
        "failed" => "failed",
        _ => "stopped",
    }
}

pub fn format_episode_filename(template: &str, series_title: &str, vid_index: i64, ep_title: &str) -> String {
    let dir_name = sanitize_filename(series_title);
    let series_part = if dir_name.is_empty() { "未命名短剧" } else { dir_name.as_str() };
    let ep_num = format!("第{:03}集", vid_index);
    let raw_title = sanitize_filename(ep_title);
    let tpl = if template.trim().is_empty() {
        "剧名 集数"
    } else {
        template.trim()
    };
    let has_num = tpl.contains("集数");
    let mut name = tpl
        .replace("剧名", series_part)
        .replace("集数", &ep_num)
        .replace("标题", &raw_title);
    if !has_num {
        name = format!("{} {}", name, ep_num);
    }
    let normalized = name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("_");
    let clean = sanitize_filename(&normalized);
    let final_stem = if clean.is_empty() {
        format!("{}_{}", series_part, ep_num)
    } else {
        clean
    };
    format!("{}.mp4", final_stem)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DownloadTask {
    pub id: String,
    pub series_id: String,
    pub series_title: String,
    pub vid: String,
    pub vid_index: i64,
    pub title: String,
    pub cover: String,
    pub quality: String,
    #[serde(default = "default_content_type")]
    pub content_type: String,
    #[serde(default)]
    pub actual_quality: String,
    pub status: String, // pending | downloading | completed | failed | stopped
    pub progress: f64,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub save_path: String,
    pub error: String,
    #[serde(default)]
    pub start_time: i64,
    pub updated_at: i64,
}

impl DownloadTask {
    pub fn display_title(&self) -> String {
        let ep_title = self.title.trim();
        let series = if self.series_title.trim().is_empty() {
            "未命名短剧"
        } else {
            self.series_title.trim()
        };
        if ep_title.is_empty() {
            format!("《{}》第 {:03} 集", series, self.vid_index)
        } else {
            format!("《{}》第 {:03} 集 · {}", series, self.vid_index, ep_title)
        }
    }

    pub fn filename(&self) -> String {
        Path::new(&self.save_path)
            .file_name()
            .and_then(|s| s.to_str())
            .map(String::from)
            .unwrap_or_else(|| format!("第{:03}集.mp4", self.vid_index))
    }

    pub fn to_frontend_json(&self) -> Value {
        let status = normalize_task_status(&self.status);
        let pct = self.progress.round().clamp(0.0, 100.0) as i64;
        let start_time = if self.start_time > 0 { self.start_time } else { self.updated_at };
        json!({
            "id": self.id,
            "series_id": self.series_id,
            "series_title": self.series_title,
            "vid": self.vid,
            "vid_index": self.vid_index,
            "title": self.display_title(),
            "episodeTitle": self.title,
            "filename": self.filename(),
            "cover": self.cover,
            "quality": self.quality,
            "content_type": self.content_type,
            "actualQuality": self.actual_quality,
            "status": status,
            "progress": pct,
            "downloaded_bytes": self.downloaded_bytes,
            "receivedBytes": self.downloaded_bytes,
            "total_bytes": self.total_bytes,
            "totalBytes": self.total_bytes,
            "save_path": self.save_path,
            "error": self.error,
            "startTime": start_time,
            "updated_at": self.updated_at,
            "hongguoInfo": {
                "series_id": self.series_id,
                "series_title": self.series_title,
                "vid": self.vid,
                "vid_index": self.vid_index,
            },
            "videoInfo": {
                "cover": self.cover,
            }
        })
    }
}

struct SlotGuard {
    active: Arc<AtomicUsize>,
    notify: Arc<Notify>,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
        self.notify.notify_waiters();
    }
}

struct CancelFlagGuard {
    flags: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    id: String,
    flag: Arc<AtomicBool>,
}

impl Drop for CancelFlagGuard {
    fn drop(&mut self) {
        let mut map = self.flags.lock();
        if let Some(cur) = map.get(&self.id) {
            if Arc::ptr_eq(cur, &self.flag) {
                map.remove(&self.id);
            }
        }
    }
}

#[derive(Clone)]
pub struct DownloadManager {
    pub store: SqliteStore,
    pub client: Arc<Mutex<Client>>,
    tasks: Arc<Mutex<HashMap<String, DownloadTask>>>,
    cancel_flags: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    max_concurrent: Arc<AtomicUsize>,
    active_count: Arc<AtomicUsize>,
    slot_notify: Arc<Notify>,
    paused_all: Arc<AtomicBool>,
}

impl DownloadManager {
    pub fn new(store: SqliteStore, client: Client, concurrency: usize) -> Self {
        let mut map = HashMap::new();
        for item in store.list_downloads() {
            if let Ok(mut t) = serde_json::from_value::<DownloadTask>(item) {
                t.status = match t.status.as_str() {
                    "completed" => "completed".to_string(),
                    "failed" => "failed".to_string(),
                    _ => "stopped".to_string(),
                };
                if t.start_time == 0 {
                    t.start_time = t.updated_at;
                }
                if t.content_type.is_empty() {
                    t.content_type = default_content_type();
                }
                map.insert(t.id.clone(), t);
            }
        }
        Self {
            store,
            client: Arc::new(Mutex::new(client)),
            tasks: Arc::new(Mutex::new(map)),
            cancel_flags: Arc::new(Mutex::new(HashMap::new())),
            max_concurrent: Arc::new(AtomicUsize::new(concurrency.clamp(1, 10))),
            active_count: Arc::new(AtomicUsize::new(0)),
            slot_notify: Arc::new(Notify::new()),
            paused_all: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn set_client(&self, client: Client) {
        *self.client.lock() = client;
    }

    pub fn set_max_concurrent(&self, concurrency: usize) {
        self.max_concurrent.store(concurrency.clamp(1, 10), Ordering::Release);
        self.slot_notify.notify_waiters();
    }

    pub fn list_tasks(&self) -> Vec<Value> {
        let mut list: Vec<DownloadTask> = self.tasks.lock().values().cloned().collect();
        list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.vid_index.cmp(&b.vid_index)));
        list.into_iter().map(|t| t.to_frontend_json()).collect()
    }

    pub fn queue_status(&self) -> Value {
        let tasks = self.tasks.lock();
        let active = tasks.values().filter(|t| t.status == "downloading").count();
        let queued = tasks.values().filter(|t| t.status == "pending" || t.status == "queued").count();
        let completed = tasks.values().filter(|t| t.status == "completed").count();
        let stopped = tasks.values().filter(|t| t.status == "stopped" || t.status == "paused").count();
        let failed = tasks.values().filter(|t| t.status == "failed").count();
        json!({
            "paused": self.paused_all.load(Ordering::Relaxed),
            "active": active,
            "queued": queued,
            "maxConcurrent": self.max_concurrent.load(Ordering::Acquire),
            "postProcessing": 0,
            "cooldownUntil": 0,
            "completed": completed,
            "pausedCount": stopped,
            "stopped": stopped,
            "failed": failed,
            "total": tasks.len(),
        })
    }

    fn resolved_download_root(&self, settings: &Value) -> PathBuf {
        settings
            .get("root")
            .or_else(|| settings.get("download_dir"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(self.store.default_download_dir()))
    }

    pub fn enqueue(
        &self,
        app: &AppHandle,
        series_id: &str,
        series_title: &str,
        vid: &str,
        vid_index: i64,
        ep_title: &str,
        cover: &str,
        quality: &str,
        content_type: &str,
    ) -> Value {
        let id = format!("{}:{}", series_id, vid_index);
        if let Some(existing) = self.tasks.lock().get(&id).cloned() {
            if matches!(existing.status.as_str(), "downloading" | "pending" | "queued") {
                return existing.to_frontend_json();
            }
        }

        let settings = self.store.get_settings();
        let base_dir = self.resolved_download_root(&settings);
        let dir_name = {
            let s = sanitize_filename(series_title);
            if s.is_empty() { "未命名短剧".to_string() } else { s }
        };
        let template = settings
            .get("name_format")
            .or_else(|| settings.get("filename_format"))
            .and_then(|v| v.as_str())
            .unwrap_or("剧名 集数");
        let ep_name = format_episode_filename(template, series_title, vid_index, ep_title);
        let save_path = base_dir.join(&dir_name).join(&ep_name);
        let now = chrono::Utc::now().timestamp_millis();

        let task = DownloadTask {
            id: id.clone(),
            series_id: series_id.to_string(),
            series_title: series_title.to_string(),
            vid: vid.to_string(),
            vid_index,
            title: ep_title.to_string(),
            cover: cover.to_string(),
            quality: quality.to_string(),
            content_type: if content_type.trim().is_empty() {
                default_content_type()
            } else {
                content_type.trim().to_string()
            },
            actual_quality: String::new(),
            status: "pending".to_string(),
            progress: 0.0,
            downloaded_bytes: 0,
            total_bytes: 0,
            save_path: save_path.to_string_lossy().into_owned(),
            error: String::new(),
            start_time: now,
            updated_at: now,
        };

        let val = task.to_frontend_json();
        let _ = self.store.upsert_download(&serde_json::to_value(&task).unwrap_or_else(|_| val.clone()));
        self.tasks.lock().insert(id.clone(), task);
        let _ = app.emit("download-task-added", &val);
        let _ = app.emit("download-queue-changed", self.queue_status());

        self.spawn_worker(app.clone(), id);
        val
    }

    fn spawn_worker(&self, app: AppHandle, id: String) {
        let mgr = self.clone();
        let flag = Arc::new(AtomicBool::new(false));
        self.cancel_flags.lock().insert(id.clone(), flag.clone());

        tokio::spawn(async move {
            let _flag_guard = CancelFlagGuard {
                flags: mgr.cancel_flags.clone(),
                id: id.clone(),
                flag: flag.clone(),
            };

            loop {
                if flag.load(Ordering::Relaxed) || mgr.paused_all.load(Ordering::Relaxed) {
                    mgr.update_status(&app, &id, "stopped", None, None, None);
                    return;
                }
                let notified = mgr.slot_notify.notified();
                let cur = mgr.active_count.load(Ordering::Acquire);
                let max = mgr.max_concurrent.load(Ordering::Acquire).clamp(1, 10);
                if cur < max
                    && mgr
                        .active_count
                        .compare_exchange(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    break;
                }
                notified.await;
            }
            let _slot_guard = SlotGuard {
                active: mgr.active_count.clone(),
                notify: mgr.slot_notify.clone(),
            };

            if flag.load(Ordering::Relaxed) || mgr.paused_all.load(Ordering::Relaxed) {
                mgr.update_status(&app, &id, "stopped", None, None, None);
                return;
            }
            mgr.update_status(&app, &id, "downloading", Some(0.0), None, Some(String::new()));

            let Some(task) = mgr.tasks.lock().get(&id).cloned() else {
                return;
            };
            let settings = mgr.store.get_settings();
            let order: Vec<String> = settings
                .get("source_order")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let client = mgr.client.lock().clone();

            let prefer_h264 = task.quality == "compat"
                || settings.get("download_codec").and_then(|v| v.as_str()) != Some("hevc");
            let ct = if task.content_type.is_empty() { "1004" } else { task.content_type.as_str() };
            let play_res = fetch_play_url_unified(
                &client,
                &task.vid,
                Some(&task.series_id),
                ct,
                &task.quality,
                prefer_h264,
                &order,
            )
            .await;
            let info = match play_res {
                Ok(v) => v,
                Err(e) => {
                    mgr.update_status(&app, &id, "failed", None, None, Some(e.to_string()));
                    return;
                }
            };
            let actual_q = extract_actual_quality(&info);
            if !actual_q.is_empty() {
                if let Some(t) = mgr.tasks.lock().get_mut(&id) {
                    t.actual_quality = actual_q;
                }
            }

            let Some(url) = info.get("url").and_then(|v| v.as_str()) else {
                mgr.update_status(&app, &id, "failed", None, None, Some("未获取到有效下载地址".into()));
                return;
            };
            let spade_a = info
                .get("contentKey")
                .or_else(|| info.get("spadeA"))
                .and_then(|v| v.as_str())
                .map(String::from);

            let dst = PathBuf::from(&task.save_path);
            if let Some(parent) = dst.parent() {
                if let Err(e) = fs::create_dir_all(parent) {
                    mgr.update_status(&app, &id, "failed", None, None, Some(e.to_string()));
                    return;
                }
            }
            let part = dst.with_extension("mp4.part");
            let mut req = client.get(url);
            if let Some(ua) = info.get("userAgent").and_then(|v| v.as_str()) {
                req = req.header("User-Agent", ua);
            }
            if let Some(rf) = info.get("referer").and_then(|v| v.as_str()) {
                req = req.header("Referer", rf);
            }
            let resp = match req.send().await {
                Ok(r) if r.status().is_success() => r,
                Ok(r) => {
                    mgr.update_status(&app, &id, "failed", None, None, Some(format!("HTTP {}", r.status())));
                    return;
                }
                Err(e) => {
                    mgr.update_status(&app, &id, "failed", None, None, Some(e.to_string()));
                    return;
                }
            };

            let total = resp.content_length().unwrap_or(0);
            let mut file = match tokio::fs::File::create(&part).await {
                Ok(f) => f,
                Err(e) => {
                    mgr.update_status(&app, &id, "failed", None, None, Some(e.to_string()));
                    return;
                }
            };

            let mut stream = resp.bytes_stream();
            let mut downloaded: u64 = 0;
            let mut last_emit = std::time::Instant::now();
            while let Some(chunk_res) = stream.next().await {
                if flag.load(Ordering::Relaxed) || mgr.paused_all.load(Ordering::Relaxed) {
                    let _ = file.flush().await;
                    drop(file);
                    let _ = fs::remove_file(&part);
                    mgr.update_status(&app, &id, "stopped", None, None, None);
                    return;
                }
                let Ok(chunk) = chunk_res else {
                    drop(file);
                    let _ = fs::remove_file(&part);
                    mgr.update_status(&app, &id, "failed", None, None, Some("下载流读取中断".into()));
                    return;
                };
                if let Err(e) = file.write_all(&chunk).await {
                    drop(file);
                    let _ = fs::remove_file(&part);
                    mgr.update_status(&app, &id, "failed", None, None, Some(e.to_string()));
                    return;
                }
                downloaded += chunk.len() as u64;
                if last_emit.elapsed().as_millis() >= 250 {
                    let pct = if total > 0 { (downloaded as f64 / total as f64) * 100.0 } else { 0.0 };
                    mgr.update_status(&app, &id, "downloading", Some(pct), Some((downloaded, total)), None);
                    last_emit = std::time::Instant::now();
                }
            }
            let _ = file.flush().await;
            drop(file);

            if let Some(spade) = spade_a.filter(|s| !s.is_empty()) {
                if let Some(key) = derive_key(&spade) {
                    let part_c = part.clone();
                    let dec_tmp = dst.with_extension("mp4.dec");
                    let dec_c = dec_tmp.clone();
                    let dec_res = tokio::task::spawn_blocking(move || decrypt_mp4_file(&part_c, &dec_c, &key)).await;
                    match dec_res {
                        Ok(Ok(())) => {
                            let _ = fs::remove_file(&part);
                            if let Err(e) = fs::rename(&dec_tmp, &dst) {
                                mgr.update_status(&app, &id, "failed", None, None, Some(e.to_string()));
                                return;
                            }
                        }
                        Ok(Err(e)) => {
                            let _ = fs::remove_file(&part);
                            let _ = fs::remove_file(&dec_tmp);
                            mgr.update_status(&app, &id, "failed", None, None, Some(format!("解密失败: {}", e)));
                            return;
                        }
                        Err(e) => {
                            let _ = fs::remove_file(&part);
                            let _ = fs::remove_file(&dec_tmp);
                            mgr.update_status(&app, &id, "failed", None, None, Some(format!("解密任务异常: {}", e)));
                            return;
                        }
                    }
                } else if let Err(e) = fs::rename(&part, &dst) {
                    mgr.update_status(&app, &id, "failed", None, None, Some(e.to_string()));
                    return;
                }
            } else if let Err(e) = fs::rename(&part, &dst) {
                mgr.update_status(&app, &id, "failed", None, None, Some(e.to_string()));
                return;
            }

            let final_bytes = fs::metadata(&dst).map(|m| m.len()).unwrap_or(downloaded);
            mgr.update_status(&app, &id, "completed", Some(100.0), Some((final_bytes, final_bytes)), Some(String::new()));
        });
    }

    fn update_status(
        &self,
        app: &AppHandle,
        id: &str,
        status: &str,
        progress: Option<f64>,
        bytes: Option<(u64, u64)>,
        error: Option<String>,
    ) {
        let normalized = normalize_task_status(status);
        let mut tasks = self.tasks.lock();
        let Some(t) = tasks.get_mut(id) else {
            return;
        };
        t.status = normalized.to_string();
        if let Some(p) = progress {
            t.progress = p;
        }
        if let Some((d, tot)) = bytes {
            t.downloaded_bytes = d;
            t.total_bytes = tot;
        }
        if let Some(err) = error {
            t.error = err;
        }
        t.updated_at = chrono::Utc::now().timestamp_millis();
        let raw_val = serde_json::to_value(&*t).ok();
        let val = t.to_frontend_json();
        drop(tasks);

        if let Some(rv) = raw_val {
            let _ = self.store.upsert_download(&rv);
        }
        match normalized {
            "downloading" => {
                let _ = app.emit("download-progress", &val);
            }
            "completed" => {
                let _ = app.emit("download-completed", &val);
                let _ = app.emit("download-queue-changed", self.queue_status());
            }
            "failed" => {
                let _ = app.emit("download-failed", &val);
                let _ = app.emit("download-queue-changed", self.queue_status());
            }
            "stopped" => {
                let _ = app.emit("download-stopped", &val);
                let _ = app.emit("download-queue-changed", self.queue_status());
            }
            _ => {}
        }
    }

    pub fn stop(&self, app: &AppHandle, task_id: &str) {
        if let Some(flag) = self.cancel_flags.lock().get(task_id) {
            flag.store(true, Ordering::Relaxed);
        }
        self.slot_notify.notify_waiters();
        self.update_status(app, task_id, "stopped", None, None, None);
    }

    pub fn retry(&self, app: &AppHandle, task_id: &str) -> bool {
        let can_retry = {
            let tasks = self.tasks.lock();
            tasks
                .get(task_id)
                .map(|t| matches!(t.status.as_str(), "stopped" | "paused" | "failed"))
                .unwrap_or(false)
        };
        if !can_retry {
            return false;
        }
        self.paused_all.store(false, Ordering::Relaxed);
        self.update_status(app, task_id, "pending", Some(0.0), None, Some(String::new()));
        self.spawn_worker(app.clone(), task_id.to_string());
        true
    }

    pub fn pause_all(&self, app: &AppHandle) -> usize {
        self.paused_all.store(true, Ordering::Relaxed);
        let ids: Vec<String> = self
            .tasks
            .lock()
            .values()
            .filter(|t| matches!(t.status.as_str(), "downloading" | "pending" | "queued"))
            .map(|t| t.id.clone())
            .collect();
        let count = ids.len();
        for id in ids {
            self.stop(app, &id);
        }
        count
    }

    pub fn resume_all(&self, app: &AppHandle) -> usize {
        self.paused_all.store(false, Ordering::Relaxed);
        let ids: Vec<String> = self
            .tasks
            .lock()
            .values()
            .filter(|t| matches!(t.status.as_str(), "stopped" | "paused" | "failed"))
            .map(|t| t.id.clone())
            .collect();
        let mut count = 0usize;
        for id in ids {
            if self.retry(app, &id) {
                count += 1;
            }
        }
        count
    }

    pub fn delete(&self, app: &AppHandle, task_id: &str, delete_files: bool) -> (bool, u64) {
        if let Some(flag) = self.cancel_flags.lock().remove(task_id) {
            flag.store(true, Ordering::Relaxed);
        }
        self.slot_notify.notify_waiters();
        let removed = self.tasks.lock().remove(task_id);
        let Some(t) = removed else {
            return (false, 0);
        };
        let mut freed = 0u64;
        if delete_files && !t.save_path.is_empty() {
            let p = PathBuf::from(&t.save_path);
            for cand in [p.clone(), p.with_extension("mp4.part"), p.with_extension("mp4.dec")] {
                if let Ok(m) = fs::metadata(&cand) {
                    if m.is_file() && fs::remove_file(&cand).is_ok() {
                        freed += m.len();
                    }
                }
            }
        }
        let _ = self.store.delete_download(task_id);
        let _ = app.emit("download-queue-changed", self.queue_status());
        (true, freed)
    }

    pub fn delete_series_files(&self, app: &AppHandle, series_id: &str) -> (usize, u64) {
        let ids: Vec<String> = self
            .tasks
            .lock()
            .values()
            .filter(|t| t.series_id == series_id)
            .map(|t| t.id.clone())
            .collect();
        let mut count = 0usize;
        let mut freed = 0u64;
        for id in ids {
            let (ok, b) = self.delete(app, &id, true);
            if ok {
                count += 1;
                freed += b;
            }
        }
        let _ = self.store.delete_downloads_by_series(series_id);
        (count, freed)
    }

    pub fn delete_all_downloaded(&self, app: &AppHandle) -> (usize, u64) {
        self.paused_all.store(true, Ordering::Relaxed);
        {
            let mut flags = self.cancel_flags.lock();
            for (_, flag) in flags.drain() {
                flag.store(true, Ordering::Relaxed);
            }
        }
        self.slot_notify.notify_waiters();

        let all_tasks: Vec<DownloadTask> = {
            let mut tasks = self.tasks.lock();
            tasks.drain().map(|(_, v)| v).collect()
        };

        let mut count = 0usize;
        let mut freed = 0u64;
        for t in all_tasks {
            if !t.save_path.is_empty() {
                let p = PathBuf::from(&t.save_path);
                for cand in [p.clone(), p.with_extension("mp4.part"), p.with_extension("mp4.dec")] {
                    if let Ok(m) = fs::metadata(&cand) {
                        if m.is_file() && fs::remove_file(&cand).is_ok() {
                            freed += m.len();
                            if cand == p {
                                count += 1;
                            }
                        }
                    }
                }
            }
        }
        let _ = self.store.clear_all_downloads();
        self.paused_all.store(false, Ordering::Relaxed);
        let _ = app.emit("download-queue-changed", self.queue_status());
        (count, freed)
    }

    pub fn rescan_downloads(&self, app: &AppHandle) -> usize {
        let settings = self.store.get_settings();
        let root = self.resolved_download_root(&settings);
        let mut scan_roots = vec![root.clone()];
        let nested = root.join("红果短剧");
        if nested.is_dir() {
            scan_roots.push(nested);
        }

        let lib = self
            .store
            .get_kv("library_series")
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        let mut title_to_series: HashMap<String, (String, String, String, HashMap<i64, (String, String)>)> = HashMap::new();
        for (sid, entry) in lib {
            let stitle = entry
                .get("series_title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if stitle.is_empty() {
                continue;
            }
            let cover = entry.get("cover").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let mut ep_map = HashMap::new();
            if let Some(eps) = entry.get("episodes").and_then(|v| v.as_array()) {
                for ep in eps {
                    let idx = ep.get("vid_index").and_then(|v| v.as_i64()).unwrap_or(0);
                    let vid = ep.get("vid").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let etitle = ep.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    if idx > 0 {
                        ep_map.insert(idx, (vid, etitle));
                    }
                }
            }
            title_to_series.insert(sanitize_filename(&stitle), (sid, stitle, cover, ep_map));
        }

        let existing_paths: std::collections::HashSet<String> = self
            .tasks
            .lock()
            .values()
            .map(|t| t.save_path.clone())
            .collect();

        let mut added = 0usize;
        let now = chrono::Utc::now().timestamp_millis();
        for base in scan_roots {
            let Ok(dirs) = fs::read_dir(&base) else { continue };
            for dir_ent in dirs.flatten() {
                let dir_path = dir_ent.path();
                if !dir_path.is_dir() {
                    continue;
                }
                let dir_name = dir_ent.file_name().to_string_lossy().to_string();
                let Some((sid, stitle, cover, ep_map)) = title_to_series.get(&dir_name) else {
                    continue;
                };
                let Ok(files) = fs::read_dir(&dir_path) else { continue };
                for file_ent in files.flatten() {
                    let fpath = file_ent.path();
                    if !fpath.is_file() || fpath.extension().and_then(|e| e.to_str()) != Some("mp4") {
                        continue;
                    }
                    let fstr = fpath.to_string_lossy().into_owned();
                    if existing_paths.contains(&fstr) {
                        continue;
                    }
                    let fname = file_ent.file_name().to_string_lossy().to_string();
                    let Some(idx) = parse_episode_index_from_filename(&fname) else {
                        continue;
                    };
                    let task_id = format!("{}:{}", sid, idx);
                    if self.tasks.lock().contains_key(&task_id) {
                        continue;
                    }
                    let size = fs::metadata(&fpath).map(|m| m.len()).unwrap_or(0);
                    let (vid, ep_title) = ep_map.get(&idx).cloned().unwrap_or_default();
                    let task = DownloadTask {
                        id: task_id.clone(),
                        series_id: sid.clone(),
                        series_title: stitle.clone(),
                        vid,
                        vid_index: idx,
                        title: ep_title,
                        cover: cover.clone(),
                        quality: "auto".into(),
                        content_type: default_content_type(),
                        actual_quality: String::new(),
                        status: "completed".into(),
                        progress: 100.0,
                        downloaded_bytes: size,
                        total_bytes: size,
                        save_path: fstr,
                        error: String::new(),
                        start_time: now,
                        updated_at: now,
                    };
                    if let Ok(raw) = serde_json::to_value(&task) {
                        let _ = self.store.upsert_download(&raw);
                    }
                    self.tasks.lock().insert(task_id, task);
                    added += 1;
                }
            }
        }
        if added > 0 {
            let _ = app.emit("download-queue-changed", self.queue_status());
        }
        added
    }

    pub fn get_task_path(&self, task_id: &str) -> Option<PathBuf> {
        self.tasks.lock().get(task_id).map(|t| PathBuf::from(&t.save_path))
    }

    pub fn has_downloaded_files(&self, series_id: &str) -> bool {
        self.tasks
            .lock()
            .values()
            .any(|t| t.series_id == series_id && t.status == "completed" && Path::new(&t.save_path).is_file())
    }

    pub fn completed_files_for_series(&self, series_id: &str) -> Vec<(i64, PathBuf)> {
        let mut items: Vec<(i64, PathBuf)> = self
            .tasks
            .lock()
            .values()
            .filter(|t| t.series_id == series_id && t.status == "completed")
            .map(|t| (t.vid_index, PathBuf::from(&t.save_path)))
            .filter(|(_, p)| p.is_file())
            .collect();
        items.sort_by_key(|(idx, _)| *idx);
        items
    }

    pub fn pending_count_for_series(&self, series_id: &str) -> usize {
        self.tasks
            .lock()
            .values()
            .filter(|t| {
                t.series_id == series_id
                    && matches!(t.status.as_str(), "pending" | "queued" | "downloading")
            })
            .count()
    }

    pub fn storage_usage(&self) -> Value {
        let mut by_series: HashMap<String, (usize, u64)> = HashMap::new();
        let mut total_bytes: u64 = 0;
        let mut total_files: usize = 0;

        for t in self.tasks.lock().values() {
            if t.status == "completed" && !t.save_path.is_empty() {
                if let Ok(m) = fs::metadata(&t.save_path) {
                    if m.is_file() {
                        let len = m.len();
                        total_bytes += len;
                        total_files += 1;
                        let entry = by_series.entry(t.series_id.clone()).or_insert((0, 0));
                        entry.0 += 1;
                        entry.1 += len;
                    }
                }
            }
        }

        let series: Vec<Value> = by_series
            .into_iter()
            .map(|(sid, (files, bytes))| {
                json!({
                    "series_id": sid,
                    "files": files,
                    "bytes": bytes,
                    "merged": 0,
                })
            })
            .collect();

        json!({
            "success": true,
            "series": series,
            "totalFiles": total_files,
            "totalBytes": total_bytes,
            "files": total_files,
            "bytes": total_bytes,
        })
    }
}

fn extract_actual_quality(info: &Value) -> String {
    if let Some(q) = info.get("quality").and_then(|v| v.as_str()) {
        let trimmed = q.trim();
        if trimmed.ends_with('p') || trimmed.ends_with('P') {
            return trimmed.to_ascii_lowercase();
        }
        if let Ok(n) = trimmed.parse::<u64>() {
            if n > 0 {
                return format!("{}p", n);
            }
        }
    }
    if let Some(h) = info.get("height").and_then(|v| v.as_i64()) {
        if h > 0 {
            return format!("{}p", h);
        }
    }
    String::new()
}

fn parse_episode_index_from_filename(name: &str) -> Option<i64> {
    if let Some(pos) = name.find('第') {
        let rest = &name[pos + '第'.len_utf8()..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            return digits.parse::<i64>().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_to_frontend_json_matches_download_manager_contract() {
        let task = DownloadTask {
            id: "123456:3".into(),
            series_id: "123456".into(),
            series_title: "家妻李清照".into(),
            vid: "999999".into(),
            vid_index: 3,
            title: "初入汴京".into(),
            cover: "https://example.com/c.jpg".into(),
            quality: "1080p".into(),
            content_type: "1001".into(),
            actual_quality: "1080p".into(),
            status: "queued".into(),
            progress: 42.6,
            downloaded_bytes: 1024,
            total_bytes: 2048,
            save_path: r"C:\Downloads\家妻李清照\家妻李清照_第003集.mp4".into(),
            error: String::new(),
            start_time: 1700000000000,
            updated_at: 1700000001000,
        };
        let v = task.to_frontend_json();
        assert_eq!(v.get("status").and_then(|x| x.as_str()), Some("pending"));
        assert_eq!(v.get("progress").and_then(|x| x.as_i64()), Some(43));
        assert_eq!(v.get("receivedBytes").and_then(|x| x.as_u64()), Some(1024));
        assert_eq!(v.get("totalBytes").and_then(|x| x.as_u64()), Some(2048));
        assert_eq!(v.get("startTime").and_then(|x| x.as_i64()), Some(1700000000000));
        assert_eq!(v.get("actualQuality").and_then(|x| x.as_str()), Some("1080p"));
        assert_eq!(v.get("filename").and_then(|x| x.as_str()), Some("家妻李清照_第003集.mp4"));
        assert_eq!(v.pointer("/hongguoInfo/series_id").and_then(|x| x.as_str()), Some("123456"));
        assert_eq!(v.pointer("/hongguoInfo/vid_index").and_then(|x| x.as_i64()), Some(3));
        assert_eq!(v.pointer("/videoInfo/cover").and_then(|x| x.as_str()), Some("https://example.com/c.jpg"));
    }

    #[test]
    fn storage_usage_aggregates_by_series_for_existing_files() {
        let dir = std::env::temp_dir().join(format!("hg_dl_usage_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let store = SqliteStore::open(&dir).unwrap();
        let f1 = dir.join("ep1.mp4");
        let f2 = dir.join("ep2.mp4");
        fs::write(&f1, vec![0u8; 100]).unwrap();
        fs::write(&f2, vec![0u8; 250]).unwrap();

        let client = Client::new();
        let mgr = DownloadManager::new(store, client, 3);
        let mk = |id: &str, sid: &str, idx: i64, p: &Path| DownloadTask {
            id: id.into(),
            series_id: sid.into(),
            series_title: "剧A".into(),
            vid: "1".into(),
            vid_index: idx,
            title: String::new(),
            cover: String::new(),
            quality: "auto".into(),
            content_type: "1004".into(),
            actual_quality: "720p".into(),
            status: "completed".into(),
            progress: 100.0,
            downloaded_bytes: 0,
            total_bytes: 0,
            save_path: p.to_string_lossy().into_owned(),
            error: String::new(),
            start_time: 1,
            updated_at: 1,
        };
        mgr.tasks.lock().insert("100:1".into(), mk("100:1", "100", 1, &f1));
        mgr.tasks.lock().insert("200:2".into(), mk("200:2", "200", 2, &f2));

        let usage = mgr.storage_usage();
        assert_eq!(usage.get("success").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(usage.get("totalFiles").and_then(|v| v.as_u64()), Some(2));
        assert_eq!(usage.get("totalBytes").and_then(|v| v.as_u64()), Some(350));
        let arr = usage.get("series").and_then(|v| v.as_array()).unwrap();
        assert_eq!(arr.len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_episode_filename_prevents_episode_overwrite() {
        let f1 = format_episode_filename("剧名", "我的短剧", 1, "第一天");
        assert!(f1.contains("第001集"));
        let f2 = format_episode_filename("剧名 集数 标题", "我的短剧", 12, "反转");
        assert_eq!(f2, "我的短剧_第012集_反转.mp4");
    }
}
