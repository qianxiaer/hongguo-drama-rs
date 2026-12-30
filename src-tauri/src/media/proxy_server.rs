use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use bytes::Bytes;
use parking_lot::Mutex;
use reqwest::Client;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tower_http::cors::CorsLayer;
use uuid::Uuid;

use super::decrypt_mp4::{decrypt_mp4_buffer, derive_key};
use crate::util::is_public_media_url;

const CHUNK_SIZE: usize = 512 * 1024;
const MAX_CACHE_BYTES: usize = 96 * 1024 * 1024;

#[derive(Clone, Debug)]
pub enum StreamSource {
    LocalFile {
        path: PathBuf,
    },
    MemoryBuffer {
        bytes: Bytes,
        content_type: String,
    },
    RemoteUrl {
        url: String,
        spade_a: Option<String>,
        user_agent: String,
        referer: String,
        total_size: Option<u64>,
    },
}

struct ChunkLru {
    map: HashMap<String, Bytes>,
    order: VecDeque<String>,
    total_bytes: usize,
}

impl ChunkLru {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
        }
    }

    fn get(&mut self, key: &str) -> Option<Bytes> {
        self.map.get(key).cloned()
    }

    fn insert(&mut self, key: String, val: Bytes) {
        if let Some(old) = self.map.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
        }
        self.total_bytes += val.len();
        self.map.insert(key.clone(), val);
        self.order.push_back(key);
        while self.total_bytes > MAX_CACHE_BYTES {
            if let Some(oldest) = self.order.pop_front() {
                if let Some(removed) = self.map.remove(&oldest) {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.len());
                }
            } else {
                break;
            }
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.total_bytes = 0;
    }

    fn clear_prefix(&mut self, prefix: &str) {
        let keys: Vec<String> = self.map.keys().filter(|k| k.starts_with(prefix)).cloned().collect();
        for k in keys {
            if let Some(v) = self.map.remove(&k) {
                self.total_bytes = self.total_bytes.saturating_sub(v.len());
            }
        }
    }
}

#[derive(Clone)]
pub struct MediaProxyState {
    pub token: String,
    pub addr: SocketAddr,
    sources: Arc<Mutex<HashMap<String, StreamSource>>>,
    lru: Arc<Mutex<ChunkLru>>,
    spade_locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    pub client: Arc<Mutex<Client>>,
    stats: Arc<Mutex<(u64, u64)>>, // hits, misses
}

impl MediaProxyState {
    pub fn register_source(&self, key: String, src: StreamSource) -> String {
        self.sources.lock().insert(key.clone(), src);
        format!("http://127.0.0.1:{}/stream/{}/{}", self.addr.port(), self.token, key)
    }

    pub fn register_bytes(&self, key: String, bytes: Bytes, content_type: &str) -> String {
        self.register_source(
            key,
            StreamSource::MemoryBuffer {
                bytes,
                content_type: content_type.to_string(),
            },
        )
    }

    pub fn remove_source(&self, key: &str) {
        self.sources.lock().remove(key);
        self.spade_locks.lock().remove(key);
        self.lru.lock().clear_prefix(&format!("{}:", key));
    }

    pub fn clear_all(&self) {
        self.sources.lock().clear();
        self.spade_locks.lock().clear();
        self.lru.lock().clear();
    }

    pub fn set_client(&self, client: Client) {
        *self.client.lock() = client;
    }

    pub fn stats(&self) -> (u64, u64, usize, usize) {
        let (hits, misses) = *self.stats.lock();
        let lru = self.lru.lock();
        (hits, misses, lru.total_bytes, self.sources.lock().len())
    }
}

pub fn parse_content_range(header_val: &str) -> Option<(u64, u64, u64)> {
    let raw = header_val.trim();
    let rest = raw
        .strip_prefix("bytes ")
        .or_else(|| raw.strip_prefix("BYTES "))?
        .trim();
    let (range_part, total_part) = rest.split_once('/')?;
    let total: u64 = total_part.trim().parse().ok()?;
    let (start_s, end_s) = range_part.split_once('-')?;
    let start: u64 = start_s.trim().parse().ok()?;
    let end: u64 = end_s.trim().parse().ok()?;
    if total == 0 || end < start || end >= total {
        return None;
    }
    Some((start, end, total))
}

pub fn parse_byte_range(header_val: Option<&str>, total_size: u64) -> Result<(u64, u64, bool), ()> {
    if total_size == 0 {
        return Err(());
    }
    let Some(raw) = header_val else {
        return Ok((0, total_size - 1, false));
    };
    let s = raw.trim();
    let Some(rest) = s.strip_prefix("bytes=") else {
        return Err(());
    };
    let Some((a, b)) = rest.split_once('-') else {
        return Err(());
    };
    if a.is_empty() && b.is_empty() {
        return Err(());
    }
    let (start, end) = if a.is_empty() {
        let suffix: u64 = b.parse().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        (total_size.saturating_sub(suffix), total_size - 1)
    } else {
        let st: u64 = a.parse().map_err(|_| ())?;
        let en = if b.is_empty() {
            total_size - 1
        } else {
            b.parse::<u64>().map_err(|_| ())?.min(total_size - 1)
        };
        (st, en)
    };
    if start >= total_size || end < start {
        return Err(());
    }
    Ok((start, end, true))
}

async fn handle_stream(
    State(state): State<MediaProxyState>,
    AxumPath((token, key)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if token != state.token {
        return (StatusCode::FORBIDDEN, "invalid stream token").into_response();
    }
    let Some(source) = state.sources.lock().get(&key).cloned() else {
        return (StatusCode::NOT_FOUND, "stream not found").into_response();
    };
    let range_hdr = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).map(|s| s.to_string());

    match source {
        StreamSource::MemoryBuffer { bytes, content_type } => {
            serve_memory_buffer(&bytes, &content_type, range_hdr.as_deref())
        }
        StreamSource::LocalFile { path } => {
            let Ok(mut file) = File::open(&path).await else {
                return (StatusCode::NOT_FOUND, "local media missing").into_response();
            };
            let Ok(meta) = file.metadata().await else {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            };
            let total = meta.len();
            let Ok((start, end, partial)) = parse_byte_range(range_hdr.as_deref(), total) else {
                return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            };
            let len = (end - start + 1) as usize;
            let capped = len.min(2 * 1024 * 1024);
            let actual_end = start + capped as u64 - 1;
            if file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            let mut buf = vec![0u8; capped];
            if file.read_exact(&mut buf).await.is_err() {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            build_range_response(
                Bytes::from(buf),
                total,
                start,
                actual_end,
                partial || actual_end + 1 < total,
                "video/mp4",
            )
        }
        StreamSource::RemoteUrl {
            url,
            spade_a,
            user_agent,
            referer,
            total_size,
        } => {
            if !is_public_media_url(&url) {
                return (StatusCode::BAD_REQUEST, "unsafe url").into_response();
            }
            let client = state.client.lock().clone();

            // 兜底路径：若带 spadeA，单飞加锁下载 + 阻塞线程池解密，升级为 MemoryBuffer 后零拷贝响应
            if let Some(spade) = spade_a.filter(|s| !s.is_empty()) {
                let lock = {
                    let mut locks = state.spade_locks.lock();
                    locks
                        .entry(key.clone())
                        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                        .clone()
                };
                let _guard = lock.lock().await;

                if let Some(StreamSource::MemoryBuffer { bytes, content_type }) =
                    state.sources.lock().get(&key).cloned()
                {
                    return serve_memory_buffer(&bytes, &content_type, range_hdr.as_deref());
                }

                let mut req = client.get(&url).header(header::ACCEPT_ENCODING, "identity");
                if !user_agent.is_empty() {
                    req = req.header(header::USER_AGENT, &user_agent);
                }
                if !referer.is_empty() {
                    req = req.header(header::REFERER, &referer);
                }
                let Ok(resp) = req.send().await else {
                    return (StatusCode::BAD_GATEWAY, "upstream fetch failed").into_response();
                };
                if !resp.status().is_success() {
                    return (StatusCode::BAD_GATEWAY, "upstream returned non-success status").into_response();
                }
                let Ok(raw) = resp.bytes().await else {
                    return (StatusCode::BAD_GATEWAY, "upstream read failed").into_response();
                };
                let Some(aes_key) = derive_key(&spade) else {
                    return (StatusCode::BAD_GATEWAY, "invalid spade key").into_response();
                };
                let raw_vec = raw.to_vec();
                let dec_res = tokio::task::spawn_blocking(move || decrypt_mp4_buffer(raw_vec, &aes_key)).await;
                let final_bytes = match dec_res {
                    Ok(Ok(dec)) => Bytes::from(dec),
                    Ok(Err(e)) => {
                        return (StatusCode::BAD_GATEWAY, format!("decrypt mp4 failed: {}", e)).into_response();
                    }
                    Err(e) => {
                        return (StatusCode::INTERNAL_SERVER_ERROR, format!("decrypt join failed: {}", e)).into_response();
                    }
                };
                state.sources.lock().insert(
                    key.clone(),
                    StreamSource::MemoryBuffer {
                        bytes: final_bytes.clone(),
                        content_type: "video/mp4".to_string(),
                    },
                );
                return serve_memory_buffer(&final_bytes, "video/mp4", range_hdr.as_deref());
            }

            // 普通明文 MP4：优先用首块 Range GET 探测 total_size 并缓存第 0 块，支持原生拖拽进度
            let total = match total_size {
                Some(sz) if sz > 0 => sz,
                _ => {
                    let mut probed_total = 0u64;
                    let mut probe_req = client
                        .get(&url)
                        .header(header::ACCEPT_ENCODING, "identity")
                        .header(header::RANGE, format!("bytes=0-{}", CHUNK_SIZE - 1));
                    if !user_agent.is_empty() {
                        probe_req = probe_req.header(header::USER_AGENT, &user_agent);
                    }
                    if !referer.is_empty() {
                        probe_req = probe_req.header(header::REFERER, &referer);
                    }
                    if let Ok(r) = probe_req.send().await {
                        if r.status() == StatusCode::PARTIAL_CONTENT {
                            if let Some((cr_start, cr_end, cr_total)) = r
                                .headers()
                                .get(header::CONTENT_RANGE)
                                .and_then(|v| v.to_str().ok())
                                .and_then(parse_content_range)
                            {
                                if cr_start == 0 && cr_total > 0 {
                                    probed_total = cr_total;
                                    if let Ok(bytes) = r.bytes().await {
                                        if bytes.len() as u64 == cr_end + 1
                                            && (bytes.len() == CHUNK_SIZE || cr_total <= CHUNK_SIZE as u64)
                                        {
                                            state.lru.lock().insert(format!("{}:0", key), bytes);
                                        }
                                    }
                                }
                            }
                        }
                    }

                    if probed_total == 0 {
                        let mut hreq = client.head(&url);
                        if !user_agent.is_empty() {
                            hreq = hreq.header(header::USER_AGENT, &user_agent);
                        }
                        if !referer.is_empty() {
                            hreq = hreq.header(header::REFERER, &referer);
                        }
                        if let Ok(r) = hreq.send().await {
                            if r.status().is_success() {
                                probed_total = r
                                    .headers()
                                    .get(header::CONTENT_LENGTH)
                                    .and_then(|v| v.to_str().ok())
                                    .and_then(|s| s.parse::<u64>().ok())
                                    .unwrap_or(0);
                            }
                        }
                    }

                    if probed_total > 0 {
                        state.sources.lock().insert(
                            key.clone(),
                            StreamSource::RemoteUrl {
                                url: url.clone(),
                                spade_a: None,
                                user_agent: user_agent.clone(),
                                referer: referer.clone(),
                                total_size: Some(probed_total),
                            },
                        );
                        probed_total
                    } else {
                        // 无法拿到总长度时直接透传，必须校验成功状态码
                        let mut greq = client.get(&url).header(header::ACCEPT_ENCODING, "identity");
                        if !user_agent.is_empty() {
                            greq = greq.header(header::USER_AGENT, &user_agent);
                        }
                        if !referer.is_empty() {
                            greq = greq.header(header::REFERER, &referer);
                        }
                        if let Some(rh) = &range_hdr {
                            greq = greq.header(header::RANGE, rh);
                        }
                        let Ok(resp) = greq.send().await else {
                            return StatusCode::BAD_GATEWAY.into_response();
                        };
                        let status = resp.status();
                        if !status.is_success() && status != StatusCode::PARTIAL_CONTENT {
                            return StatusCode::BAD_GATEWAY.into_response();
                        }
                        let Ok(b) = resp.bytes().await else {
                            return StatusCode::BAD_GATEWAY.into_response();
                        };
                        return Response::builder()
                            .status(status)
                            .header(header::CONTENT_TYPE, "video/mp4")
                            .body(Body::from(b))
                            .unwrap();
                    }
                }
            };

            let Ok((start, req_end, partial)) = parse_byte_range(range_hdr.as_deref(), total) else {
                return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            };
            let chunk_idx = start / CHUNK_SIZE as u64;
            let chunk_start = chunk_idx * CHUNK_SIZE as u64;
            let chunk_end = ((chunk_idx + 1) * CHUNK_SIZE as u64 - 1).min(total - 1);
            let cache_key = format!("{}:{}", key, chunk_idx);

            let cached_hit = state.lru.lock().get(&cache_key);
            let chunk_bytes = if let Some(hit) = cached_hit {
                state.stats.lock().0 += 1;
                hit
            } else {
                state.stats.lock().1 += 1;
                let mut greq = client
                    .get(&url)
                    .header(header::ACCEPT_ENCODING, "identity")
                    .header(header::RANGE, format!("bytes={}-{}", chunk_start, chunk_end));
                if !user_agent.is_empty() {
                    greq = greq.header(header::USER_AGENT, &user_agent);
                }
                if !referer.is_empty() {
                    greq = greq.header(header::REFERER, &referer);
                }
                let Ok(resp) = greq.send().await else {
                    return StatusCode::BAD_GATEWAY.into_response();
                };
                if !resp.status().is_success() && resp.status() != StatusCode::PARTIAL_CONTENT {
                    return StatusCode::BAD_GATEWAY.into_response();
                }
                let resp_status = resp.status();
                let Ok(bytes) = resp.bytes().await else {
                    return StatusCode::BAD_GATEWAY.into_response();
                };
                let expected_len = (chunk_end - chunk_start + 1) as usize;
                if resp_status == StatusCode::PARTIAL_CONTENT && bytes.len() == expected_len {
                    state.lru.lock().insert(cache_key, bytes.clone());
                    bytes
                } else if resp_status == StatusCode::OK && bytes.len() as u64 == total {
                    return serve_memory_buffer(&bytes, "video/mp4", range_hdr.as_deref());
                } else if bytes.len() >= expected_len {
                    bytes
                } else {
                    return StatusCode::BAD_GATEWAY.into_response();
                }
            };

            let offset_in_chunk = (start - chunk_start) as usize;
            let avail_end = chunk_end.min(req_end);
            let slice_len = (avail_end - start + 1) as usize;
            if offset_in_chunk + slice_len > chunk_bytes.len() {
                return StatusCode::BAD_GATEWAY.into_response();
            }
            let data = chunk_bytes.slice(offset_in_chunk..offset_in_chunk + slice_len);
            build_range_response(data, total, start, avail_end, partial || avail_end + 1 < total, "video/mp4")
        }
    }
}

pub fn serve_memory_buffer(bytes: &Bytes, content_type: &str, range_hdr: Option<&str>) -> Response {
    let total = bytes.len() as u64;
    let Ok((start, end, partial)) = parse_byte_range(range_hdr, total) else {
        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    };
    let slice = bytes.slice(start as usize..=end as usize);
    build_range_response(slice, total, start, end, partial, content_type)
}

fn build_range_response(
    data: Bytes,
    total: u64,
    start: u64,
    end: u64,
    partial: bool,
    content_type: &str,
) -> Response {
    let status = if partial { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK };
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, data.len().to_string())
        .header(header::CACHE_CONTROL, "no-store");
    if partial {
        builder = builder.header(header::CONTENT_RANGE, format!("bytes {}-{}/{}", start, end, total));
    }
    builder.body(Body::from(data)).unwrap()
}

pub async fn start_media_proxy(initial_client: Client) -> anyhow::Result<MediaProxyState> {
    let token = Uuid::new_v4().simple().to_string();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;

    let state = MediaProxyState {
        token,
        addr,
        sources: Arc::new(Mutex::new(HashMap::new())),
        lru: Arc::new(Mutex::new(ChunkLru::new())),
        spade_locks: Arc::new(Mutex::new(HashMap::new())),
        client: Arc::new(Mutex::new(initial_client)),
        stats: Arc::new(Mutex::new((0, 0))),
    };

    let cors = CorsLayer::new()
        .allow_origin([
            HeaderValue::from_static("http://tauri.localhost"),
            HeaderValue::from_static("https://tauri.localhost"),
            HeaderValue::from_static("http://localhost:5173"),
            HeaderValue::from_static("null"),
        ])
        .allow_methods([Method::GET, Method::HEAD, Method::OPTIONS])
        .allow_headers([header::RANGE, header::CONTENT_TYPE])
        .expose_headers([header::CONTENT_RANGE, header::CONTENT_LENGTH, header::ACCEPT_RANGES]);

    let app = Router::new()
        .route("/stream/{token}/{key}", get(handle_stream))
        .with_state(state.clone())
        .layer(cors);

    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_byte_range() {
        assert_eq!(parse_byte_range(None, 1000).unwrap(), (0, 999, false));
        assert_eq!(parse_byte_range(Some("bytes=0-99"), 1000).unwrap(), (0, 99, true));
        assert_eq!(parse_byte_range(Some("bytes=500-"), 1000).unwrap(), (500, 999, true));
        assert_eq!(parse_byte_range(Some("bytes=-200"), 1000).unwrap(), (800, 999, true));
        assert!(parse_byte_range(Some("bytes=1200-1300"), 1000).is_err());
    }

    #[test]
    fn test_parse_content_range() {
        assert_eq!(parse_content_range("bytes 0-524287/5413034"), Some((0, 524287, 5413034)));
        assert_eq!(parse_content_range("bytes 10-19/20"), Some((10, 19, 20)));
        assert_eq!(parse_content_range("bytes 0-20/20"), None);
        assert_eq!(parse_content_range("bytes 0-10/*"), None);
        assert_eq!(parse_content_range("invalid"), None);
    }

    #[test]
    fn test_serve_memory_buffer_zero_copy() {
        let raw = Bytes::from_static(b"0123456789abcdef");
        let resp = serve_memory_buffer(&raw, "video/mp4", Some("bytes=2-5"));
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            resp.headers().get(header::CONTENT_RANGE).and_then(|v| v.to_str().ok()),
            Some("bytes 2-5/16")
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()),
            Some("4")
        );
        let full = serve_memory_buffer(&raw, "video/mp4", None);
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(
            full.headers().get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()),
            Some("16")
        );
    }
}
