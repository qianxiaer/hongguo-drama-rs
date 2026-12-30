use std::io::Write;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use aes::cipher::{block_padding::{NoPadding, Pkcs7}, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use flate2::{write::GzEncoder, Compression};
use rand::rngs::OsRng;
use rand::RngCore;
use reqwest::Client;
use serde_json::{json, Value};
use sha2::{Digest as Sha2Digest, Sha512};
use uuid::Uuid;

use super::crypto_sign::{encode_v5_param, md5_bytes, sign_app_search_request, sign_metadata_request, sign_playback_v5, sign_player_headers, V5DeviceIdentity};
use super::hongguo_web::{decode_html_entities, normalize_cover_url};
use crate::media::decrypt_mp4::derive_key;
use crate::util::is_public_media_url;

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

const VIDEO_UA: &str = "com.phoenix.read/71332 (Linux; U; Android 16; zh_CN; 25053RT47C; Build/BP2A.250605.031.A3; Cronet/TTNetVersion:04657795 2026-01-23 QuicVersion:c67e9834 2025-09-08)";
const PLAYBACK_UA: &str = "com.phoenix.read/74332 (Linux; U; Android 16; zh_CN; 25053RT47C; Build/BP2A.250605.031.A3; Cronet/TTNetVersion:04657795 2026-01-23 QuicVersion:c67e9834 2025-09-08)";
const VIDEO_TAB_API: &str = "https://api5-normal-sinfonlineb.fqnovel.com/reading/bookapi/video_tab/multi_video_model/v1/";
const SINGLE_TAB_API: &str = "https://api5-normal-sinfonlinea.fqnovel.com/reading/bookapi/video_tab/video_model/v1/";
const PLAYER_B_API: &str = "https://api5-normal-sinfonlineb.fqnovel.com/novel/player/multi_video_model/player/v1";
const PLAYER_A_API: &str = "https://api5-normal-sinfonlinea.fqnovel.com/novel/player/multi_video_model/player/v1";
const VIDEO_LEGACY_API: &str = "https://api5-normal-sinfonlineb.fqnovel.com/novel/player/multi_video_model/v1/";
const MODEL_0_API: &str = "https://api5-normal-sinfonlinea.fqnovel.com/novel/player/video_model/v1/";

const KDF_SALT_HEX: &str = "4dd4c2e6b83162090e52b3c7a6733ba41cb2462b829ab58a196b39db57177524f49baf7f08e8d68d26a72e37c1a95a2f1f05a51892aef2949732b62a38aadd58";
const REGISTER_PATH: &str = "/service/2/device_register/?tt_data=a&cronet_version=8d40f833_2026-03-03&ttnet_version=4.2.243.31-douyin&use_store_region_cookie=1";
const REGISTER_HOSTS: &[&str] = &[
    "log5-applog-lf.fqnovel.com",
    "log5-applog-lq.fqnovel.com",
    "log5-applog-hl.fqnovel.com",
    "log3-applog-lf.fqnovel.com",
    "log.snssdk.com",
];

const PRELOAD_HOSTS: &[&str] = &[
    "reading.snssdk.com",
    "api5-normal-sinfonlineb.fqnovel.com",
    "api5-normal-hl.fqnovel.com",
];

const APP_DETAIL_EDGE_HOSTS: &[&str] = &[
    "api5-normal-sinfonlineb.fqnovel.com",
    "api5-normal-sinfonlinea.fqnovel.com",
    "api5-normal-sinfonlinec.fqnovel.com",
    "api5-normal-hl.fqnovel.com",
    "api5-normal-lf.fqnovel.com",
    "api3-normal-hl.fqnovel.com",
    "api3-normal-lq.fqnovel.com",
];

#[derive(Clone, Debug)]
struct DeviceProfile {
    model: &'static str,
    brand: &'static str,
    manufacturer: &'static str,
    os_version: &'static str,
    os_api: i64,
    dpi: i64,
    resolution: &'static str,
    rom: &'static str,
    rom_version: &'static str,
    build_id: &'static str,
}

const PROFILES: &[DeviceProfile] = &[
    DeviceProfile {
        model: "25053RT47C",
        brand: "Redmi",
        manufacturer: "Redmi",
        os_version: "16",
        os_api: 36,
        dpi: 520,
        resolution: "1280x2772",
        rom: "eng.root.20231116.160340",
        rom_version: "W528JS release-keys",
        build_id: "BP2A.250605.031.A3",
    },
    DeviceProfile {
        model: "24117RK2CC",
        brand: "Xiaomi",
        manufacturer: "Xiaomi",
        os_version: "15",
        os_api: 35,
        dpi: 480,
        resolution: "1440x3200",
        rom: "V816.0.12.0.VOKCNXM",
        rom_version: "AQ3A.240829.003 release-keys",
        build_id: "AQ3A.240829.003",
    },
    DeviceProfile {
        model: "PTP-AN10",
        brand: "HONOR",
        manufacturer: "HONOR",
        os_version: "15",
        os_api: 35,
        dpi: 480,
        resolution: "1280x2800",
        rom: "MagicOS 9.0.0.145",
        rom_version: "HONORPTP-AN10 release-keys",
        build_id: "HONORPTP-AN10",
    },
];

#[derive(Clone)]
struct CachedDevice {
    identity: V5DeviceIdentity,
    profile_idx: usize,
    created_at: Instant,
}

static DEVICE_CACHE: Mutex<Option<CachedDevice>> = Mutex::new(None);
static DEVICE_INIT_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
static LAST_PLAY_ROUTE: std::sync::OnceLock<Mutex<Option<String>>> = std::sync::OnceLock::new();
static PROCESS_STARTED: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
static NEXT_PROFILE_IDX: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn process_started_ms() -> i64 {
    *PROCESS_STARTED.get_or_init(|| chrono::Utc::now().timestamp_millis())
}

pub fn rotate_device_identity() {
    if let Ok(mut g) = DEVICE_CACHE.lock() {
        let next_idx = g.as_ref().map(|d| (d.profile_idx + 1) % PROFILES.len()).unwrap_or_else(|| {
            (NEXT_PROFILE_IDX.load(std::sync::atomic::Ordering::Relaxed) + 1) % PROFILES.len()
        });
        NEXT_PROFILE_IDX.store(next_idx, std::sync::atomic::Ordering::Relaxed);
        *g = None;
    }
}

fn sha512(data: &[u8]) -> [u8; 64] {
    let mut h = Sha512::new();
    h.update(data);
    let out = h.finalize();
    let mut arr = [0u8; 64];
    arr.copy_from_slice(&out);
    arr
}

fn gzip_bytes(raw: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(raw)?;
    Ok(enc.finish()?)
}

fn extract_id(resp: &Value, field: &str) -> Option<String> {
    let str_key = format!("{}_str", field);
    let val = resp.get(&str_key).filter(|v| !v.is_null()).or_else(|| resp.get(field))?;
    match val {
        Value::Number(n) => {
            let num = n.as_i64().unwrap_or(0);
            if num > 0 { Some(num.to_string()) } else { None }
        }
        Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && s.contains(|c: char| c != '0') => {
            Some(s.clone())
        }
        _ => None,
    }
}

pub(crate) async fn ensure_device_identity(client: &Client) -> anyhow::Result<V5DeviceIdentity> {
    if let Ok(g) = DEVICE_CACHE.lock() {
        if let Some(cached) = g.as_ref() {
            if cached.created_at.elapsed() < Duration::from_secs(3600) {
                return Ok(cached.identity.clone());
            }
        }
    }

    let _init_guard = DEVICE_INIT_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;

    if let Ok(g) = DEVICE_CACHE.lock() {
        if let Some(cached) = g.as_ref() {
            if cached.created_at.elapsed() < Duration::from_secs(3600) {
                return Ok(cached.identity.clone());
            }
        }
    }

    let profile_idx = NEXT_PROFILE_IDX.load(std::sync::atomic::Ordering::Relaxed) % PROFILES.len();
    let prof = &PROFILES[profile_idx];
    let now = chrono::Utc::now().timestamp_millis();
    let cdid = Uuid::new_v4().to_string();
    let mut openudid_b = [0u8; 8];
    OsRng.fill_bytes(&mut openudid_b);

    let header = json!({
        "display_name": "红果免费短剧",
        "update_version_code": 73932,
        "manifest_version_code": 73932,
        "app_version_minor": "7.3.9.32",
        "aid": 8662,
        "channel": "update_64",
        "package": "com.phoenix.read",
        "app_version": "7.3.9.32",
        "version_code": 73932,
        "sdk_version": "3.7.0-rc.34-fanqie-xiaoshuo",
        "sdk_target_version": 29,
        "git_hash": "3a88f4e",
        "os": "Android",
        "os_version": prof.os_version,
        "os_api": prof.os_api,
        "device_model": prof.model,
        "device_brand": prof.brand,
        "device_manufacturer": prof.manufacturer,
        "cpu_abi": "arm64-v8a",
        "release_build": "b5e187f",
        "density_dpi": prof.dpi,
        "display_density": "mdpi",
        "resolution": prof.resolution,
        "language": "zh",
        "timezone": 8,
        "access": "wifi",
        "not_request_sender": 0,
        "carrier": "CHINA MOBILE",
        "mcc_mnc": "46000",
        "rom": prof.rom,
        "rom_version": prof.rom_version,
        "cdid": cdid,
        "sig_hash": "56a962410c494bbaf0b58dba20cae56f",
        "openudid": hex::encode(openudid_b),
        "clientudid": Uuid::new_v4().to_string(),
        "ipv6_list": [],
        "region": "CN",
        "tz_name": "Asia/Shanghai",
        "tz_offset": 28800,
        "sim_region": "cn",
        "sim_serial_number": [],
        "oaid_may_support": false,
        "req_id": Uuid::new_v4().to_string(),
        "device_platform": "android",
        "custom": { "account_region_src": "fallback", "account_region": "cn", "host_bit": 64, "dragon_device_type": "phone" },
        "pre_installed_channel": "",
        "apk_first_install_time": now,
        "is_system_app": 0,
        "sdk_flavor": "china",
        "guest_mode": 0,
    });

    let body_json = serde_json::to_vec(&json!({
        "magic_tag": "ss_app_log",
        "header": header,
        "_gen_time": now,
    }))?;
    let compressed = gzip_bytes(&body_json)?;
    let mut random = [0u8; 32];
    OsRng.fill_bytes(&mut random);
    let kdf_salt = hex::decode(KDF_SALT_HEX).unwrap();
    let r_hash = sha512(&random);
    let mut kdf_in = Vec::with_capacity(64 + kdf_salt.len());
    kdf_in.extend_from_slice(&r_hash);
    kdf_in.extend_from_slice(&kdf_salt);
    let derived = sha512(&kdf_in);

    let comp_hash = sha512(&compressed);
    let mut plaintext = Vec::with_capacity(64 + compressed.len() + 16);
    plaintext.extend_from_slice(&comp_hash);
    plaintext.extend_from_slice(&compressed);
    let pt_len = plaintext.len();
    plaintext.resize(pt_len + 16, 0);
    let ct = Aes128CbcEnc::new_from_slices(&derived[0..16], &derived[16..32])
        .unwrap()
        .encrypt_padded_mut::<Pkcs7>(&mut plaintext, pt_len)
        .map_err(|e| anyhow::anyhow!("ttEncrypt failed: {:?}", e))?;

    let mut payload = Vec::with_capacity(6 + 32 + ct.len());
    payload.extend_from_slice(&[0x74, 0x63, 0x05, 0x10, 0x00, 0x00]);
    payload.extend_from_slice(&random);
    payload.extend_from_slice(ct);

    let stub = hex::encode_upper(md5_bytes(&payload));
    let ua = format!(
        "com.phoenix.read/72232 (Linux; U; Android {}; zh_CN; {}; Build/{})",
        prof.os_version, prof.model, prof.build_id
    );

    let mut last_err = String::new();
    for host in REGISTER_HOSTS {
        let url = format!("https://{}{}", host, REGISTER_PATH);
        let resp = client
            .post(&url)
            .header("User-Agent", &ua)
            .header("Accept", "application/json")
            .header("Content-Type", "application/octet-stream;tt-data=a")
            .header("log-encode-type", "gzip")
            .header("x-ss-dp", "8662")
            .header("x-ss-req-ticket", now.to_string())
            .header("x-vc-bdturing-sdk-version", "4.0.3.cn")
            .header("lc", "101")
            .header("sdk-version", "2")
            .header("passport-sdk-version", "5051452")
            .header("x-neptune", "-8|50:51:59:30:40:47:49:39")
            .header("x-ss-stub", &stub)
            .body(payload.clone())
            .timeout(Duration::from_secs(5))
            .send()
            .await;

        match resp {
            Ok(r) if r.status().is_success() => {
                if let Ok(val) = r.json::<Value>().await {
                    if let (Some(did), Some(iid)) = (extract_id(&val, "device_id"), extract_id(&val, "install_id")) {
                        let mut token_rand = [0u8; 16];
                        OsRng.fill_bytes(&mut token_rand);
                        let identity = V5DeviceIdentity {
                            device_id: did,
                            iid,
                            cdid,
                            version_name: "7.4.5.32".to_string(),
                            channel: "update_64".to_string(),
                            os_version: prof.os_version.to_string(),
                            device_type: prof.model.to_string(),
                            device_brand: prof.brand.to_string(),
                            device_token: format!("A{}", hex::encode(token_rand)),
                            process_started_ms: process_started_ms(),
                        };
                        if let Ok(mut g) = DEVICE_CACHE.lock() {
                            *g = Some(CachedDevice {
                                identity: identity.clone(),
                                profile_idx,
                                created_at: Instant::now(),
                            });
                        }
                        return Ok(identity);
                    }
                }
            }
            Ok(r) => last_err = format!("HTTP {}", r.status()),
            Err(e) => last_err = e.to_string(),
        }
    }
    anyhow::bail!("匿名播放设备注册失败: {}", last_err)
}

fn clean_media_url(s: &str) -> String {
    s.trim()
        .replace("\\u002F", "/")
        .replace("\\/", "/")
        .replace("\\u0026", "&")
        .replace("&amp;", "&")
}

fn is_allowed_vod_url(raw: &str) -> bool {
    if !is_public_media_url(raw) {
        return false;
    }
    let Ok(u) = url::Url::parse(raw) else {
        return false;
    };
    if u.scheme() != "https" {
        return false;
    }
    let Some(host) = u.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    ["qznovelvod.com", "fqnovelvod.com", "douyinvod.com"]
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{}", d)))
}

fn decrypt_spade_url(encoded: &str, seed: &[u8]) -> anyhow::Result<String> {
    let raw = B64.decode(encoded.trim())?;
    if raw.len() < 5 || raw[0] != 0xa8 || raw[2] != 0x01 || raw[3] != 0x00 {
        anyhow::bail!("spade URL header format error");
    }
    let cipher_len = ((raw.len() - 4) / 16) * 16;
    if cipher_len == 0 {
        anyhow::bail!("spade URL ciphertext empty");
    }
    let constants = hex::decode(KDF_SALT_HEX).unwrap();
    let h1 = sha512(seed);
    let mut h2_in = Vec::with_capacity(64 + constants.len());
    h2_in.extend_from_slice(&h1);
    h2_in.extend_from_slice(&constants);
    let h2 = sha512(&h2_in);
    let mut buf = raw[4..4 + cipher_len].to_vec();
    let pt = Aes128CbcDec::new_from_slices(&h2[0..16], &h2[16..32])
        .unwrap()
        .decrypt_padded_mut::<NoPadding>(&mut buf)
        .map_err(|e| anyhow::anyhow!("spade URL AES failed: {:?}", e))?;
    let mut end = pt.len();
    if end > 0 {
        let pad = pt[end - 1] as usize;
        if (1..=16).contains(&pad) && pad <= end {
            end -= pad;
        }
    }
    while end > 0 && pt[end - 1] == 0 {
        end -= 1;
    }
    Ok(String::from_utf8(pt[..end].to_vec())?)
}

fn parse_fallback_api(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            if t.starts_with('{') {
                serde_json::from_str::<Value>(t)
                    .ok()
                    .and_then(|v| v.get("fallback_api").and_then(|f| f.as_str()).map(String::from))
            } else {
                Some(t.to_string())
            }
        }
        Value::Array(arr) => arr.first().and_then(|v| v.as_str()).map(String::from),
        Value::Object(map) => map.get("fallback_api").and_then(|v| v.as_str()).map(String::from),
        _ => None,
    }
}

fn decode_video_model_value(raw: &Value) -> Option<Value> {
    match raw {
        Value::Object(_) => Some(raw.clone()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            if trimmed.starts_with('{') {
                serde_json::from_str::<Value>(trimmed).ok()
            } else {
                B64.decode(trimmed)
                    .ok()
                    .and_then(|b| String::from_utf8(b).ok())
                    .and_then(|j| serde_json::from_str::<Value>(&j).ok())
            }
        }
        _ => None,
    }
}

fn extract_video_model(resp: &Value, vid: &str, content_type: &str) -> Option<Value> {
    let candidates = [
        resp.pointer(&format!("/data/{}/{}/video_model", content_type, vid)),
        resp.pointer(&format!("/data/1004/{}/video_model", vid)),
        resp.pointer(&format!("/data/1001/{}/video_model", vid)),
        resp.pointer(&format!("/data/video_model_data/{}/video_model", vid)),
        resp.pointer(&format!("/data/video_model_map/{}/video_model", vid)),
        resp.pointer(&format!("/data/video_model_map/{}", vid)),
        resp.pointer(&format!("/data/{}/video_model", vid)),
        resp.pointer(&format!("/data/{}", vid)),
        resp.pointer("/data/video_model"),
    ];
    for cand in candidates.into_iter().flatten() {
        if let Some(parsed) = decode_video_model_value(cand) {
            if parsed.is_object() {
                return Some(parsed);
            }
        }
    }
    None
}

fn parse_video_model_json(model: &Value, vid: &str, quality: &str, prefer_h264: bool) -> Option<Value> {
    let list_val = model
        .pointer("/video_info/video_list")
        .or_else(|| model.get("video_list"))?;
    let items: Vec<&Value> = match list_val {
        Value::Object(m) => m.values().collect(),
        Value::Array(a) => a.iter().collect(),
        _ => return None,
    };

    let key_seed = model
        .get("key_seed")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .and_then(|s| B64.decode(s.trim()).ok());

    let target_pixels: i32 = quality
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .unwrap_or(0);

    struct Row<'a> {
        item: &'a Value,
        codec: String,
        codec_rank: i32,
        pixels: i32,
        bitrate: i64,
        quality_label: String,
        width: i64,
        height: i64,
    }

    let mut rows: Vec<Row<'_>> = Vec::new();
    for item in items {
        let meta = item.get("video_meta").unwrap_or(&Value::Null);
        let codec_raw = item
            .get("codec_type")
            .or_else(|| meta.get("codec_type"))
            .and_then(|v| v.as_str())
            .unwrap_or("h264")
            .to_ascii_lowercase();
        let is_h264 = matches!(codec_raw.as_str(), "h264" | "avc" | "avc1");
        let is_hevc = matches!(codec_raw.as_str(), "hevc" | "h265" | "hvc1" | "hev1" | "bytevc1");
        let is_bytevc2 = codec_raw == "bytevc2";
        let codec_rank = if is_h264 { 0 } else if is_hevc { 1 } else if is_bytevc2 { 2 } else { 3 };
        if codec_rank >= 3 {
            continue;
        }
        let w = item
            .get("vwidth")
            .or_else(|| item.get("width"))
            .or_else(|| meta.get("vwidth"))
            .or_else(|| meta.get("width"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let h = item
            .get("vheight")
            .or_else(|| item.get("height"))
            .or_else(|| meta.get("vheight"))
            .or_else(|| meta.get("height"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let short = w.min(h) as i32;
        let def = item
            .get("quality_desc")
            .or_else(|| item.get("definition"))
            .or_else(|| meta.get("definition"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let def_pixels: i32 = def
            .chars()
            .filter(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .unwrap_or(0);
        let pixels = if short > 0 { short } else { def_pixels };
        let bitrate = item
            .get("bitrate")
            .or_else(|| item.get("real_bitrate"))
            .or_else(|| meta.get("bitrate"))
            .or_else(|| meta.get("real_bitrate"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let qlabel = if def.is_empty() && pixels > 0 { format!("{}p", pixels) } else { def };
        let norm_codec = if codec_raw == "bytevc1" { "hevc".to_string() } else { codec_raw };
        rows.push(Row {
            item,
            codec: norm_codec,
            codec_rank,
            pixels,
            bitrate,
            quality_label: qlabel,
            width: w,
            height: h,
        });
    }

    if rows.is_empty() {
        return None;
    }

    let has_non_bytevc2 = rows.iter().any(|r| r.codec_rank < 2);
    if has_non_bytevc2 {
        rows.retain(|r| r.codec_rank < 2);
    }

    rows.sort_by(|a, b| {
        if target_pixels > 0 {
            let am = a.pixels >= target_pixels;
            let bm = b.pixels >= target_pixels;
            if am != bm {
                return bm.cmp(&am);
            }
            let diff_cmp = if am { a.pixels.cmp(&b.pixels) } else { b.pixels.cmp(&a.pixels) };
            return diff_cmp
                .then_with(|| a.codec_rank.cmp(&b.codec_rank))
                .then_with(|| b.bitrate.cmp(&a.bitrate));
        }
        if prefer_h264 {
            a.codec_rank
                .cmp(&b.codec_rank)
                .then_with(|| b.pixels.cmp(&a.pixels))
                .then_with(|| b.bitrate.cmp(&a.bitrate))
        } else {
            b.pixels
                .cmp(&a.pixels)
                .then_with(|| a.codec_rank.cmp(&b.codec_rank))
                .then_with(|| b.bitrate.cmp(&a.bitrate))
        }
    });

    for row in rows {
        let spade = row
            .item
            .get("spade_a")
            .or_else(|| row.item.pointer("/encrypt_info/spade_a"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let content_key = spade
            .as_deref()
            .and_then(derive_key)
            .map(|k| hex::encode(k));
        if spade.is_some() && content_key.is_none() {
            continue;
        }

        let mut raw_urls: Vec<String> = Vec::new();
        for k in ["main_url", "backup_url", "backup_url_1"] {
            if let Some(s) = row.item.get(k).and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                raw_urls.push(s.to_string());
            }
        }
        if let Some(arr) = row.item.get("backup_url_list").and_then(|v| v.as_array()) {
            for u in arr {
                if let Some(s) = u.as_str().filter(|s| !s.is_empty()) {
                    raw_urls.push(s.to_string());
                }
            }
        }

        let mut valid_urls: Vec<String> = Vec::new();
        for cand in raw_urls {
            let decoded_url = if let Some(ref seed) = key_seed {
                decrypt_spade_url(&cand, seed).unwrap_or_default()
            } else {
                let cleaned = clean_media_url(&cand);
                if cleaned.starts_with("http://") || cleaned.starts_with("https://") {
                    cleaned
                } else {
                    B64.decode(cleaned.trim())
                        .ok()
                        .and_then(|b| String::from_utf8(b).ok())
                        .map(|s| clean_media_url(&s))
                        .unwrap_or_default()
                }
            };
            if is_allowed_vod_url(&decoded_url) && !valid_urls.iter().any(|u| u == &decoded_url) {
                valid_urls.push(decoded_url);
            }
        }
        if !valid_urls.is_empty() {
            let primary = valid_urls.remove(0);
            return Some(json!({
                "url": primary,
                "backupUrls": valid_urls,
                "spadeA": spade.map(Value::from).unwrap_or(Value::Null),
                "contentKey": content_key.map(Value::from).unwrap_or(Value::Null),
                "codec": row.codec,
                "quality": row.quality_label,
                "width": row.width,
                "height": row.height,
                "vid": vid,
                "userAgent": PLAYBACK_UA,
                "source": "app",
            }));
        }
    }
    None
}

async fn resolve_app_play_model(
    client: &Client,
    model: &Value,
    vid: &str,
    quality: &str,
    prefer_h264: bool,
) -> anyhow::Result<Value> {
    let inline = model
        .pointer("/video_info/video_list")
        .or_else(|| model.get("video_list"))
        .map(|v| match v {
            Value::Object(m) => !m.is_empty(),
            Value::Array(a) => !a.is_empty(),
            _ => false,
        })
        .unwrap_or(false);

    let first_parsed = if inline {
        parse_video_model_json(model, vid, quality, prefer_h264)
    } else {
        None
    };

    if let Some(ref parsed) = first_parsed {
        let codec = parsed.get("codec").and_then(|v| v.as_str()).unwrap_or("");
        if codec != "bytevc2" {
            return Ok(parsed.clone());
        }
    }

    if let Some(fallback_base) = parse_fallback_api(model.get("fallback_api")) {
        let attempts: &[(&str, &str)] = if prefer_h264 {
            &[("0", "h264"), ("1", "")]
        } else {
            &[("1", ""), ("0", "h264")]
        };
        for (codec_param, force_codec) in attempts {
            if let Ok(mut target) = url::Url::parse(&fallback_base) {
                {
                    let mut qp = target.query_pairs_mut();
                    qp.append_pair("codec_type", codec_param);
                    if !force_codec.is_empty() {
                        qp.append_pair("force_codec", force_codec);
                    }
                }
                if is_public_media_url(target.as_str()) {
                    if let Ok(resp) = client
                        .get(target.as_str())
                        .header("User-Agent", VIDEO_UA)
                        .timeout(Duration::from_secs(7))
                        .send()
                        .await
                    {
                        if let Ok(outer) = resp.json::<Value>().await {
                            let code1 = outer.get("code").or_else(|| outer.get("Code")).and_then(|v| v.as_i64()).unwrap_or(0);
                            let code2 = outer.pointer("/video_info/code").or_else(|| outer.pointer("/video_info/Code")).and_then(|v| v.as_i64()).unwrap_or(0);
                            if code1 == 0 && code2 == 0 {
                                if let Some(info) = outer.pointer("/video_info/data") {
                                    if let Some(parsed) = parse_video_model_json(info, vid, quality, prefer_h264) {
                                        let codec = parsed.get("codec").and_then(|v| v.as_str()).unwrap_or("");
                                        if codec != "bytevc2" {
                                            return Ok(parsed);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    first_parsed.ok_or_else(|| anyhow::anyhow!("App 接口未返回可解码片源"))
}

fn device_values_v5(identity: &V5DeviceIdentity) -> Vec<(String, String)> {
    let os_api = if identity.os_version == "16" { "36" } else { "35" };
    vec![
        ("aid".into(), "8662".into()),
        ("app_name".into(), "novelread".into()),
        ("version_code".into(), "74532".into()),
        ("version_name".into(), "7.4.5.32".into()),
        ("update_version_code".into(), "74532".into()),
        ("manifest_version_code".into(), "74532".into()),
        ("os".into(), "android".into()),
        ("ssmix".into(), "a".into()),
        ("channel".into(), "update_64".into()),
        ("device_platform".into(), "android".into()),
        ("device_type".into(), identity.device_type.clone()),
        ("device_brand".into(), identity.device_brand.clone()),
        ("os_version".into(), identity.os_version.clone()),
        ("os_api".into(), os_api.into()),
        ("ac".into(), "wifi".into()),
        ("language".into(), "zh".into()),
        ("host_abi".into(), "arm64-v8a".into()),
        ("iid".into(), identity.iid.clone()),
        ("cdid".into(), identity.cdid.clone()),
        ("device_id".into(), identity.device_id.clone()),
    ]
}

fn device_values_legacy(identity: &V5DeviceIdentity) -> Vec<(String, String)> {
    vec![
        ("aid".into(), "8662".into()),
        ("app_name".into(), "novelread".into()),
        ("version_code".into(), "74332".into()),
        ("version_name".into(), "7.4.3.32".into()),
        ("channel".into(), "vivo_8662_64".into()),
        ("device_platform".into(), "android".into()),
        ("device_type".into(), "PGT-AN10".into()),
        ("os_version".into(), "12".into()),
        ("update_version_code".into(), "74332".into()),
        ("iid".into(), identity.iid.clone()),
        ("cdid".into(), identity.cdid.clone()),
        ("device_id".into(), identity.device_id.clone()),
    ]
}

async fn post_signed_playback(
    client: &Client,
    url: &str,
    values: &[(String, String)],
    body_gz: &[u8],
    identity: &V5DeviceIdentity,
    use_v5: bool,
    ua: &str,
) -> anyhow::Result<Value> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let resp = if use_v5 {
        let (signed_url, headers) = sign_playback_v5(url, values, Some(body_gz), now_ms, 369, identity)?;
        let mut req = client
            .post(&signed_url)
            .header("User-Agent", ua)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json; charset=utf-8")
            .header("Content-Encoding", "gzip")
            .body(body_gz.to_vec())
            .timeout(Duration::from_secs(5));
        for (k, v) in headers {
            req = req.header(&k, &v);
        }
        req.send().await?
    } else {
        let khronos = (now_ms / 1000) as u64;
        let mut parts: Vec<String> = values
            .iter()
            .map(|(k, v)| format!("{}={}", encode_v5_param(k), encode_v5_param(v)))
            .collect();
        parts.push(format!("ts={}", khronos));
        parts.push(format!("_rticket={}", now_ms));
        let query = parts.join("&");
        let sig_headers = sign_player_headers(&query, Some(body_gz), khronos);
        let full_url = format!("{}?{}", url, query);
        let mut req = client
            .post(&full_url)
            .header("User-Agent", ua)
            .header("Accept", "application/json; charset=utf-8,application/x-protobuf")
            .header("sdk-version", "2")
            .header("x-xs-from-web", "0")
            .header("passport-sdk-version", "5051452")
            .header("x-ss-dp", "8662")
            .header("Content-Type", "application/json; charset=UTF-8")
            .header("Content-Encoding", "gzip")
            .body(body_gz.to_vec())
            .timeout(Duration::from_secs(5));
        for (k, v) in sig_headers {
            req = req.header(&k, &v);
        }
        req = req.header("x-ss-req-ticket", now_ms.to_string());
        req.send().await?
    };

    if !resp.status().is_success() {
        anyhow::bail!("HTTP {}", resp.status());
    }
    let text = resp.text().await?;
    if text.trim().is_empty() {
        anyhow::bail!("EMPTY_RESPONSE");
    }
    Ok(serde_json::from_str(&text)?)
}

pub async fn fetch_app_play_url(
    client: &Client,
    vid: &str,
    content_type: &str,
    quality: &str,
    prefer_h264: bool,
) -> anyhow::Result<Value> {
    let ct = if content_type == "1001" || content_type == "1004" {
        content_type
    } else {
        "1004"
    };
    let mut identity = ensure_device_identity(client).await?;
    let mut errors: Vec<String> = Vec::new();
    let mut rotated = false;

    let preload_payload = serde_json::to_vec(&json!({
        "biz_param": {
            "detail_page_version": 0,
            "device_level": 2,
            "disable_digg_stat": false,
            "disable_video_relate_book": false,
            "need_all_video_definition": true,
            "need_mp4_align": false,
            "use_os_player": false,
            "use_server_dns": false,
            "video_platform": 1024
        },
        "mixed_video_id_map": { ct: [vid] },
        "dr_scene": "preload"
    }))?;
    let preload_gz = gzip_bytes(&preload_payload)?;

    let player_payload = serde_json::to_vec(&json!({
        "biz_param": {
            "detail_page_version": 0,
            "device_level": 1,
            "disable_digg_stat": false,
            "disable_video_relate_book": false,
            "need_all_video_definition": true,
            "need_mp4_align": false,
            "use_os_player": false,
            "use_server_dns": false,
            "video_platform": 1024
        },
        "mixed_video_id_map": { ct: [vid] },
        "dr_scene": "player"
    }))?;
    let player_gz = gzip_bytes(&player_payload)?;

    let model_payload = serde_json::to_vec(&json!({
        "biz_param": {
            "detail_page_version": 0,
            "device_level": 3,
            "disable_digg_stat": false,
            "from_video_id": "",
            "need_all_video_definition": true,
            "need_mp4_align": false,
            "source": 9,
            "use_os_player": false,
            "use_server_dns": false,
            "video_platform": 3
        },
        "content_type": ct.parse::<i64>().unwrap_or(1004),
        "video_id": vid
    }))?;
    let model_gz = gzip_bytes(&model_payload)?;

    enum PlayRoute<'a> {
        GetTab { id: &'a str, url: &'a str, single: bool },
        PostPreload { id: String, url: String },
        PostPlayer { id: &'a str, url: &'a str, gz: &'a [u8], use_v5: bool, ua: &'a str },
    }

    impl<'a> PlayRoute<'a> {
        fn route_id(&self) -> &str {
            match self {
                Self::GetTab { id, .. } => id,
                Self::PostPreload { id, .. } => id.as_str(),
                Self::PostPlayer { id, .. } => id,
            }
        }
    }

    let mut routes: Vec<PlayRoute<'_>> = vec![
        PlayRoute::GetTab { id: "video_tab", url: VIDEO_TAB_API, single: false },
        PlayRoute::GetTab { id: "single_tab", url: SINGLE_TAB_API, single: true },
    ];
    for host in PRELOAD_HOSTS {
        routes.push(PlayRoute::PostPreload {
            id: format!("preload:{}", host),
            url: format!("https://{}/novel/player/multi_video_model/preload/v1", host),
        });
    }
    routes.extend([
        PlayRoute::PostPlayer { id: "player_b", url: PLAYER_B_API, gz: &player_gz, use_v5: true, ua: "okhttp/4.12.0" },
        PlayRoute::PostPlayer { id: "player_a", url: PLAYER_A_API, gz: &player_gz, use_v5: true, ua: "okhttp/4.12.0" },
        PlayRoute::PostPlayer { id: "model_0", url: MODEL_0_API, gz: &model_gz, use_v5: true, ua: PLAYBACK_UA },
        PlayRoute::PostPlayer { id: "legacy", url: VIDEO_LEGACY_API, gz: &player_gz, use_v5: false, ua: PLAYBACK_UA },
    ]);

    let last_route = LAST_PLAY_ROUTE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|g| g.clone());
    if let Some(ref fav) = last_route {
        if let Some(idx) = routes.iter().position(|r| r.route_id() == fav) {
            if idx > 0 {
                let winner = routes.remove(idx);
                routes.insert(0, winner);
            }
        }
    }

    let record_winner = |route_id: &str| {
        if let Ok(mut g) = LAST_PLAY_ROUTE.get_or_init(|| Mutex::new(None)).lock() {
            *g = Some(route_id.to_string());
        }
    };

    for route in routes {
        let route_id = route.route_id().to_string();
        let json_res: Result<Value, String> = match route {
            PlayRoute::GetTab { url, single, .. } => {
                let now_ms = chrono::Utc::now().timestamp_millis();
                let khronos = (now_ms / 1000) as u64;
                let mut params = device_values_legacy(&identity);
                params.extend([
                    ("video_id".into(), vid.into()),
                    ("video_id_type".into(), "0".into()),
                    ("device_level".into(), "1".into()),
                    ("need_all_video_definition".into(), if single { "true" } else { "1" }.into()),
                    ("need_mp4_align".into(), if single { "false" } else { "0" }.into()),
                    ("use_os_player".into(), if single { "false" } else { "0" }.into()),
                    ("video_platform".into(), "1024".into()),
                    ("source".into(), "0".into()),
                    ("from_video_id".into(), String::new()),
                    ("ts".into(), khronos.to_string()),
                    ("_rticket".into(), now_ms.to_string()),
                ]);
                let query: String = params
                    .iter()
                    .map(|(k, v)| format!("{}={}", encode_v5_param(k), encode_v5_param(v)))
                    .collect::<Vec<_>>()
                    .join("&");
                let sig_headers = sign_player_headers(&query, None, khronos);
                let full_url = format!("{}?{}", url, query);
                let mut req = client
                    .get(&full_url)
                    .header("User-Agent", PLAYBACK_UA)
                    .header("Accept", "application/json; charset=utf-8,application/x-protobuf")
                    .header("sdk-version", "2")
                    .header("x-xs-from-web", "0")
                    .header("passport-sdk-version", "5051452")
                    .header("x-ss-dp", "8662")
                    .timeout(Duration::from_secs(5));
                for (k, v) in sig_headers {
                    req = req.header(&k, &v);
                }
                req = req.header("x-ss-req-ticket", now_ms.to_string());

                match req.send().await {
                    Ok(resp) if resp.status().is_success() => match resp.text().await {
                        Ok(text) if !text.trim().is_empty() => serde_json::from_str::<Value>(&text)
                            .map_err(|e| format!("JSON解析失败: {}", e)),
                        Ok(_) => Err("空响应".to_string()),
                        Err(e) => Err(e.to_string()),
                    },
                    Ok(r) => Err(format!("HTTP {}", r.status())),
                    Err(e) => Err(e.to_string()),
                }
            }
            PlayRoute::PostPreload { ref url, .. } => {
                let v5_vals = device_values_v5(&identity);
                let build_id = PROFILES
                    .iter()
                    .find(|p| p.model == identity.device_type)
                    .map(|p| p.build_id)
                    .unwrap_or("BP2A.250605.031.A3");
                let v5_ua = format!(
                    "com.phoenix.read/74532 (Linux; U; Android {}; zh_CN; {}; Build/{}; Cronet/TTNetVersion:04657795 2026-01-23 QuicVersion:c67e9834 2025-09-08)",
                    identity.os_version, identity.device_type, build_id
                );
                post_signed_playback(client, url, &v5_vals, &preload_gz, &identity, true, &v5_ua)
                    .await
                    .map_err(|e| e.to_string())
            }
            PlayRoute::PostPlayer { url, gz, use_v5, ua, .. } => {
                let legacy_vals = device_values_legacy(&identity);
                post_signed_playback(client, url, &legacy_vals, gz, &identity, use_v5, ua)
                    .await
                    .map_err(|e| e.to_string())
            }
        };

        match json_res {
            Ok(json_resp) => {
                let bcode = json_resp
                    .get("code")
                    .or_else(|| json_resp.get("Code"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                if bcode == 0 {
                    if let Some(model) = extract_video_model(&json_resp, vid, ct) {
                        if let Ok(parsed) = resolve_app_play_model(client, &model, vid, quality, prefer_h264).await {
                            record_winner(&route_id);
                            return Ok(parsed);
                        }
                    }
                    errors.push(format!("{}: 缺少有效 video_model", route_id));
                } else {
                    errors.push(format!("{}: code={}", route_id, bcode));
                    if bcode == 110001 && !rotated {
                        rotated = true;
                        rotate_device_identity();
                        if let Ok(new_id) = ensure_device_identity(client).await {
                            identity = new_id;
                        }
                    }
                }
            }
            Err(err) => errors.push(format!("{}: {}", route_id, err)),
        }
    }

    anyhow::bail!("App 接口暂未返回本集可用片源（{}）", errors.join("; "))
}

fn detail_content_type(v: Option<&Value>, fallback: &str) -> String {
    let raw = val_id_str(v);
    if raw == "1001" || raw == "1004" {
        raw
    } else {
        fallback.to_string()
    }
}

fn non_neg_int(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64().filter(|&x| x >= 0),
        Value::String(s) => s.trim().parse::<i64>().ok().filter(|&x| x >= 0),
        _ => None,
    }
}

pub async fn fetch_app_episode_list(client: &Client, series_id: &str) -> anyhow::Result<Value> {
    let sid = series_id.trim();
    if sid.is_empty() || !sid.bytes().all(|b| b.is_ascii_digit()) {
        anyhow::bail!("红果剧集编号无效");
    }

    let payload_bytes = serde_json::to_vec(&json!({
        "series_id": sid,
        "biz_param": {
            "caller_scene": "single_col",
            "detail_page_version": 0,
            "from_video_id": "",
            "need_all_video_definition": false,
            "need_mp4_align": false,
            "source": 4,
            "video_id_type": 1
        }
    }))?;
    let body_gz = gzip_bytes(&payload_bytes)?;
    let mut last_err = String::new();

    for (attempt, host) in APP_DETAIL_EDGE_HOSTS.iter().enumerate() {
        let identity = ensure_device_identity(client).await?;
        let os_api = if identity.os_version == "16" { "36" } else { "35" };
        let build_id = PROFILES
            .iter()
            .find(|p| p.model == identity.device_type)
            .map(|p| p.build_id)
            .unwrap_or("BP2A.250605.031.A3");
        let ua = format!(
            "com.phoenix.read/74532 (Linux; U; Android {}; zh_CN; {}; Build/{}; Cronet/TTNetVersion:04657795 2026-01-23 QuicVersion:c67e9834 2025-09-08)",
            identity.os_version, identity.device_type, build_id
        );

        let now_ms = chrono::Utc::now().timestamp_millis();
        let values: Vec<(String, String)> = vec![
            ("aid".into(), "8662".into()),
            ("app_name".into(), "novelread".into()),
            ("version_code".into(), "74532".into()),
            ("version_name".into(), "7.4.5.32".into()),
            ("update_version_code".into(), "74532".into()),
            ("manifest_version_code".into(), "74532".into()),
            ("os".into(), "android".into()),
            ("ssmix".into(), "a".into()),
            ("channel".into(), "update_64".into()),
            ("device_platform".into(), "android".into()),
            ("device_type".into(), identity.device_type.clone()),
            ("device_brand".into(), identity.device_brand.clone()),
            ("os_version".into(), identity.os_version.clone()),
            ("os_api".into(), os_api.into()),
            ("ac".into(), "wifi".into()),
            ("language".into(), "zh".into()),
            ("host_abi".into(), "arm64-v8a".into()),
            ("iid".into(), identity.iid.clone()),
            ("cdid".into(), identity.cdid.clone()),
            ("device_id".into(), identity.device_id.clone()),
        ];

        let base_url = format!("https://{}/novel/player/video_detail/v1/", host);
        let resp_res = if attempt < 4 {
            let khronos = (now_ms / 1000) as u64;
            let mut query_parts: Vec<String> = values
                .iter()
                .map(|(k, v)| format!("{}={}", encode_v5_param(k), encode_v5_param(v)))
                .collect();
            query_parts.push(format!("ts={}", khronos));
            query_parts.push(format!("_rticket={}", now_ms));
            let query = query_parts.join("&");
            let sig_headers = sign_player_headers(&query, Some(&body_gz), khronos);
            let url = format!("{}?{}", base_url, query);
            let mut req = client
                .post(&url)
                .header("User-Agent", &ua)
                .header("Accept", "application/json; charset=utf-8,application/x-protobuf")
                .header("sdk-version", "2")
                .header("x-xs-from-web", "0")
                .header("passport-sdk-version", "5051452")
                .header("x-ss-dp", "8662")
                .header("Content-Type", "application/json; charset=UTF-8")
                .header("Content-Encoding", "gzip")
                .body(body_gz.clone())
                .timeout(Duration::from_secs(10));
            for (k, v) in sig_headers {
                req = req.header(&k, &v);
            }
            req = req.header("x-ss-req-ticket", now_ms.to_string());
            req.send().await
        } else {
            let Ok((signed_url, v5_headers)) =
                sign_playback_v5(&base_url, &values, Some(&body_gz), now_ms, 369, &identity)
            else {
                last_err = "V5 签名失败".to_string();
                continue;
            };
            let mut req = client
                .post(&signed_url)
                .header("User-Agent", "okhttp/4.12.0")
                .header("Accept", "application/json")
                .header("Content-Type", "application/json; charset=utf-8")
                .header("Content-Encoding", "gzip")
                .body(body_gz.clone())
                .timeout(Duration::from_secs(10));
            for (k, v) in v5_headers {
                req = req.header(&k, &v);
            }
            req.send().await
        };

        let resp = match resp_res {
            Ok(r) => r,
            Err(e) => {
                last_err = e.to_string();
                rotate_device_identity();
                continue;
            }
        };
        let status = resp.status();
        if status.is_server_error() {
            last_err = format!("HTTP {}", status);
            rotate_device_identity();
            continue;
        }
        if !status.is_success() {
            last_err = format!("HTTP {}", status);
            continue;
        }
        let json_resp: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                last_err = e.to_string();
                rotate_device_identity();
                continue;
            }
        };
        let bcode = json_resp.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
        if bcode != 0 {
            last_err = format!("App 详情接口返回错误码 {}", bcode);
            if bcode == 110001 {
                rotate_device_identity();
            }
            continue;
        }

        let Some(vd) = json_resp.pointer("/data/video_data") else {
            last_err = "App 详情未返回 video_data".to_string();
            continue;
        };
        if val_id_str(vd.get("series_id")) != sid {
            last_err = "App 详情返回的剧集与请求不一致".to_string();
            continue;
        }
        let Some(rows) = vd.get("video_list").and_then(|v| v.as_array()) else {
            last_err = "App 详情分集列表为空".to_string();
            continue;
        };
        if rows.is_empty() {
            last_err = "App 详情分集列表为空".to_string();
            continue;
        }

        let series_type = detail_content_type(vd.get("content_type"), "");
        let series_title = vd
            .get("series_title")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("未命名短剧")
            .to_string();
        let series_cover = normalize_cover_url(
            vd.get("series_cover")
                .or_else(|| vd.get("cover_url"))
                .and_then(|v| v.as_str())
                .unwrap_or(""),
        );

        let mut episodes: Vec<Value> = Vec::with_capacity(rows.len());
        let mut seen_vids = std::collections::HashSet::with_capacity(rows.len());
        let mut seen_indices = std::collections::HashSet::with_capacity(rows.len());
        let mut bad_row = false;

        for (idx, item) in rows.iter().enumerate() {
            let vid = val_id_str(item.get("vid"));
            let item_sid = val_id_str(item.get("series_id"));
            if vid.is_empty() || !vid.bytes().all(|b| b.is_ascii_digit()) || (!item_sid.is_empty() && item_sid != sid) {
                bad_row = true;
                break;
            }
            let vid_index = item
                .get("vid_index")
                .and_then(|v| v.as_i64())
                .filter(|&n| n > 0)
                .unwrap_or((idx + 1) as i64);
            if !seen_vids.insert(vid.clone()) || !seen_indices.insert(vid_index) {
                bad_row = true;
                break;
            }
            let ep_cover = normalize_cover_url(
                item.get("cover_url")
                    .or_else(|| item.get("series_cover"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
            );
            let final_cover = if ep_cover.is_empty() { series_cover.clone() } else { ep_cover };
            let ct_fallback = if series_type.is_empty() { "1004" } else { series_type.as_str() };
            let ep_ct = detail_content_type(item.get("content_type"), ct_fallback);

            let mut ep = serde_json::Map::new();
            ep.insert("vid".into(), json!(vid));
            ep.insert("vid_index".into(), json!(vid_index));
            ep.insert("title".into(), json!(item.get("title").and_then(|v| v.as_str()).unwrap_or("")));
            ep.insert("series_id".into(), json!(sid));
            ep.insert("series_title".into(), json!(series_title));
            ep.insert("cover".into(), json!(final_cover));
            ep.insert("content_type".into(), json!(ep_ct));
            ep.insert("web_available".into(), Value::Null);
            ep.insert("locked".into(), json!(item.get("disable_play").and_then(|v| v.as_bool()) == Some(true)));
            if let Some(lc) = non_neg_int(item.get("digged_count").or_else(|| item.get("digg_count")).or_else(|| item.get("like_count"))) {
                ep.insert("like_count".into(), json!(lc));
            }
            if let Some(cc) = non_neg_int(item.get("comment_count")) {
                ep.insert("comment_count".into(), json!(cc));
            }
            episodes.push(Value::Object(ep));
        }

        if bad_row || episodes.is_empty() {
            last_err = "App 详情分集数据异常".to_string();
            continue;
        }
        episodes.sort_by_key(|e| e.get("vid_index").and_then(|v| v.as_i64()).unwrap_or(0));

        let expected_cnt = non_neg_int(vd.get("episode_cnt")).unwrap_or(0);
        if expected_cnt > episodes.len() as i64 {
            last_err = format!("App 详情分集列表不完整({}/{})", episodes.len(), expected_cnt);
            continue;
        }

        let cover = if !series_cover.is_empty() {
            series_cover
        } else {
            episodes
                .first()
                .and_then(|e| e.get("cover").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string()
        };
        let ep_ct0 = episodes
            .first()
            .and_then(|e| e.get("content_type").and_then(|v| v.as_str()))
            .unwrap_or("1004")
            .to_string();
        let series_digg = non_neg_int(
            vd.get("digg_cnt")
                .or_else(|| vd.get("series_like_count"))
                .or_else(|| vd.get("like_count")),
        );

        let mut res = serde_json::Map::new();
        res.insert("series_id".into(), json!(sid));
        res.insert("series_title".into(), json!(series_title));
        res.insert("cover".into(), json!(cover));
        res.insert("description".into(), json!(vd.get("series_intro").and_then(|v| v.as_str()).unwrap_or("")));
        res.insert(
            "content_type".into(),
            json!(if !series_type.is_empty() { series_type } else { ep_ct0 }),
        );
        res.insert("total".into(), json!(episodes.len()));
        res.insert("episode_count".into(), json!(episodes.len()));
        res.insert("complete".into(), json!(true));
        res.insert("web_accessible_episodes".into(), Value::Null);
        res.insert("episodes".into(), Value::Array(episodes));
        res.insert("source".into(), json!("app"));
        if let Some(d) = series_digg.filter(|&n| n > 0) {
            res.insert("like_count".into(), json!(d));
        }
        return Ok(Value::Object(res));
    }

    anyhow::bail!("App 分集详情获取失败: {}", last_err)
}

pub async fn fetch_app_album_episode_list(client: &Client, album_id: &str) -> anyhow::Result<Value> {
    let aid = album_id.trim();
    if aid.is_empty() || !aid.bytes().all(|b| b.is_ascii_digit()) {
        anyhow::bail!("合集编号无效");
    }
    let body = serde_json::to_vec(&json!({
        "album_id": aid,
        "series_ids": [],
        "need_video_detail_info": true,
        "biz_param": { "video_platform": 3 }
    }))?;
    let mut last_err = String::new();
    for _ in 0..3 {
        let (url, headers) = sign_metadata_request("/novel/player/album_detail/v1/", &[], Some(&body))?;
        let mut req = client
            .post(&url)
            .header("Content-Type", "application/json; charset=utf-8")
            .body(body.clone())
            .timeout(Duration::from_secs(10));
        for (k, v) in headers {
            req = req.header(&k, &v);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                last_err = e.to_string();
                continue;
            }
        };
        let payload: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                last_err = e.to_string();
                continue;
            }
        };
        if payload.get("code").and_then(|v| v.as_i64()).unwrap_or(-1) != 0 {
            last_err = "云端未确认合集请求成功".to_string();
            continue;
        }
        let Some(album) = payload.pointer("/data/album_data") else {
            last_err = "合集详情缺少 album_data".to_string();
            continue;
        };
        let reported = val_id_str(album.get("album_id_str").or_else(|| album.get("album_id")));
        if reported != aid {
            last_err = "合集详情与请求不一致".to_string();
            continue;
        }
        let rows = album
            .get("video_detail_list")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let expected = non_neg_int(album.get("episode_cnt")).unwrap_or(0);
        if rows.is_empty() || rows.len() > 2000 || (expected > 0 && expected as usize != rows.len()) {
            last_err = "合集目录不完整".to_string();
            continue;
        }
        let series_title = album
            .get("title")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("未命名合集")
            .to_string();
        let cover = normalize_cover_url(album.get("cover").and_then(|v| v.as_str()).unwrap_or(""));
        let mut seen = std::collections::HashSet::new();
        let mut episodes = Vec::with_capacity(rows.len());
        for (idx, row) in rows.iter().enumerate() {
            let vid = val_id_str(row.get("series_id_str").or_else(|| row.get("series_id")));
            if vid.is_empty() || !seen.insert(vid.clone()) {
                continue;
            }
            let ep_title = row
                .get("series_title")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(String::from)
                .unwrap_or_else(|| format!("第{}集", idx + 1));
            episodes.push(json!({
                "vid": vid,
                "vid_index": (idx + 1) as i64,
                "title": ep_title,
                "series_id": aid,
                "series_title": series_title,
                "cover": cover,
                "content_type": "1001",
                "web_available": true,
                "locked": false,
            }));
        }
        if episodes.is_empty() {
            last_err = "合集视频数据无效".to_string();
            continue;
        }
        return Ok(json!({
            "series_id": aid,
            "series_title": series_title,
            "cover": cover,
            "description": album.get("intro").and_then(|v| v.as_str()).unwrap_or(""),
            "content_type": "1003",
            "source": "app-album",
            "total": episodes.len(),
            "episode_count": episodes.len(),
            "complete": true,
            "web_accessible_episodes": episodes.len(),
            "episodes": episodes,
        }));
    }
    anyhow::bail!("App 合集详情获取失败: {}", last_err)
}

fn clean_app_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in decode_html_entities(s).chars() {
        if ch == '<' {
            in_tag = true;
        } else if ch == '>' {
            in_tag = false;
        } else if !in_tag {
            out.push(ch);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn val_id_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn app_tags(video: &Value) -> Vec<String> {
    let raw = video
        .get("category_schema")
        .or_else(|| video.pointer("/video_detail/category_schema"));
    let parsed: Vec<Value> = match raw {
        Some(Value::String(s)) if s.trim().starts_with('[') => serde_json::from_str(s).unwrap_or_default(),
        Some(Value::Array(arr)) => arr.clone(),
        _ => Vec::new(),
    };
    let mut tags = Vec::new();
    for entry in parsed {
        let name = match entry {
            Value::String(s) => clean_app_text(&s),
            _ => clean_app_text(
                entry
                    .get("name")
                    .or_else(|| entry.get("tag_name"))
                    .or_else(|| entry.get("title"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
            ),
        };
        if !name.is_empty() && !tags.contains(&name) {
            tags.push(name);
            if tags.len() >= 4 {
                break;
            }
        }
    }
    tags
}

fn app_rating(sources: &[&Value]) -> Option<f64> {
    for src in sources {
        for key in ["rating", "score", "series_score", "book_score", "score_text"] {
            if let Some(val) = src.get(key) {
                let s = match val {
                    Value::Number(n) => n.to_string(),
                    Value::String(st) => st.trim().trim_end_matches('分').trim().to_string(),
                    _ => continue,
                };
                if let Ok(num) = s.parse::<f64>() {
                    if num > 0.0 && num <= 10.0 {
                        return Some((num * 10.0).round() / 10.0);
                    }
                }
            }
        }
        if let Some(arr) = src.get("sub_title_list").and_then(|v| v.as_array()) {
            for entry in arr {
                let txt = entry.as_str().or_else(|| entry.get("content").and_then(|v| v.as_str())).or_else(|| entry.get("text").and_then(|v| v.as_str())).unwrap_or("");
                let cleaned = clean_app_text(txt);
                if let Some(num_str) = cleaned.strip_suffix('分') {
                    if let Ok(num) = num_str.trim().parse::<f64>() {
                        if num > 0.0 && num <= 10.0 {
                            return Some((num * 10.0).round() / 10.0);
                        }
                    }
                }
            }
        }
    }
    None
}

fn app_heat(sources: &[&Value]) -> String {
    let format_num = |num: f64| -> String {
        if !num.is_finite() || num <= 0.0 { return String::new(); }
        if num >= 1e8 { format!("{}亿热度", format!("{:.1}", num / 1e8).trim_end_matches(".0")) }
        else if num >= 1e4 { format!("{}万热度", format!("{:.1}", num / 1e4).trim_end_matches(".0")) }
        else { format!("{}热度", num.round() as i64) }
    };
    for src in sources {
        for key in ["heat_text", "heatText", "hot_text", "hotText", "rec_text", "heat", "popularity_text", "read_count_text", "play_count_text"] {
            if let Some(v) = src.get(key) {
                match v {
                    Value::Number(n) => {
                        let fmt = format_num(n.as_f64().unwrap_or(0.0));
                        if !fmt.is_empty() { return fmt; }
                    }
                    Value::String(s) => {
                        let t = clean_app_text(s);
                        if !t.is_empty() {
                            if let Ok(n) = t.parse::<f64>() { return format_num(n); }
                            if t.contains("热度") || t.contains("在看") || t.contains("播放") || t.contains("预约") {
                                return t.chars().take(32).collect();
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        for key in ["hot_score", "popularity", "heat_value", "heat_num", "play_count", "watch_count", "read_count"] {
            if let Some(n) = src.get(key).and_then(|v| v.as_f64()) {
                let fmt = format_num(n);
                if !fmt.is_empty() { return fmt; }
            }
        }
        if let Some(arr) = src.get("sub_title_list").and_then(|v| v.as_array()) {
            for entry in arr {
                let txt = entry.as_str().or_else(|| entry.get("content").and_then(|v| v.as_str())).or_else(|| entry.get("text").and_then(|v| v.as_str())).unwrap_or("");
                let t = clean_app_text(txt);
                if t.contains("热度") || t.contains("在看") || t.contains("播放") || t.contains("人看") {
                    return t.chars().take(32).collect();
                }
            }
        }
    }
    String::new()
}

fn playable_series(video: &Value) -> bool {
    let ct = video.get("content_type").and_then(|v| v.as_i64()).unwrap_or(1004);
    if !matches!(ct, 1 | 1003 | 1004) {
        return false;
    }
    let sid = val_id_str(video.get("series_id"));
    if ct == 1003 {
        let aid = val_id_str(video.pointer("/album_info/album_id_str").or_else(|| video.pointer("/album_info/album_id")));
        let ep_cnt = video.pointer("/album_info/episode_cnt").and_then(|v| v.as_i64()).unwrap_or(0);
        return !aid.is_empty() && aid == sid && ep_cnt > 0;
    }
    !sid.is_empty() && sid.bytes().all(|b| b.is_ascii_digit())
}

fn to_app_search_item(video: &Value, cell: &Value, shared_cell: bool, same_series: bool) -> Option<Value> {
    let ct = video.get("content_type").and_then(|v| v.as_i64()).unwrap_or(1004);
    let album = if ct == 1003 { video.get("album_info").unwrap_or(&Value::Null) } else { &Value::Null };
    let detail = video.get("video_detail").filter(|v| v.is_object()).unwrap_or(&Value::Null);
    let sid = if ct == 1003 {
        val_id_str(album.get("album_id_str").or_else(|| album.get("album_id")))
    } else {
        val_id_str(video.get("series_id"))
    };
    if sid.is_empty() || !sid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let title = clean_app_text(
        if !shared_cell {
            cell.pointer("/search_high_light/title/text").and_then(|v| v.as_str())
        } else {
            None
        }
        .or_else(|| album.get("title").and_then(|v| v.as_str()))
        .or_else(|| video.get("title").and_then(|v| v.as_str()))
        .or_else(|| detail.get("series_title").and_then(|v| v.as_str()))
        .or_else(|| if !shared_cell { cell.get("cell_name").and_then(|v| v.as_str()) } else { None })
        .unwrap_or(""),
    );
    if title.is_empty() {
        return None;
    }

    let scopes: Vec<&Value> = if shared_cell { vec![album, video, detail] } else { vec![album, video, detail, cell] };
    let rating = app_rating(&scopes);
    let heat = app_heat(&scopes);
    let cover = normalize_cover_url(
        album.get("cover")
            .or_else(|| video.get("cover"))
            .or_else(|| detail.get("series_cover"))
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    let ep_cnt = album
        .get("episode_cnt")
        .or_else(|| video.get("episode_cnt"))
        .or_else(|| detail.get("episode_cnt"))
        .or_else(|| video.get("episode_count"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let tags = app_tags(video);
    let desc = clean_app_text(
        album.get("intro")
            .or_else(|| video.get("series_intro"))
            .or_else(|| video.get("video_desc"))
            .or_else(|| detail.get("series_intro"))
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );

    let mut obj = serde_json::Map::new();
    obj.insert("series_id".into(), json!(sid));
    obj.insert("series_title".into(), json!(title));
    obj.insert("cover".into(), json!(cover));
    obj.insert("episode_count".into(), json!(ep_cnt));
    if !tags.is_empty() { obj.insert("tags".into(), json!(tags)); }
    obj.insert("description".into(), json!(desc));
    if let Some(r) = rating { obj.insert("rating".into(), json!(r)); }
    if !heat.is_empty() { obj.insert("heat".into(), json!(heat)); }
    if let Some(p) = video.get("play_cnt").or_else(|| video.get("play_count")).or_else(|| album.get("play_cnt")).or_else(|| detail.get("play_cnt")).and_then(|v| v.as_i64()).filter(|&n| n > 0) {
        obj.insert("play_count".into(), json!(p));
    }
    if let Some(f) = video.get("favorite_count").or_else(|| video.get("collect_count")).or_else(|| detail.get("favorite_count")).and_then(|v| v.as_i64()).filter(|&n| n > 0) {
        obj.insert("favorite_count".into(), json!(f));
    }
    if let Some(l) = video.get("like_count").or_else(|| video.get("digg_count")).or_else(|| detail.get("like_count")).and_then(|v| v.as_i64()).filter(|&n| n > 0) {
        obj.insert("like_count".into(), json!(l));
    }
    obj.insert("content_type".into(), json!(ct.to_string()));
    obj.insert("source".into(), json!("hongguo"));
    obj.insert("url".into(), json!(format!("https://hongguoduanju.com/detail?series_id={}", sid)));
    if same_series { obj.insert("same_series".into(), json!(true)); }
    Some(Value::Object(obj))
}

fn to_subscribe_item(sub: &Value, same_series: bool) -> Option<Value> {
    if !sub.is_object() { return None; }
    let nested = sub.get("subscribe_item").or_else(|| sub.get("subscribe_data")).filter(|v| v.is_object()).unwrap_or(&Value::Null);
    let detail = sub.get("video_detail").or_else(|| nested.get("video_detail")).filter(|v| v.is_object()).unwrap_or(&Value::Null);
    let sid = val_id_str(
        sub.get("series_id_str")
            .or_else(|| sub.get("item_id_str"))
            .or_else(|| sub.get("series_id"))
            .or_else(|| sub.get("item_id"))
            .or_else(|| nested.get("series_id_str"))
            .or_else(|| nested.get("series_id"))
            .or_else(|| detail.get("series_id")),
    );
    if sid.is_empty() || !sid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let title = clean_app_text(
        sub.get("name")
            .or_else(|| sub.get("title"))
            .or_else(|| sub.get("series_title"))
            .or_else(|| nested.get("name"))
            .or_else(|| nested.get("title"))
            .or_else(|| detail.get("series_title"))
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    if title.is_empty() { return None; }
    let cover = normalize_cover_url(
        sub.get("cover").or_else(|| sub.get("series_cover")).or_else(|| nested.get("cover")).or_else(|| detail.get("series_cover")).and_then(|v| v.as_str()).unwrap_or(""),
    );
    let mut heat = String::new();
    let mut schedule_text = clean_app_text(sub.get("sub_info").or_else(|| sub.get("expected_rec_text")).or_else(|| nested.get("sub_info")).and_then(|v| v.as_str()).unwrap_or(""));
    for list_val in [sub.get("sub_title_list"), nested.get("sub_title_list")] {
        if let Some(arr) = list_val.and_then(|v| v.as_array()) {
            for entry in arr {
                let txt = clean_app_text(entry.as_str().or_else(|| entry.get("content").and_then(|v| v.as_str())).or_else(|| entry.get("text").and_then(|v| v.as_str())).unwrap_or(""));
                if txt.is_empty() { continue; }
                if heat.is_empty() && (txt.contains("预约") || txt.contains("热度")) {
                    heat = txt;
                } else if schedule_text.is_empty() && (txt.contains("上线") || txt.contains("定档") || txt.contains("开播")) {
                    schedule_text = txt;
                }
            }
        }
    }
    let mut obj = serde_json::Map::new();
    obj.insert("series_id".into(), json!(sid));
    obj.insert("series_title".into(), json!(title));
    obj.insert("cover".into(), json!(cover));
    obj.insert("episode_count".into(), json!(0));
    obj.insert("upcoming".into(), json!(true));
    obj.insert("preview_badge".into(), json!("预告"));
    if !schedule_text.is_empty() { obj.insert("schedule_text".into(), json!(schedule_text)); }
    if !heat.is_empty() { obj.insert("heat".into(), json!(heat)); }
    obj.insert("content_type".into(), json!("1007"));
    obj.insert("source".into(), json!("hongguo"));
    obj.insert("url".into(), json!(format!("https://hongguoduanju.com/detail?series_id={}", sid)));
    if same_series { obj.insert("same_series".into(), json!(true)); }
    Some(Value::Object(obj))
}

fn collect_upcoming(cell: &Value, same_series: bool, out: &mut Vec<Value>) {
    if let Some(arr) = cell.get("subscribe_items").and_then(|v| v.as_array()) {
        for sub in arr {
            if let Some(item) = to_subscribe_item(sub, same_series) { out.push(item); }
        }
    }
    if let Some(sub) = cell.get("subscribe_item").filter(|v| v.is_object()) {
        if let Some(item) = to_subscribe_item(sub, same_series) { out.push(item); }
    }
    if let Some(arr) = cell.get("video_data").and_then(|v| v.as_array()) {
        for v in arr {
            let ct = v.get("content_type").and_then(|x| x.as_i64()).unwrap_or(0);
            let has_sub = v.get("subscribe_item").map(|s| s.is_object()).unwrap_or(false)
                && v.get("episode_cnt").or_else(|| v.get("episode_count")).and_then(|n| n.as_i64()).unwrap_or(0) <= 0;
            if ct == 1007 || has_sub {
                if let Some(item) = to_subscribe_item(v, same_series) { out.push(item); }
            }
        }
    }
}

pub async fn search_app(
    client: &Client,
    keyword: &str,
    page: i64,
    cursor: Option<&Value>,
) -> anyhow::Result<Value> {
    let kw = keyword.trim();
    if kw.is_empty() {
        anyhow::bail!("请输入搜索关键词");
    }
    let pg = page.clamp(1, 50);
    let identity = ensure_device_identity(client).await?;
    let search_id = cursor.and_then(|c| c.get("search_id")).and_then(|v| v.as_str());
    let passback = cursor.and_then(|c| c.get("passback")).and_then(|v| v.as_str());
    let next_offset = cursor.and_then(|c| c.get("next_offset")).and_then(|v| v.as_i64());

    let (url, headers) = sign_app_search_request(kw, pg, search_id, passback, next_offset, &identity)?;
    let mut req = client.get(&url).timeout(Duration::from_secs(9));
    for (k, v) in headers {
        req = req.header(&k, &v);
    }
    let resp = req.send().await?;
    let payload: Value = resp.json().await?;
    if payload.get("code").and_then(|v| v.as_i64()).unwrap_or(0) != 0 {
        anyhow::bail!("App 搜索返回业务错误");
    }
    let tabs = payload
        .get("search_tabs")
        .or_else(|| payload.pointer("/data/search_tabs"))
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow::anyhow!("App 搜索数据结构异常"))?;
    let tab = tabs
        .iter()
        .find(|t| t.get("tab_type").and_then(|v| v.as_i64()) == Some(11))
        .ok_or_else(|| anyhow::anyhow!("App 搜索暂未返回短剧结果"))?;

    let mut seen = std::collections::HashSet::new();
    let mut results = Vec::new();
    let mut push_item = |item: Value| {
        if let Some(sid) = item.get("series_id").and_then(|v| v.as_str()) {
            if seen.insert(sid.to_string()) {
                results.push(item);
            }
        }
    };

    if let Some(cells) = tab.get("data").and_then(|v| v.as_array()) {
        for cell in cells {
            let videos: Vec<&Value> = cell
                .get("video_data")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter(|v| playable_series(v)).collect())
                .unwrap_or_default();
            let shared = videos.len() > 1;
            for v in videos {
                if let Some(item) = to_app_search_item(v, cell, shared, false) {
                    push_item(item);
                }
            }
            let mut up = Vec::new();
            collect_upcoming(cell, false, &mut up);
            for item in up { push_item(item); }

            if let Some(sub_cells) = cell.get("cell_data").and_then(|v| v.as_array()) {
                for sc in sub_cells {
                    let mut up2 = Vec::new();
                    collect_upcoming(sc, false, &mut up2);
                    for item in up2 { push_item(item); }
                }
            }

            let lynx_val: Option<Value> = match cell.get("lynx_data") {
                Some(Value::Object(_)) => cell.get("lynx_data").cloned(),
                Some(Value::String(s)) => serde_json::from_str(s).ok(),
                _ => None,
            };
            if let Some(lynx) = lynx_val {
                let cname = cell.get("cell_name").or_else(|| lynx.get("cell_name")).and_then(|v| v.as_str()).unwrap_or("");
                let curl = cell.get("cell_url").or_else(|| lynx.get("cell_url")).and_then(|v| v.as_str()).unwrap_or("");
                let is_series = cname == "系列剧" || curl.contains("same_ip_same_series_land_page");
                let is_alt = cname == "其他版本" || curl.contains("same_ip_diff_series_land_page");

                let mut up3 = Vec::new();
                collect_upcoming(&lynx, is_series, &mut up3);
                for item in up3 { push_item(item); }

                if let Some(sub_cells) = lynx.get("cell_data").and_then(|v| v.as_array()) {
                    for sc in sub_cells {
                        if is_series || is_alt {
                            let sv: Vec<&Value> = sc
                                .get("video_data")
                                .and_then(|v| v.as_array())
                                .map(|arr| arr.iter().filter(|v| playable_series(v)).collect())
                                .unwrap_or_default();
                            let s_shared = sv.len() > 1;
                            for v in sv {
                                if let Some(item) = to_app_search_item(v, sc, s_shared, is_series) {
                                    push_item(item);
                                }
                            }
                        }
                        let mut up4 = Vec::new();
                        collect_upcoming(sc, is_series, &mut up4);
                        for item in up4 { push_item(item); }
                    }
                }
            }
        }
    }

    let has_more = tab.get("has_more").and_then(|v| v.as_bool()) == Some(true) && pg < 50;
    Ok(json!({
        "success": true,
        "results": results,
        "page": pg,
        "total": 0,
        "totalPages": 0,
        "hasMore": has_more,
        "nextPage": if has_more { Value::from(pg + 1) } else { Value::Null },
        "channel": "app",
        "cursor": {
            "search_id": tab.get("search_id").and_then(|v| v.as_str()).unwrap_or(""),
            "passback": tab.get("passback").and_then(|v| v.as_str()).unwrap_or(""),
            "next_offset": tab.get("next_offset").and_then(|v| v.as_i64()),
        },
        "source": "hongguo",
    }))
}
