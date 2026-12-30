use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};
use aes::cipher::{block_padding::NoPadding, BlockEncryptMut, KeyIvInit};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use md5::{Digest as Md5Digest, Md5};
use rand::rngs::OsRng;
use rand::RngCore;
use reqwest::Client;
use serde_json::{json, Value};
use sm3::Sm3;
use tokio::sync::Mutex as AsyncMutex;

use crate::storage::sqlite::SqliteStore;

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;

const BASE_URL: &str = "https://api5-normal-sinfonlineb.fqnovel.com";
const USER_AGENT: &str = "com.phoenix.read/73532 (Linux; U; Android 16; zh_CN; 25053RT47C; Build/BP2A.250605.031.A3; Cronet/TTNetVersion:04657795 2026-01-23 QuicVersion:c67e9834 2025-09-08)";
const ARGUS_KEY_HEX: &str = "ac1adaae95a7af94a5114ab3b3a97dd80050aa0a39314c40528caec95256c28c";

const MAX_TEXT_LEN: usize = 200;
const MAX_TIME_SECONDS: f64 = 604800.0;
const PAGE_COUNT: i64 = 90;
const MAX_PAGES: usize = 40;
const MAX_ITEMS: usize = 3000;
const REQUEST_TIMEOUT_SECS: u64 = 20;
const EFFECTIVE_DURATION_MS: i64 = 3_600_000;
const MAX_DURATION_MS: i64 = 24 * 60 * 60 * 1000;
const MAX_EMPTY_PAGES: usize = 2;
const PAGE_GAP_MS: u64 = 120;
const CACHE_TTL_OK: Duration = Duration::from_secs(300);
const CACHE_TTL_FAIL: Duration = Duration::from_secs(15);
const CACHE_MAX: usize = 64;

#[derive(Clone)]
struct CachedDanmaku {
    expires: Instant,
    items: Vec<Value>,
    result: Value,
}

static DANMAKU_CACHE: StdMutex<Option<HashMap<String, CachedDanmaku>>> = StdMutex::new(None);
static DEVICE_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

fn md5_digest(data: &[u8]) -> [u8; 16] {
    let mut h = Md5::new();
    h.update(data);
    let out = h.finalize();
    let mut arr = [0u8; 16];
    arr.copy_from_slice(&out);
    arr
}

fn sm3_digest(data: &[u8]) -> [u8; 32] {
    let mut h = Sm3::new();
    h.update(data);
    let out = h.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

fn pad_pkcs7_16(data: &[u8]) -> Vec<u8> {
    let padding = 16 - (data.len() % 16);
    let mut out = Vec::with_capacity(data.len() + padding);
    out.extend_from_slice(data);
    out.resize(data.len() + padding, padding as u8);
    out
}

fn put_uvarint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            out.push(byte | 0x80);
        } else {
            out.push(byte);
            break;
        }
    }
}

pub fn new_device_id() -> String {
    let mut buf = [0u8; 8];
    OsRng.fill_bytes(&mut buf);
    let raw = u64::from_be_bytes(buf);
    format!("{}", 1_000_000_000_000_000_000u64 + (raw % 8_000_000_000_000_000_000u64))
}

fn is_19_digits(s: &str) -> bool {
    s.len() == 19 && s.bytes().all(|b| b.is_ascii_digit())
}

async fn get_or_create_danmaku_identity(store: &SqliteStore) -> (String, String) {
    let _g = DEVICE_LOCK.lock().await;
    if let Some(val) = store.get_kv("danmaku_device_identity") {
        let d = val.get("deviceId").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let i = val.get("installId").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if is_19_digits(&d) && is_19_digits(&i) {
            return (d, i);
        }
    }
    let d = new_device_id();
    let i = new_device_id();
    let _ = store.set_kv("danmaku_device_identity", &json!({ "deviceId": d, "installId": i }));
    (d, i)
}

fn quote_plus(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

pub fn build_query(stamp_ms: i64, device_id: &str, install_id: &str) -> String {
    let mut params = BTreeMap::new();
    params.insert("_rticket", stamp_ms.to_string());
    params.insert("ac", "wifi".into());
    params.insert("aid", "8662".into());
    params.insert("app_name", "novelread".into());
    params.insert("channel", "update_64".into());
    params.insert("device_brand", "Redmi".into());
    params.insert("device_id", device_id.to_string());
    params.insert("device_platform", "android".into());
    params.insert("device_type", "25053RT47C".into());
    params.insert("dpi", "520".into());
    params.insert("iid", install_id.to_string());
    params.insert("language", "zh".into());
    params.insert("manifest_version_code", "73532".into());
    params.insert("os", "android".into());
    params.insert("os_api", "36".into());
    params.insert("os_version", "16".into());
    params.insert("resolution", "1280*2772".into());
    params.insert("ssmix", "a".into());
    params.insert("update_version_code", "73532".into());
    params.insert("version_code", "73532".into());
    params.insert("version_name", "7.3.5.32".into());
    params
        .into_iter()
        .map(|(k, v)| format!("{}={}", quote_plus(k), quote_plus(&v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// X-Gorgon 签名（忠实保持 box[i] = box[j] 赋值，不可改作交换）。
pub fn comment_x_gorgon(raw_query: &str, stamp: i64, nonce: &[u8]) -> String {
    let head2 = (((nonce[0] % 7) + 1) << 5) as u8;
    let head3 = 0xE0 | (nonce[1] & 0x0F);

    let mut seed = [0u8; 20];
    let digest = md5_digest(raw_query.as_bytes());
    seed[0..4].copy_from_slice(&digest[0..4]);
    seed[12..16].copy_from_slice(&[0, 1, 7, 4]);
    seed[16..20].copy_from_slice(&(stamp as u32).to_be_bytes());

    let key = [0x4A, 0x00, 0x16, head3, 0x47, 0x6C, 0x00, head2];
    let mut sbox = [0u8; 256];
    for i in 0..256 {
        sbox[i] = i as u8;
    }
    let mut j = 0u8;
    for i in 0..256 {
        j = j.wrapping_add(sbox[i]).wrapping_add(key[i & 7]);
        sbox[i] = sbox[j as usize];
    }

    j = 0;
    for offset in 0..20 {
        let i = (offset + 1) & 0xFF;
        j = j.wrapping_add(sbox[i]);
        sbox[i] = sbox[j as usize];
        let idx = sbox[i].wrapping_add(sbox[j as usize]) as usize;
        seed[offset] ^= sbox[idx];
    }

    for i in 0..20 {
        let mixed = seed[i].rotate_left(4) ^ seed[(i + 1) % 20];
        seed[i] = mixed.reverse_bits() ^ 0xEB;
    }

    let mut full = Vec::with_capacity(26);
    full.extend_from_slice(&[0x84, 0x04, head2, head3, 0x00, 0x00]);
    full.extend_from_slice(&seed);
    hex::encode(full)
}

pub fn comment_ladon(aid: &str, timestamp: i64, prefix: &[u8]) -> String {
    let mut concat = Vec::with_capacity(prefix.len() + aid.len());
    concat.extend_from_slice(prefix);
    concat.extend_from_slice(aid.as_bytes());
    let hex_digest = hex::encode(md5_digest(&concat));
    let digest = hex_digest.as_bytes();

    let mut left = u64::from_le_bytes(digest[0..8].try_into().unwrap());
    let mut right = u64::from_le_bytes(digest[8..16].try_into().unwrap());
    let mut queue = VecDeque::from([
        u64::from_le_bytes(digest[16..24].try_into().unwrap()),
        u64::from_le_bytes(digest[24..32].try_into().unwrap()),
    ]);

    let mut keys = Vec::with_capacity(34);
    for i in 0..34u64 {
        keys.push(left);
        let mixed = (right.rotate_right(8).wrapping_add(left)) ^ i;
        queue.push_back(mixed);
        left = mixed ^ left.rotate_left(3);
        right = queue.pop_front().unwrap();
    }

    let plain = format!("{}-1611921764-3019", timestamp);
    let mut data = pad_pkcs7_16(plain.as_bytes());
    for chunk in data.chunks_exact_mut(16) {
        let mut bl = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
        let mut br = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
        for &key in &keys {
            br = key ^ bl.wrapping_add(br.rotate_right(8));
            bl = br ^ bl.rotate_left(3);
        }
        chunk[0..8].copy_from_slice(&bl.to_le_bytes());
        chunk[8..16].copy_from_slice(&br.to_le_bytes());
    }

    let mut out = Vec::with_capacity(prefix.len() + data.len());
    out.extend_from_slice(prefix);
    out.extend_from_slice(&data);
    B64.encode(out)
}

pub fn comment_argus(raw_query: &str, timestamp: i64, nonce: &[u8]) -> String {
    let key = hex::decode(ARGUS_KEY_HEX).expect("valid argus key hex");
    let mut parts: Vec<u8> = Vec::new();
    let varint = |parts: &mut Vec<u8>, field: u64, value: u64| {
        put_uvarint(field * 8, parts);
        put_uvarint(value, parts);
    };
    let bytes_field = |parts: &mut Vec<u8>, field: u64, value: &[u8]| {
        put_uvarint(field * 8 + 2, parts);
        put_uvarint(value.len() as u64, parts);
        parts.extend_from_slice(value);
    };

    varint(&mut parts, 1, (0x2020_0929u64) * 2);
    varint(&mut parts, 2, 2);
    varint(&mut parts, 3, u32::from_le_bytes(nonce[6..10].try_into().unwrap()) as u64);
    bytes_field(&mut parts, 4, b"3019");
    bytes_field(&mut parts, 6, b"1611921764");
    bytes_field(&mut parts, 7, b"6.8.1.32");
    bytes_field(&mut parts, 8, b"v04.07.01-ml-android");
    varint(&mut parts, 9, 135_135_744);
    bytes_field(&mut parts, 10, &[0u8; 8]);
    varint(&mut parts, 12, (timestamp as u64).wrapping_mul(2));

    let body_hash = sm3_digest(&[0u8; 16]);
    let query_hash = sm3_digest(raw_query.as_bytes());
    bytes_field(&mut parts, 13, &body_hash[0..6]);
    bytes_field(&mut parts, 14, &query_hash[0..6]);

    let mut nested = vec![0x08u8, (2 + (nonce[10] % 49) * 2)];
    for field in [2u64, 3, 4] {
        put_uvarint(field * 8, &mut nested);
        put_uvarint(1_388_734, &mut nested);
    }
    bytes_field(&mut parts, 15, &nested);
    bytes_field(&mut parts, 20, b"none");
    varint(&mut parts, 21, 738);

    let mut data = pad_pkcs7_16(&parts);

    let mut sm3_in = Vec::with_capacity(key.len() * 2 + 4);
    sm3_in.extend_from_slice(&key);
    sm3_in.extend_from_slice(&[0x3C, 0xCC, 0x56, 0x7B]);
    sm3_in.extend_from_slice(&key);
    let derived = sm3_digest(&sm3_in);

    let mut rounds = [0u64; 72];
    for i in 0..4 {
        rounds[i] = u64::from_le_bytes(derived[i * 8..i * 8 + 8].try_into().unwrap());
    }
    for i in 4..72 {
        let mut mixed = rounds[i - 1].rotate_right(3) ^ rounds[i - 3];
        mixed ^= mixed.rotate_right(1);
        rounds[i] = (!rounds[i - 4])
            ^ mixed
            ^ ((0x3DC9_4C3A_046D_678Bu64 >> ((i - 4) % 62)) & 1)
            ^ 3;
    }

    for chunk in data.chunks_exact_mut(16) {
        let mut left = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
        let mut right = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
        for &round in &rounds {
            let next = left ^ (right.rotate_left(1) & right.rotate_left(8)) ^ right.rotate_left(2) ^ round;
            left = right;
            right = next;
        }
        chunk[0..8].copy_from_slice(&left.to_le_bytes());
        chunk[8..16].copy_from_slice(&right.to_le_bytes());
    }

    let xor = [0xD0u8, 0x4F, 0xFD, 0xFF, 0xD0, 0x4F, 0xFD, 0xFF];
    for (i, b) in data.iter_mut().enumerate() {
        *b ^= xor[i % 8];
    }
    let mut reversed = Vec::with_capacity(xor.len() + data.len());
    reversed.extend_from_slice(&xor);
    reversed.extend_from_slice(&data);
    reversed.reverse();

    let mut raw_container = Vec::with_capacity(11 + reversed.len());
    raw_container.extend_from_slice(&[0xA6, 0xE7, 0x83, 0xEE, 0x70, 0x01, 0x10, 0x09, 0x18]);
    raw_container.extend_from_slice(&reversed);
    raw_container.extend_from_slice(&[0x56, 0x7B]);
    let mut container = pad_pkcs7_16(&raw_container);

    let aes_key = md5_digest(&key[0..16]);
    let aes_iv = md5_digest(&key[16..]);
    let cipher = Aes128CbcEnc::new(&aes_key.into(), &aes_iv.into());
    let ct_len = container.len();
    let encrypted = cipher
        .encrypt_padded_mut::<NoPadding>(&mut container, ct_len)
        .expect("container aligned to 16 bytes");

    let mut out = Vec::with_capacity(2 + encrypted.len());
    out.extend_from_slice(&[0x3C, 0xCC]);
    out.extend_from_slice(encrypted);
    B64.encode(out)
}

pub fn sign_comment_headers(raw_query: &str, stamp: i64, nonce: &[u8], aid: &str) -> Vec<(&'static str, String)> {
    vec![
        ("X-Gorgon", comment_x_gorgon(raw_query, stamp, nonce)),
        ("X-Khronos", stamp.to_string()),
        ("X-SS-Req-Ticket", (stamp * 1000).to_string()),
        ("X-SS-STUB", String::new()),
        ("X-Argus", comment_argus(raw_query, stamp, nonce)),
        ("X-Ladon", comment_ladon(aid, stamp, &nonce[2..6])),
    ]
}

fn value_as_text(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(b)) => if *b { "1".into() } else { "0".into() },
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

pub fn normalize_color(value: Option<&Value>) -> String {
    match value {
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                if i < 0 {
                    return "#FFFFFF".into();
                }
                return format!("#{:06X}", (i as u64) & 0xFF_FFFF);
            }
            if let Some(f) = n.as_f64() {
                if f.is_finite() && f >= 0.0 {
                    return format!("#{:06X}", (f as u64) & 0xFF_FFFF);
                }
            }
            "#FFFFFF".into()
        }
        Some(Value::String(s)) => {
            let text = s.trim();
            if text.is_empty() {
                return "#FFFFFF".into();
            }
            if let Some(hex_body) = text.strip_prefix('#') {
                if hex_body.len() == 6 && hex_body.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return format!("#{}", hex_body.to_ascii_uppercase());
                }
                if hex_body.len() == 3 && hex_body.bytes().all(|b| b.is_ascii_hexdigit()) {
                    let expanded: String = hex_body
                        .chars()
                        .flat_map(|c| [c, c])
                        .collect();
                    return format!("#{}", expanded.to_ascii_uppercase());
                }
                return "#FFFFFF".into();
            }
            if let Some(hex_body) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
                if !hex_body.is_empty() && hex_body.bytes().all(|b| b.is_ascii_hexdigit()) {
                    if let Ok(parsed) = u64::from_str_radix(hex_body, 16) {
                        return format!("#{:06X}", parsed & 0xFF_FFFF);
                    }
                }
                return "#FFFFFF".into();
            }
            if text.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(parsed) = text.parse::<u64>() {
                    return format!("#{:06X}", parsed & 0xFF_FFFF);
                }
            }
            "#FFFFFF".into()
        }
        _ => "#FFFFFF".into(),
    }
}

fn normalize_mode(raw: &Value, comment: &Value) -> &'static str {
    for holder in [raw, comment] {
        for key in ["mode", "danmaku_type", "position", "fix_type", "danmaku_position"] {
            let val = holder.get(key);
            if val.is_none() || val == Some(&Value::Null) {
                continue;
            }
            let token = value_as_text(val).trim().to_ascii_lowercase();
            if matches!(token.as_str(), "top" | "2" | "fix_top" | "顶部") {
                return "top";
            }
            if matches!(token.as_str(), "bottom" | "3" | "fix_bottom" | "底部") {
                return "bottom";
            }
        }
    }
    "scroll"
}

fn clean_control(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let code = ch as u32;
        if code < 0x20 || code == 0x7F || ch == '\u{2028}' || ch == '\u{2029}' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out.trim().to_string()
}

fn to_seconds(value: Option<&Value>) -> Option<f64> {
    let num = match value {
        Some(Value::Number(n)) => n.as_f64()?,
        Some(Value::String(s)) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !num.is_finite() {
        return None;
    }
    let sec = num / 1000.0;
    if !(0.0..=MAX_TIME_SECONDS).contains(&sec) {
        return None;
    }
    Some(sec)
}

#[derive(Debug)]
struct ParsedItem {
    text: String,
    time_raw: Option<Value>,
    color: String,
    mode: &'static str,
}

#[derive(Debug)]
struct ParsedPage {
    items: Vec<ParsedItem>,
    next_ms: Option<i64>,
    has_more: Option<bool>,
}

fn parse_i64_flexible(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn parse_page(payload: &Value, vid: &str) -> ParsedPage {
    let empty = ParsedPage {
        items: Vec::new(),
        next_ms: None,
        has_more: None,
    };
    let Some(data) = payload.get("data").and_then(|v| v.as_object()) else {
        return empty;
    };
    let rows = data
        .get("data_list")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);

    let mut next_ms: Option<i64> = None;
    let mut has_more: Option<bool> = None;

    if let Some(extra) = data.get("extra").and_then(|v| v.as_object()) {
        if let Some(parsed) = parse_i64_flexible(extra.get("next_query_danmaku_list_time")) {
            next_ms = Some(parsed);
        }
    }

    if let Some(info) = data.get("common_list_info").and_then(|v| v.as_object()) {
        if let Some(flag) = info.get("has_more") {
            match flag {
                Value::Bool(b) => has_more = Some(*b),
                Value::String(s) => {
                    let low = s.trim().to_ascii_lowercase();
                    has_more = Some(matches!(low.as_str(), "1" | "true" | "yes"));
                }
                other => {
                    let txt = value_as_text(Some(other));
                    if !txt.is_empty() {
                        has_more = Some(!matches!(txt.as_str(), "0" | "false" | "no"));
                    }
                }
            }
        }

        let cursor_val = match info.get("cursor") {
            Some(Value::String(s)) if s.trim().starts_with('{') => {
                serde_json::from_str::<Value>(s).ok()
            }
            Some(v) if v.is_object() => Some(v.clone()),
            _ => None,
        };
        if let Some(cursor) = cursor_val.and_then(|v| v.as_object().cloned()) {
            for key in ["end_offset_time", "next_offset_time", "offset"] {
                if let Some(candidate) = parse_i64_flexible(cursor.get(key)) {
                    if next_ms.map(|cur| candidate > cur).unwrap_or(true) {
                        next_ms = Some(candidate);
                    }
                    break;
                }
            }
        }
    }

    if has_more == Some(false) {
        next_ms = None;
    }

    let mut items = Vec::new();
    for raw in rows {
        let Some(comment) = raw.get("comment") else { continue };
        let common = comment.get("common").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
        let group_id = value_as_text(common.get("group_id"));
        if !group_id.is_empty() && group_id != vid {
            continue;
        }
        if value_as_text(common.get("status")) != "1" {
            continue;
        }

        let content = common.get("content");
        let text = value_as_text(content.and_then(|c| c.get("text")));
        let expand = comment.get("expand").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
        let time_raw = expand
            .get("offset_time")
            .filter(|v| !v.is_null())
            .cloned()
            .or_else(|| comment.get("offset_time").filter(|v| !v.is_null()).cloned());

        let mut color_raw = None;
        for holder in [content, Some(&common), Some(&expand), Some(comment)] {
            let Some(h) = holder.filter(|v| v.is_object()) else { continue };
            for key in ["color", "font_color", "text_color", "col"] {
                if let Some(v) = h.get(key).filter(|v| !v.is_null()) {
                    color_raw = Some(v);
                    break;
                }
            }
            if color_raw.is_some() {
                break;
            }
        }

        items.push(ParsedItem {
            text,
            time_raw,
            color: normalize_color(color_raw),
            mode: normalize_mode(raw, comment),
        });
    }

    if let Some(n) = next_ms {
        if n <= 0 {
            next_ms = None;
        }
    }

    ParsedPage {
        items,
        next_ms,
        has_more,
    }
}

fn finalize(series_id: &str, vid: &str, items: Vec<Value>, truncated: bool, error: &str) -> Value {
    let notice = if !error.is_empty() {
        error.to_string()
    } else if truncated {
        format!("弹幕较多，本次仅载入前 {} 条", items.len())
    } else if items.is_empty() {
        "本集暂无弹幕".to_string()
    } else {
        String::new()
    };
    let total = items.len();
    json!({
        "success": error.is_empty(),
        "source": "official",
        "series_id": series_id,
        "episode_id": vid,
        "items": items,
        "total": total,
        "truncated": truncated,
        "partial": !error.is_empty() && total > 0,
        "error": error,
        "notice": notice,
    })
}

fn present(result: &Value, items: &[Value], limit: usize) -> Value {
    if items.len() <= limit {
        return result.clone();
    }
    let sliced = items[..limit].to_vec();
    let err = result.get("error").and_then(|v| v.as_str()).unwrap_or("");
    let notice = if !err.is_empty() {
        result.get("notice").and_then(|v| v.as_str()).unwrap_or("").to_string()
    } else {
        format!("弹幕较多，本次仅载入前 {} 条", sliced.len())
    };
    let mut out = result.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.insert("items".into(), Value::Array(sliced));
        obj.insert("total".into(), json!(limit));
        obj.insert("truncated".into(), json!(true));
        obj.insert("notice".into(), json!(notice));
    }
    out
}

fn is_numeric_id(s: &str) -> bool {
    (6..=30).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

async fn request_window(
    client: &Client,
    vid: &str,
    book_id: &str,
    start: i64,
    duration: i64,
    device_id: &str,
    install_id: &str,
) -> Result<Value, String> {
    let stamp_ms = chrono::Utc::now().timestamp_millis();
    let stamp = stamp_ms / 1000;
    let mut nonce = [0u8; 11];
    OsRng.fill_bytes(&mut nonce);

    let raw_query = build_query(stamp_ms, device_id, install_id);
    let url = format!("{}/novel/commentapi/comment/list/{}/v1/?{}", BASE_URL, vid, raw_query);

    let body = json!({
        "comment_source": 601,
        "server_channel": 1000,
        "group_id": vid,
        "group_type": 30,
        "comment_type": 20,
        "sort": 1,
        "count": PAGE_COUNT,
        "cursor": "",
        "aid": 8662,
        "compliance_status": 0,
        "business_param": {
            "book_id": book_id,
            "start_offset_time": start,
            "playlet_item_duration": duration,
            "need_danmaku_guide_type": [1, 3, 4, 2],
        }
    });

    let mut req = client
        .post(&url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json")
        .header("X-XS-From-Web", "0")
        .header("Sdk-Version", "2")
        .header("Content-Type", "application/json; charset=utf-8")
        .header("Comment-Source", "601")
        .header("Server-Channel", "1000")
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS));

    for (k, v) in sign_comment_headers(&raw_query, stamp, &nonce, "8662") {
        req = req.header(k, v);
    }

    let resp = req
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "弹幕接口响应超时（已用官方签名请求），可稍后再试".to_string()
            } else {
                "弹幕接口暂不可用（已尝试官方签名请求），请稍后重试".to_string()
            }
        })?;

    let status = resp.status();
    if !status.is_success() {
        return Err(format!(
            "弹幕接口不可用（HTTP {}），已尝试官方签名请求；可改用「本集评论」",
            status.as_u16()
        ));
    }

    let payload: Value = resp
        .json()
        .await
        .map_err(|_| "弹幕接口返回了非 JSON 内容".to_string())?;
    let code_ok = match payload.get("code") {
        Some(Value::Number(n)) => n.as_i64() == Some(0),
        Some(Value::String(s)) => s == "0",
        _ => false,
    };
    if !code_ok || payload.pointer("/data/data_list").and_then(|v| v.as_array()).is_none() {
        return Err("弹幕接口响应无效".to_string());
    }
    Ok(payload)
}

pub async fn fetch_danmaku(
    client: &Client,
    store: &SqliteStore,
    series_id: &str,
    vid: &str,
    limit: usize,
    fresh: bool,
) -> Value {
    let sid = series_id.trim();
    let epid = vid.trim();
    if !is_numeric_id(sid) || !is_numeric_id(epid) {
        return finalize(sid, epid, Vec::new(), false, "仅红果来源的剧集支持弹幕");
    }
    let lim = limit.clamp(1, MAX_ITEMS);
    let cache_key = format!("{}:{}", sid, epid);

    if !fresh {
        if let Ok(guard) = DANMAKU_CACHE.lock() {
            if let Some(map) = guard.as_ref() {
                if let Some(hit) = map.get(&cache_key) {
                    if hit.expires > Instant::now() {
                        return present(&hit.result, &hit.items, lim);
                    }
                }
            }
        }
    }

    let (device_id, install_id) = get_or_create_danmaku_identity(store).await;
    let mut collected: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut start: i64 = 0;
    let mut duration: i64 = EFFECTIVE_DURATION_MS;
    let mut empty_pages = 0usize;
    let mut truncated = false;
    let mut failure = String::new();

    for page in 0..MAX_PAGES {
        if page > 0 {
            tokio::time::sleep(Duration::from_millis(PAGE_GAP_MS)).await;
        }
        let payload = match request_window(client, epid, sid, start, duration, &device_id, &install_id).await {
            Ok(p) => p,
            Err(err_msg) => {
                failure = if collected.is_empty() {
                    err_msg
                } else {
                    "后续弹幕加载中断，已保留已获取的部分".to_string()
                };
                break;
            }
        };

        let parsed = parse_page(&payload, epid);
        if parsed.items.is_empty() {
            empty_pages += 1;
        } else {
            empty_pages = 0;
        }

        for item in parsed.items {
            let Some(seconds) = to_seconds(item.time_raw.as_ref()) else { continue };
            let text = clean_control(&item.text);
            if text.is_empty() || text.chars().count() > MAX_TEXT_LEN {
                continue;
            }
            let dedup_key = format!("{:.3}|{}", seconds, text);
            if !seen.insert(dedup_key) {
                continue;
            }
            collected.push(json!({
                "time": seconds,
                "text": text,
                "color": item.color,
                "mode": item.mode,
            }));
            if collected.len() >= MAX_ITEMS {
                break;
            }
        }

        if collected.len() >= MAX_ITEMS {
            truncated = true;
            break;
        }
        let Some(next_ms) = parsed.next_ms else {
            if parsed.has_more == Some(true) {
                truncated = true;
                if collected.is_empty() {
                    failure = "弹幕接口未返回有效分页，请稍后重试".to_string();
                }
            }
            break;
        };
        if next_ms <= start
            || (next_ms as f64) > MAX_TIME_SECONDS * 1000.0
            || empty_pages >= MAX_EMPTY_PAGES
            || page == MAX_PAGES - 1
        {
            truncated = true;
            if collected.is_empty() {
                failure = "弹幕接口未返回有效分页，请稍后重试".to_string();
            }
            break;
        }
        start = next_ms;
        duration = (duration.max(start + EFFECTIVE_DURATION_MS)).min(MAX_DURATION_MS);
    }

    collected.sort_by(|a, b| {
        let ta = a.get("time").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let tb = b.get("time").and_then(|v| v.as_f64()).unwrap_or(0.0);
        ta.partial_cmp(&tb).unwrap_or(std::cmp::Ordering::Equal)
    });

    let result = finalize(sid, epid, collected.clone(), truncated, &failure);
    let ttl = if failure.is_empty() { CACHE_TTL_OK } else { CACHE_TTL_FAIL };
    if let Ok(mut guard) = DANMAKU_CACHE.lock() {
        let map = guard.get_or_insert_with(HashMap::new);
        if map.len() >= CACHE_MAX {
            map.clear();
        }
        map.insert(
            cache_key,
            CachedDanmaku {
                expires: Instant::now() + ttl,
                items: collected.clone(),
                result: result.clone(),
            },
        );
    }

    present(&result, &collected, lim)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn danmaku_sign_matches_upstream_golden_vectors() {
        let raw = r#"{
  "vectors": [
    {
      "aid": "8662",
      "device_id": "1000000000000000001",
      "install_id": "1000000000000000002",
      "nonce_hex": "000102030405060708090a",
      "raw_query": "_rticket=1760000000000&ac=wifi&aid=8662&app_name=novelread&channel=update_64&device_brand=Redmi&device_id=1000000000000000001&device_platform=android&device_type=25053RT47C&dpi=520&iid=1000000000000000002&language=zh&manifest_version_code=73532&os=android&os_api=36&os_version=16&resolution=1280%2A2772&ssmix=a&update_version_code=73532&version_code=73532&version_name=7.3.5.32",
      "stamp": 1760000000,
      "stamp_ms": 1760000000000,
      "x_argus": "PMxPj+JImxTKEfQuAsVmWpqWTSj7R16GjxCNw6yFwXz58GKP+HSxYu5VuI1vP9kqov5qlIXLiIdt0Xi6gzYWYn42PIWMmB1Eq+g5I5HBY1u/qVspZOiCnF3lb3NwSaf/5AVMwBUiPar9edA1dlgxB1+B7rlORSoCB0f92VPI2IehS/Pk1p5xtQ+NF8D5jYCLhlUKpHn0piEVcsuYT+1XAR0l",
      "x_gorgon": "840420e10000ee52c7fcfe74163888622f1454edf8e8dae53a05",
      "x_khronos": "1760000000",
      "x_ladon": "AgMEBS29hQm9XaB7/y1OxfhGK1qUXoV+4yYWolKDMC0DpDXW",
      "x_ss_req_ticket": "1760000000000",
      "x_ss_stub": ""
    },
    {
      "aid": "8662",
      "device_id": "1000000000000000001",
      "install_id": "1000000000000000002",
      "nonce_hex": "ffffffffffffffffffffff",
      "raw_query": "_rticket=1760000001000&ac=wifi&aid=8662&app_name=novelread&channel=update_64&device_brand=Redmi&device_id=1000000000000000001&device_platform=android&device_type=25053RT47C&dpi=520&iid=1000000000000000002&language=zh&manifest_version_code=73532&os=android&os_api=36&os_version=16&resolution=1280%2A2772&ssmix=a&update_version_code=73532&version_code=73532&version_name=7.3.5.32",
      "stamp": 1760000001,
      "stamp_ms": 1760000001000,
      "x_argus": "PMxhgUKIXtho/6stSub0VASKJDoVY13IeJ5USEZ0fLHWQSNV6jZGdLK8DH8WjJFlgvQacqtv8U+BeivejDi50SA0Uu9ykghibgDv4dcAX63bc650wB5axKQzru8DuMpoP+vgjpGuQSfvk99/zSyJWtJPIvBq2d1rQ4bZNLmpiGgOkSIMCZJgAGS8I/KGEdD/CDE1r0HjhZLiAgORHb6easrYz469gXepb3mwKYnlu5Xwkw==",
      "x_gorgon": "840480ef000032234e1a1d9a0de59c853b6eb322783462ae234a",
      "x_khronos": "1760000001",
      "x_ladon": "/////7G1jZs98FBscf/otWzYeEcnbYtXWmaqLP6kwG9zrBOb",
      "x_ss_req_ticket": "1760000001000",
      "x_ss_stub": ""
    },
    {
      "aid": "8662",
      "device_id": "1000000000000000001",
      "install_id": "1000000000000000002",
      "nonce_hex": "deadbeefcafebabe001122",
      "raw_query": "_rticket=1234567890123&ac=wifi&aid=8662&app_name=novelread&channel=update_64&device_brand=Redmi&device_id=1000000000000000001&device_platform=android&device_type=25053RT47C&dpi=520&iid=1000000000000000002&language=zh&manifest_version_code=73532&os=android&os_api=36&os_version=16&resolution=1280%2A2772&ssmix=a&update_version_code=73532&version_code=73532&version_name=7.3.5.32",
      "stamp": 1234567890,
      "stamp_ms": 1234567890123,
      "x_argus": "PMxhgUKIXtho/6stSub0VASKJDoVY13IeJ5USEZ0fLHWQWONMmiFfar3LbXzkvVTXoNAJEkEbNwQDtREHnW9lbGMIAv2bnNbcTHnNUHIAsvTWaR5BJbmcKcRWcAg55xvS13Son3BpTIC65Me/gxaAhZ9LEkXV6kSdh3tgmsDFg98RZ8jSITQFqO1h2wCQi0k8mZ0OCLY1ws0cOy0/CVQXJG6Ku6ZNq4wWfZwEpqJ9+KMRQ==",
      "x_gorgon": "8404c0ed00006cb6a15163c4f9cae2c95e37a99fa63b92d530f6",
      "x_khronos": "1234567890",
      "x_ladon": "vu/K/pCLBNYcyp3ids3I6SkopCRHtQHeOEcUJvZBJJvXOMF3",
      "x_ss_req_ticket": "1234567890000",
      "x_ss_stub": ""
    }
  ]
}"#;
        let doc: Value = serde_json::from_str(raw).unwrap();
        let vectors = doc.get("vectors").and_then(|v| v.as_array()).unwrap();
        assert_eq!(vectors.len(), 3);

        for vec in vectors {
            let aid = vec.get("aid").and_then(|v| v.as_str()).unwrap();
            let device_id = vec.get("device_id").and_then(|v| v.as_str()).unwrap();
            let install_id = vec.get("install_id").and_then(|v| v.as_str()).unwrap();
            let stamp_ms = vec.get("stamp_ms").and_then(|v| v.as_i64()).unwrap();
            let stamp = vec.get("stamp").and_then(|v| v.as_i64()).unwrap();
            let nonce = hex::decode(vec.get("nonce_hex").and_then(|v| v.as_str()).unwrap()).unwrap();

            let q = build_query(stamp_ms, device_id, install_id);
            assert_eq!(q, vec.get("raw_query").and_then(|v| v.as_str()).unwrap());

            let headers: HashMap<&str, String> = sign_comment_headers(&q, stamp, &nonce, aid)
                .into_iter()
                .collect();
            assert_eq!(headers["X-Gorgon"], vec["x_gorgon"].as_str().unwrap());
            assert_eq!(headers["X-Ladon"], vec["x_ladon"].as_str().unwrap());
            assert_eq!(headers["X-Argus"], vec["x_argus"].as_str().unwrap());
            assert_eq!(headers["X-Khronos"], vec["x_khronos"].as_str().unwrap());
            assert_eq!(headers["X-SS-Req-Ticket"], vec["x_ss_req_ticket"].as_str().unwrap());
        }
    }

    #[test]
    fn normalize_color_and_parse_page_work_correctly() {
        assert_eq!(normalize_color(Some(&json!("#abc"))), "#AABBCC");
        assert_eq!(normalize_color(Some(&json!("0x00ff00"))), "#00FF00");
        assert_eq!(normalize_color(Some(&json!(16711680))), "#FF0000");
        assert_eq!(normalize_color(None), "#FFFFFF");

        let payload = json!({
            "code": 0,
            "data": {
                "data_list": [
                    {
                        "comment": {
                            "common": { "group_id": "111", "status": 1, "content": { "text": "前排打卡" } },
                            "expand": { "offset_time": 4200, "color": "#ff8800" },
                            "mode": "top"
                        }
                    },
                    {
                        "comment": {
                            "common": { "group_id": "111", "status": 2, "content": { "text": "应被过滤" } },
                            "expand": { "offset_time": 5000 }
                        }
                    }
                ],
                "common_list_info": {
                    "has_more": true,
                    "cursor": "{\"end_offset_time\": 12000}"
                }
            }
        });
        let page = parse_page(&payload, "111");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].text, "前排打卡");
        assert_eq!(page.items[0].color, "#FF8800");
        assert_eq!(page.items[0].mode, "top");
        assert_eq!(page.next_ms, Some(12000));
        assert_eq!(page.has_more, Some(true));
    }
}
