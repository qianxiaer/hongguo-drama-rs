use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use bytes::Bytes;
use parking_lot::Mutex;
use reqwest::header;
use reqwest::Client;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};
use tokio::sync::Notify;
use uuid::Uuid;

use super::decrypt_mp4::{decrypt_mp4_buffer, derive_key};
use super::proxy_server::{MediaProxyState, StreamSource};
use crate::sources;
use crate::util::is_public_media_url;

pub const MAX_ONLINE_CACHE_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_SINGLE_EPISODE_BYTES: u64 = 256 * 1024 * 1024;

pub type CacheKey = (String, String, bool); // (vid, quality, prefer_h264)

#[derive(Clone, Debug)]
pub struct PrepareOnlineParams {
    pub request_id: String,
    pub vid: String,
    pub series_id: String,
    pub vid_index: i64,
    pub content_type: String,
    pub quality: String,
    pub prefer_h264: bool,
    pub prefetch: bool,
    pub force: bool,
    pub source_order: Vec<String>,
}

#[derive(Clone)]
struct CacheEntry {
    bytes: Bytes,
    size: usize,
    codec: String,
    quality: String,
    play_source: String,
    series_id: String,
    last_used: Instant,
}

#[derive(Clone)]
enum PreparedPayload {
    Buffered {
        bytes: Bytes,
        codec: String,
        quality: String,
        play_source: String,
    },
    Streaming {
        url: String,
        user_agent: String,
        referer: String,
        codec: String,
        quality: String,
        play_source: String,
    },
    Failed {
        error: String,
        code: Option<String>,
    },
}

#[derive(Clone)]
struct ProgressSnapshot {
    received: u64,
    total: u64,
    percent: u64,
    bytes_per_second: f64,
    phase: &'static str,
}

struct InFlightJob {
    vid: String,
    series_id: String,
    vid_index: i64,
    cancelled: AtomicBool,
    notify: Notify,
    result: Mutex<Option<PreparedPayload>>,
    last_progress: Mutex<Option<ProgressSnapshot>>,
}

struct SessionEntry {
    request_id: String,
    cache_key: CacheKey,
    series_id: String,
    vid: String,
    vid_index: i64,
    prefetch: bool,
    job: Option<Arc<InFlightJob>>,
}

#[derive(Default)]
struct InnerState {
    cache: HashMap<CacheKey, CacheEntry>,
    cache_order: VecDeque<CacheKey>,
    cache_bytes: usize,
    in_flight: HashMap<CacheKey, Arc<InFlightJob>>,
    sessions: HashMap<String, SessionEntry>,
}

impl InnerState {
    fn insert_cache(&mut self, key: CacheKey, entry: CacheEntry) {
        if entry.size == 0 || entry.size > MAX_ONLINE_CACHE_BYTES {
            return;
        }
        if let Some(old) = self.cache.remove(&key) {
            self.cache_bytes = self.cache_bytes.saturating_sub(old.size);
        }
        self.cache_order.retain(|k| k != &key);
        self.cache_bytes += entry.size;
        self.cache.insert(key.clone(), entry);
        self.cache_order.push_back(key);
        self.evict_lru();
    }

    fn touch_cache(&mut self, key: &CacheKey) -> Option<CacheEntry> {
        let entry = self.cache.get_mut(key)?;
        entry.last_used = Instant::now();
        let cloned = entry.clone();
        self.cache_order.retain(|k| k != key);
        self.cache_order.push_back(key.clone());
        Some(cloned)
    }

    fn remove_cache(&mut self, key: &CacheKey) {
        if let Some(old) = self.cache.remove(key) {
            self.cache_bytes = self.cache_bytes.saturating_sub(old.size);
        }
        self.cache_order.retain(|k| k != key);
    }

    fn evict_lru(&mut self) {
        while self.cache_bytes > MAX_ONLINE_CACHE_BYTES {
            if let Some(oldest) = self.cache_order.pop_front() {
                if let Some(removed) = self.cache.remove(&oldest) {
                    self.cache_bytes = self.cache_bytes.saturating_sub(removed.size);
                }
            } else {
                break;
            }
        }
    }
}

#[derive(Clone)]
pub struct OnlinePlayManager {
    inner: Arc<Mutex<InnerState>>,
}

impl Default for OnlinePlayManager {
    fn default() -> Self {
        Self::new()
    }
}

impl OnlinePlayManager {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(InnerState::default())),
        }
    }

    pub fn stats(&self) -> (usize, usize) {
        let g = self.inner.lock();
        (g.cache.len(), g.cache_bytes)
    }

    pub fn promote(&self, app: &AppHandle, request_id: &str) {
        if request_id.is_empty() {
            return;
        }
        let mut emit_info: Option<(String, String, i64, String, ProgressSnapshot)> = None;
        {
            let mut g = self.inner.lock();
            for s in g.sessions.values_mut() {
                if s.request_id == request_id {
                    s.prefetch = false;
                    if let Some(job) = s.job.as_ref() {
                        if let Some(snap) = job.last_progress.lock().clone() {
                            emit_info = Some((
                                s.vid.clone(),
                                s.series_id.clone(),
                                s.vid_index,
                                s.request_id.clone(),
                                snap,
                            ));
                        }
                    }
                }
            }
        }
        if let Some((vid, series_id, vid_index, req_id, snap)) = emit_info {
            emit_progress(app, &vid, &series_id, vid_index, &req_id, &snap);
        }
    }

    pub fn release(
        &self,
        proxy: &MediaProxyState,
        request_id: Option<&str>,
        stream_id: Option<&str>,
    ) {
        let req_filter = request_id.filter(|s| !s.is_empty());
        let stream_filter = stream_id.filter(|s| !s.is_empty());
        if req_filter.is_none() && stream_filter.is_none() {
            return;
        }

        let (removed_streams, jobs_to_cancel) = {
            let mut g = self.inner.lock();
            let matching_ids: Vec<String> = g
                .sessions
                .iter()
                .filter(|(sid, s)| {
                    stream_filter.map(|f| f == sid.as_str()).unwrap_or(false)
                        || req_filter.map(|f| f == s.request_id.as_str()).unwrap_or(false)
                })
                .map(|(sid, _)| sid.clone())
                .collect();

            let mut touched_jobs: Vec<(CacheKey, Arc<InFlightJob>)> = Vec::new();
            for sid in &matching_ids {
                if let Some(sess) = g.sessions.remove(sid) {
                    if let Some(job) = sess.job {
                        touched_jobs.push((sess.cache_key, job));
                    }
                }
            }

            let mut cancel_jobs: Vec<Arc<InFlightJob>> = Vec::new();
            for (ckey, job) in touched_jobs {
                let still_referenced = g.sessions.values().any(|s| {
                    s.job
                        .as_ref()
                        .map(|j| Arc::ptr_eq(j, &job))
                        .unwrap_or(false)
                });
                if !still_referenced {
                    if let Some(cur) = g.in_flight.get(&ckey) {
                        if Arc::ptr_eq(cur, &job) {
                            g.in_flight.remove(&ckey);
                        }
                    }
                    cancel_jobs.push(job);
                }
            }
            (matching_ids, cancel_jobs)
        };

        for sid in removed_streams {
            proxy.remove_source(&sid);
        }
        for job in jobs_to_cancel {
            job.cancelled.store(true, Ordering::SeqCst);
            job.notify.notify_waiters();
        }
    }

    pub fn clear_series(&self, proxy: &MediaProxyState, series_id: &str) {
        let (removed_streams, jobs_to_cancel) = {
            let mut g = self.inner.lock();
            let matching_ids: Vec<String> = g
                .sessions
                .iter()
                .filter(|(_, s)| s.series_id == series_id)
                .map(|(sid, _)| sid.clone())
                .collect();
            let mut cancel_jobs: Vec<Arc<InFlightJob>> = Vec::new();
            for sid in &matching_ids {
                if let Some(sess) = g.sessions.remove(sid) {
                    if let Some(job) = sess.job {
                        if let Some(cur) = g.in_flight.get(&sess.cache_key) {
                            if Arc::ptr_eq(cur, &job) {
                                g.in_flight.remove(&sess.cache_key);
                            }
                        }
                        cancel_jobs.push(job);
                    }
                }
            }
            let cache_keys: Vec<CacheKey> = g
                .cache
                .iter()
                .filter(|(_, entry)| entry.series_id == series_id)
                .map(|(k, _)| k.clone())
                .collect();
            for k in cache_keys {
                g.remove_cache(&k);
            }
            (matching_ids, cancel_jobs)
        };

        for sid in removed_streams {
            proxy.remove_source(&sid);
        }
        for job in jobs_to_cancel {
            job.cancelled.store(true, Ordering::SeqCst);
            job.notify.notify_waiters();
        }
    }

    pub fn clear_all(&self, proxy: &MediaProxyState) {
        let (removed_streams, jobs_to_cancel) = {
            let mut g = self.inner.lock();
            let sids: Vec<String> = g.sessions.keys().cloned().collect();
            let jobs: Vec<Arc<InFlightJob>> = g.in_flight.values().cloned().collect();
            g.sessions.clear();
            g.in_flight.clear();
            g.cache.clear();
            g.cache_order.clear();
            g.cache_bytes = 0;
            (sids, jobs)
        };

        for sid in removed_streams {
            proxy.remove_source(&sid);
        }
        proxy.clear_all();
        for job in jobs_to_cancel {
            job.cancelled.store(true, Ordering::SeqCst);
            job.notify.notify_waiters();
        }
    }

    pub async fn prepare(
        &self,
        app: &AppHandle,
        client: &Client,
        proxy: &MediaProxyState,
        params: PrepareOnlineParams,
    ) -> Value {
        let stream_id = format!(
            "online_{}_{}",
            params.vid.replace(':', "_"),
            Uuid::new_v4().simple()
        );
        let cache_key: CacheKey = (
            params.vid.clone(),
            params.quality.clone(),
            params.prefer_h264,
        );

        let (hit_entry, job_opt, join_progress, should_spawn) = {
            let mut g = self.inner.lock();
            if params.force {
                g.remove_cache(&cache_key);
            }
            if let Some(entry) = if params.force { None } else { g.touch_cache(&cache_key) } {
                g.sessions.insert(
                    stream_id.clone(),
                    SessionEntry {
                        request_id: params.request_id.clone(),
                        cache_key: cache_key.clone(),
                        series_id: params.series_id.clone(),
                        vid: params.vid.clone(),
                        vid_index: params.vid_index,
                        prefetch: params.prefetch,
                        job: None,
                    },
                );
                (Some(entry), None, None, false)
            } else {
                // 没有缓存，检查可复用的 in-flight 任务
                let existing_job = if !params.force {
                    g.in_flight
                        .get(&cache_key)
                        .filter(|j| !j.cancelled.load(Ordering::Relaxed))
                        .cloned()
                } else {
                    None
                };

                if let Some(job) = existing_job {
                    let snap = if !params.prefetch {
                        job.last_progress.lock().clone()
                    } else {
                        None
                    };
                    g.sessions.insert(
                        stream_id.clone(),
                        SessionEntry {
                            request_id: params.request_id.clone(),
                            cache_key: cache_key.clone(),
                            series_id: params.series_id.clone(),
                            vid: params.vid.clone(),
                            vid_index: params.vid_index,
                            prefetch: params.prefetch,
                            job: Some(job.clone()),
                        },
                    );
                    (None, Some(job), snap, false)
                } else {
                    let job = Arc::new(InFlightJob {
                        vid: params.vid.clone(),
                        series_id: params.series_id.clone(),
                        vid_index: params.vid_index,
                        cancelled: AtomicBool::new(false),
                        notify: Notify::new(),
                        result: Mutex::new(None),
                        last_progress: Mutex::new(None),
                    });
                    g.in_flight.insert(cache_key.clone(), job.clone());
                    g.sessions.insert(
                        stream_id.clone(),
                        SessionEntry {
                            request_id: params.request_id.clone(),
                            cache_key: cache_key.clone(),
                            series_id: params.series_id.clone(),
                            vid: params.vid.clone(),
                            vid_index: params.vid_index,
                            prefetch: params.prefetch,
                            job: Some(job.clone()),
                        },
                    );
                    (None, Some(job), None, true)
                }
            }
        };

        // 若 hit_entry 命中，立即零拷贝注册并返回
        if let Some(entry) = hit_entry {
            let stream_url = proxy.register_bytes(stream_id.clone(), entry.bytes, "video/mp4");
            return json!({
                "success": true,
                "url": stream_url,
                "streamId": stream_id,
                "streamKey": stream_id,
                "size": entry.size,
                "cached": true,
                "streaming": false,
                "codec": entry.codec,
                "quality": entry.quality,
                "source": entry.play_source,
                "playSource": entry.play_source,
            });
        }

        let job = job_opt.expect("job initialized when cache missed");

        if let Some(snap) = join_progress {
            emit_progress(
                app,
                &params.vid,
                &params.series_id,
                params.vid_index,
                &params.request_id,
                &snap,
            );
        }

        if should_spawn {
            spawn_prepare_job(
                self.inner.clone(),
                app.clone(),
                client.clone(),
                cache_key.clone(),
                params.clone(),
                job.clone(),
            );
        }

        // 异步等待后台任务完成或本会话被 release 取消
        let payload = loop {
            let notified = job.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Some(res) = job.result.lock().as_ref().cloned() {
                break res;
            }
            {
                let g = self.inner.lock();
                if !g.sessions.contains_key(&stream_id) || job.cancelled.load(Ordering::Relaxed) {
                    return json!({
                        "success": false,
                        "error": "已取消播放",
                        "cancelled": true
                    });
                }
            }
            notified.await;
        };

        // 等待期间可能已经被 release() 释放
        if !self.inner.lock().sessions.contains_key(&stream_id) {
            return json!({
                "success": false,
                "error": "已取消播放",
                "cancelled": true
            });
        }

        match payload {
            PreparedPayload::Buffered {
                bytes,
                codec,
                quality,
                play_source,
            } => {
                let size = bytes.len();
                let stream_url = proxy.register_bytes(stream_id.clone(), bytes, "video/mp4");
                json!({
                    "success": true,
                    "url": stream_url,
                    "streamId": stream_id,
                    "streamKey": stream_id,
                    "size": size,
                    "cached": false,
                    "streaming": false,
                    "codec": codec,
                    "quality": quality,
                    "source": play_source,
                    "playSource": play_source,
                })
            }
            PreparedPayload::Streaming {
                url,
                user_agent,
                referer,
                codec,
                quality,
                play_source,
            } => {
                let stream_url = proxy.register_source(
                    stream_id.clone(),
                    StreamSource::RemoteUrl {
                        url,
                        spade_a: None,
                        user_agent,
                        referer,
                        total_size: None,
                    },
                );
                json!({
                    "success": true,
                    "url": stream_url,
                    "streamId": stream_id,
                    "streamKey": stream_id,
                    "size": 0,
                    "cached": false,
                    "streaming": true,
                    "codec": codec,
                    "quality": quality,
                    "source": play_source,
                    "playSource": play_source,
                })
            }
            PreparedPayload::Failed { error, code } => {
                self.release(proxy, None, Some(&stream_id));
                if let Some(c) = code {
                    json!({ "success": false, "error": error, "code": c })
                } else {
                    json!({ "success": false, "error": error })
                }
            }
        }
    }
}

fn emit_progress(
    app: &AppHandle,
    vid: &str,
    series_id: &str,
    vid_index: i64,
    request_id: &str,
    snap: &ProgressSnapshot,
) {
    let _ = app.emit(
        "online-play-progress",
        json!({
            "vid": vid,
            "seriesId": series_id,
            "vidIndex": vid_index,
            "requestId": request_id,
            "received": snap.received,
            "total": snap.total,
            "percent": snap.percent,
            "bytesPerSecond": snap.bytes_per_second,
            "phase": snap.phase,
        }),
    );
}

fn broadcast_job_progress(
    inner: &Arc<Mutex<InnerState>>,
    app: &AppHandle,
    job: &Arc<InFlightJob>,
    snap: ProgressSnapshot,
) {
    *job.last_progress.lock() = Some(snap.clone());
    let targets: Vec<String> = {
        let g = inner.lock();
        g.sessions
            .values()
            .filter(|s| {
                !s.prefetch
                    && s.job
                        .as_ref()
                        .map(|j| Arc::ptr_eq(j, job))
                        .unwrap_or(false)
            })
            .map(|s| s.request_id.clone())
            .collect()
    };
    for req_id in targets {
        emit_progress(app, &job.vid, &job.series_id, job.vid_index, &req_id, &snap);
    }
}

fn spawn_prepare_job(
    inner: Arc<Mutex<InnerState>>,
    app: AppHandle,
    client: Client,
    cache_key: CacheKey,
    params: PrepareOnlineParams,
    job: Arc<InFlightJob>,
) {
    tokio::spawn(async move {
        let outcome = execute_prepare_job(&inner, &app, &client, &params, &job).await;
        {
            let mut g = inner.lock();
            if let Some(cur) = g.in_flight.get(&cache_key) {
                if Arc::ptr_eq(cur, &job) {
                    g.in_flight.remove(&cache_key);
                }
            }
            if let PreparedPayload::Buffered {
                ref bytes,
                ref codec,
                ref quality,
                ref play_source,
            } = outcome
            {
                if play_source != "web" && !bytes.is_empty() && !job.cancelled.load(Ordering::Relaxed) {
                    g.insert_cache(
                        cache_key,
                        CacheEntry {
                            bytes: bytes.clone(),
                            size: bytes.len(),
                            codec: codec.clone(),
                            quality: quality.clone(),
                            play_source: play_source.clone(),
                            series_id: params.series_id.clone(),
                            last_used: Instant::now(),
                        },
                    );
                }
            }
        }
        *job.result.lock() = Some(outcome);
        job.notify.notify_waiters();
    });
}

async fn execute_prepare_job(
    inner: &Arc<Mutex<InnerState>>,
    app: &AppHandle,
    client: &Client,
    params: &PrepareOnlineParams,
    job: &Arc<InFlightJob>,
) -> PreparedPayload {
    if job.cancelled.load(Ordering::Relaxed) {
        return PreparedPayload::Failed {
            error: "已取消播放".to_string(),
            code: None,
        };
    }

    let info = match sources::fetch_play_url_unified(
        client,
        &params.vid,
        if params.series_id.is_empty() {
            None
        } else {
            Some(params.series_id.as_str())
        },
        &params.content_type,
        &params.quality,
        params.prefer_h264,
        &params.source_order,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            return PreparedPayload::Failed {
                error: e.to_string(),
                code: None,
            };
        }
    };

    if job.cancelled.load(Ordering::Relaxed) {
        return PreparedPayload::Failed {
            error: "已取消播放".to_string(),
            code: None,
        };
    }

    let Some(primary_url) = info.get("url").and_then(|v| v.as_str()).map(String::from) else {
        return PreparedPayload::Failed {
            error: "未拿到有效播放地址".to_string(),
            code: None,
        };
    };

    let codec = info
        .get("codec")
        .and_then(|v| v.as_str())
        .unwrap_or("h264")
        .to_string();
    let quality = info
        .get("quality")
        .and_then(|v| v.as_str())
        .unwrap_or(&params.quality)
        .to_string();
    let play_source = info
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("hongguo")
        .to_string();
    let user_agent = info
        .get("userAgent")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let referer = info
        .get("referer")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let key_token = info
        .get("contentKey")
        .or_else(|| info.get("spadeA"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from);

    let has_key = key_token.is_some();
    if !has_key && !params.prefetch {
        if !is_public_media_url(&primary_url) {
            return PreparedPayload::Failed {
                error: "无效播放地址".to_string(),
                code: None,
            };
        }
        return PreparedPayload::Streaming {
            url: primary_url,
            user_agent,
            referer,
            codec,
            quality,
            play_source,
        };
    }

    let mut candidate_urls = vec![primary_url];
    if let Some(arr) = info.get("backupUrls").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(u) = item.as_str().filter(|s| !s.is_empty()) {
                if !candidate_urls.iter().any(|x| x == u) {
                    candidate_urls.push(u.to_string());
                }
            }
        }
    }

    let mut raw_bytes: Option<Vec<u8>> = None;
    let mut last_err = String::new();
    let mut last_code: Option<String> = None;

    for cand in candidate_urls {
        if job.cancelled.load(Ordering::Relaxed) {
            return PreparedPayload::Failed {
                error: "已取消播放".to_string(),
                code: None,
            };
        }
        if !is_public_media_url(&cand) {
            last_err = "无效播放地址".to_string();
            continue;
        }
        match download_with_progress(inner, app, client, &cand, &user_agent, &referer, job).await {
            Ok(bytes) => {
                raw_bytes = Some(bytes);
                break;
            }
            Err((err, code)) => {
                if code.as_deref() == Some("MEDIA_TOO_LARGE") || job.cancelled.load(Ordering::Relaxed) {
                    return PreparedPayload::Failed { error: err, code };
                }
                last_err = err;
                last_code = code;
            }
        }
    }

    let Some(mut buf) = raw_bytes else {
        return PreparedPayload::Failed {
            error: if last_err.is_empty() {
                "在线视频拉取失败，请重试".to_string()
            } else {
                last_err
            },
            code: last_code,
        };
    };

    if job.cancelled.load(Ordering::Relaxed) {
        return PreparedPayload::Failed {
            error: "已取消播放".to_string(),
            code: None,
        };
    }

    if let Some(kt) = key_token {
        let len = buf.len() as u64;
        broadcast_job_progress(
            inner,
            app,
            job,
            ProgressSnapshot {
                received: len,
                total: len,
                percent: 100,
                bytes_per_second: 0.0,
                phase: "decrypting",
            },
        );
        let Some(aes_key) = derive_key(&kt) else {
            return PreparedPayload::Failed {
                error: "片源解密密钥派生失败".to_string(),
                code: None,
            };
        };
        let dec_res = tokio::task::spawn_blocking(move || decrypt_mp4_buffer(buf, &aes_key)).await;
        match dec_res {
            Ok(Ok(dec)) => buf = dec,
            Ok(Err(e)) => {
                return PreparedPayload::Failed {
                    error: format!("视频解密失败: {}", e),
                    code: None,
                };
            }
            Err(e) => {
                return PreparedPayload::Failed {
                    error: format!("视频解密任务异常: {}", e),
                    code: None,
                };
            }
        }
    }

    if buf.is_empty() || job.cancelled.load(Ordering::Relaxed) {
        return PreparedPayload::Failed {
            error: "已取消播放".to_string(),
            code: None,
        };
    }

    PreparedPayload::Buffered {
        bytes: Bytes::from(buf),
        codec,
        quality,
        play_source,
    }
}

async fn download_with_progress(
    inner: &Arc<Mutex<InnerState>>,
    app: &AppHandle,
    client: &Client,
    url: &str,
    user_agent: &str,
    referer: &str,
    job: &Arc<InFlightJob>,
) -> Result<Vec<u8>, (String, Option<String>)> {
    let mut req = client
        .get(url)
        .header(header::ACCEPT_ENCODING, "identity")
        .timeout(std::time::Duration::from_secs(120));
    if !user_agent.is_empty() {
        req = req.header(header::USER_AGENT, user_agent);
    }
    if !referer.is_empty() {
        req = req.header(header::REFERER, referer);
    }

    let mut resp = req
        .send()
        .await
        .map_err(|e| (format!("视频请求失败: {}", e), None))?;
    if !resp.status().is_success() {
        return Err((format!("视频源返回 HTTP {}", resp.status()), None));
    }

    let total = resp.content_length().unwrap_or(0);
    if total > MAX_SINGLE_EPISODE_BYTES {
        return Err((
            "本集过大，请下载后播放".to_string(),
            Some("MEDIA_TOO_LARGE".to_string()),
        ));
    }

    let mut buf = Vec::with_capacity((total as usize).min(16 * 1024 * 1024));
    let mut received: u64 = 0;
    let started = Instant::now();
    let mut last_emit = Instant::now();

    loop {
        if job.cancelled.load(Ordering::Relaxed) {
            return Err(("已取消播放".to_string(), None));
        }
        let chunk_opt = resp
            .chunk()
            .await
            .map_err(|e| (format!("视频流读取失败: {}", e), None))?;
        let Some(chunk) = chunk_opt else {
            break;
        };
        received += chunk.len() as u64;
        if received > MAX_SINGLE_EPISODE_BYTES {
            return Err((
                "本集过大，请下载后播放".to_string(),
                Some("MEDIA_TOO_LARGE".to_string()),
            ));
        }
        buf.extend_from_slice(&chunk);

        if last_emit.elapsed().as_millis() >= 150 || (total > 0 && received == total) {
            let elapsed = started.elapsed().as_secs_f64().max(0.05);
            let percent = if total > 0 {
                (received * 100 / total).min(100)
            } else {
                0
            };
            broadcast_job_progress(
                inner,
                app,
                job,
                ProgressSnapshot {
                    received,
                    total,
                    percent,
                    bytes_per_second: (received as f64) / elapsed,
                    phase: "downloading",
                },
            );
            last_emit = Instant::now();
        }
    }

    if received == 0 || (total > 0 && received != total) {
        return Err(("视频下载不完整，请重试".to_string(), None));
    }

    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_online_cache_lru_eviction() {
        let mut st = InnerState::default();
        let half = 70 * 1024 * 1024;
        let k1 = ("v1".to_string(), "1080p".to_string(), true);
        let k2 = ("v2".to_string(), "1080p".to_string(), true);
        st.insert_cache(
            k1.clone(),
            CacheEntry {
                bytes: Bytes::from(vec![1u8; half]),
                size: half,
                codec: "h264".into(),
                quality: "1080p".into(),
                play_source: "app".into(),
                series_id: "s1".into(),
                last_used: Instant::now(),
            },
        );
        assert_eq!(st.cache.len(), 1);
        assert_eq!(st.cache_bytes, half);

        st.insert_cache(
            k2.clone(),
            CacheEntry {
                bytes: Bytes::from(vec![2u8; half]),
                size: half,
                codec: "h264".into(),
                quality: "1080p".into(),
                play_source: "app".into(),
                series_id: "s1".into(),
                last_used: Instant::now(),
            },
        );
        assert_eq!(st.cache.len(), 1);
        assert!(!st.cache.contains_key(&k1));
        assert!(st.cache.contains_key(&k2));
        assert_eq!(st.cache_bytes, half);
    }

    #[tokio::test]
    async fn test_release_cancels_inflight_job_by_request_id() {
        let mgr = OnlinePlayManager::new();
        let client = Client::new();
        let proxy = super::super::proxy_server::start_media_proxy(client).await.unwrap();
        let job = Arc::new(InFlightJob {
            vid: "v99".into(),
            series_id: "s1".into(),
            vid_index: 99,
            cancelled: AtomicBool::new(false),
            notify: Notify::new(),
            result: Mutex::new(None),
            last_progress: Mutex::new(None),
        });
        let ckey = ("v99".into(), "auto".into(), true);
        {
            let mut g = mgr.inner.lock();
            g.in_flight.insert(ckey.clone(), job.clone());
            g.sessions.insert(
                "stream_99".into(),
                SessionEntry {
                    request_id: "req_99".into(),
                    cache_key: ckey.clone(),
                    series_id: "s1".into(),
                    vid: "v99".into(),
                    vid_index: 99,
                    prefetch: true,
                    job: Some(job.clone()),
                },
            );
        }

        mgr.release(&proxy, Some("req_99"), None);
        assert!(job.cancelled.load(Ordering::SeqCst));
        let g = mgr.inner.lock();
        assert!(!g.sessions.contains_key("stream_99"));
        assert!(!g.in_flight.contains_key(&ckey));
    }
}
