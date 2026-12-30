use std::collections::BTreeMap;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use crate::storage::sqlite::SqliteStore;

pub const DEFAULT_PACK_URLS: &[&str] = &[
    "https://raw.githubusercontent.com/jackotom/hongguo-drama/main/source-packs/hongguo-playback.pack.json",
    "https://cdn.jsdelivr.net/gh/jackotom/hongguo-drama@main/source-packs/hongguo-playback.pack.json",
    "https://fastly.jsdelivr.net/gh/jackotom/hongguo-drama@main/source-packs/hongguo-playback.pack.json",
];

pub const EMBEDDED_PACK_JSON: &str = include_str!("../../../source-packs/hongguo-playback.pack.json");

// 对应官方 source-pack.js 的两枚 Ed25519 SPKI 公钥（DER 最后 32 字节为原始公钥）
const KEY_PRIMARY_SPKI_B64: &str = "MCowBQYDK2VwAyEAjuRI96E/T54X9FP806UEfoS1cwnWPsvPAnePBFSWA6M=";
const KEY_STANDBY_SPKI_B64: &str = "MCowBQYDK2VwAyEA+WpDTdstYLrCl9EdDwtSV1PrwojElbPnOZk1LoXwnEU=";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackEnvelope {
    pub format: u32,
    pub id: Option<String>,
    #[serde(rename = "keyId")]
    pub key_id: String,
    pub payload: String,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutePolicy {
    pub id: String,
    pub enabled: Option<bool>,
    pub order: Option<i64>,
    pub auth: Option<String>,
    pub url: Option<String>,
    pub field21: Option<u16>,
    pub headers: Option<BTreeMap<String, String>>,
    pub body: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyInner {
    pub routes: Option<Vec<RoutePolicy>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackPayload {
    pub format: u32,
    pub id: String,
    #[serde(rename = "keyId")]
    pub key_id: String,
    pub revision: i64,
    #[serde(rename = "issuedAt")]
    pub issued_at: String,
    #[serde(rename = "expiresAt")]
    pub expires_at: Option<String>,
    pub policy: Option<PolicyInner>,
}

fn verifying_key_for(key_id: &str) -> Option<VerifyingKey> {
    let b64 = match key_id {
        "primary-2026-11" => KEY_PRIMARY_SPKI_B64,
        "standby-2026-11" => KEY_STANDBY_SPKI_B64,
        _ => return None,
    };
    let der = B64.decode(b64).ok()?;
    if der.len() < 32 {
        return None;
    }
    let raw: [u8; 32] = der[der.len() - 32..].try_into().ok()?;
    VerifyingKey::from_bytes(&raw).ok()
}

pub fn canonicalize_json(value: &Value) -> String {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            serde_json::to_string(value).unwrap_or_else(|_| "null".into())
        }
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(canonicalize_json).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{}:{}", serde_json::to_string(k).unwrap(), canonicalize_json(&map[k])))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

pub fn verify_and_parse_envelope(envelope_str: &str) -> anyhow::Result<(PackEnvelope, PackPayload)> {
    let envelope: PackEnvelope = serde_json::from_str(envelope_str)?;
    if envelope.format != 2 {
        anyhow::bail!("取源更新包格式无效");
    }
    let vk = verifying_key_for(&envelope.key_id)
        .ok_or_else(|| anyhow::anyhow!("取源更新包使用了未知签名密钥"))?;
    let raw = B64.decode(&envelope.payload)?;
    if raw.is_empty() || raw.len() > 256 * 1024 {
        anyhow::bail!("取源更新包大小无效");
    }
    let sig_bytes = B64.decode(&envelope.signature)?;
    let sig = Signature::from_slice(&sig_bytes).map_err(|_| anyhow::anyhow!("取源更新包签名格式无效"))?;
    vk.verify(&raw, &sig).map_err(|_| anyhow::anyhow!("取源更新包签名校验失败"))?;

    let raw_str = std::str::from_utf8(&raw)?;
    let json_val: Value = serde_json::from_str(raw_str)?;
    if canonicalize_json(&json_val) != raw_str {
        anyhow::bail!("取源更新包不是规范 JSON");
    }
    let payload: PackPayload = serde_json::from_value(json_val)?;
    if payload.format != 2 || payload.id != "hongguo-playback" || payload.key_id != envelope.key_id || payload.revision < 1 {
        anyhow::bail!("取源更新包内容校验失败");
    }
    if let Some(exp) = &payload.expires_at {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(exp) {
            if dt.timestamp_millis() <= chrono::Utc::now().timestamp_millis() {
                anyhow::bail!("取源更新包已过期");
            }
        }
    }
    Ok((envelope, payload))
}

pub fn active_pack_payload(store: &SqliteStore) -> (PackPayload, String, bool, i64) {
    let record = store.get_kv("source_pack").unwrap_or_else(|| json!({}));
    let enabled = record.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
    let last_check = record.get("lastCheckAt").and_then(|v| v.as_i64()).unwrap_or(0);
    if enabled {
        if let Some(env_val) = record.get("currentEnvelope") {
            if let Ok(env_str) = serde_json::to_string(env_val) {
                if let Ok((_, payload)) = verify_and_parse_envelope(&env_str) {
                    let src = record.get("source").and_then(|v| v.as_str()).unwrap_or("remote").to_string();
                    return (payload, src, enabled, last_check);
                }
            }
        }
    }
    let (_, embedded) = verify_and_parse_envelope(EMBEDDED_PACK_JSON).expect("embedded pack must be valid");
    (embedded, "embedded".to_string(), enabled, last_check)
}

pub fn get_status(store: &SqliteStore) -> Value {
    let record = store.get_kv("source_pack").unwrap_or_else(|| json!({}));
    let (payload, source, enabled, last_check) = active_pack_payload(store);
    let can_rollback = record.get("previousEnvelope").map(|v| !v.is_null()).unwrap_or(false);
    let err = record.get("error").and_then(|v| v.as_str()).unwrap_or("");
    json!({
        "success": true,
        "enabled": enabled,
        "revision": payload.revision,
        "issuedAt": payload.issued_at,
        "source": source,
        "keyId": payload.key_id,
        "lastCheckAt": last_check,
        "canRollback": can_rollback,
        "suppressedRevision": 0,
        "error": err,
    })
}

pub async fn check_remote_pack(client: &reqwest::Client, store: &SqliteStore) -> Value {
    let now = chrono::Utc::now().timestamp_millis();
    let mut record = store.get_kv("source_pack").and_then(|v| v.as_object().cloned()).unwrap_or_default();
    record.insert("lastCheckAt".into(), json!(now));
    let (current, _, _, _) = active_pack_payload(store);

    let mut fetched: Option<(PackEnvelope, PackPayload, String)> = None;
    let mut last_err = String::new();
    for url in DEFAULT_PACK_URLS {
        match client.get(*url).send().await {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(txt) = resp.text().await {
                    match verify_and_parse_envelope(&txt) {
                        Ok((env, pay)) => {
                            fetched = Some((env, pay, (*url).to_string()));
                            break;
                        }
                        Err(e) => last_err = e.to_string(),
                    }
                }
            }
            Ok(resp) => last_err = format!("HTTP {}", resp.status()),
            Err(e) => last_err = e.to_string(),
        }
    }

    if let Some((env, pay, src)) = fetched {
        if pay.revision > current.revision {
            if let Some(prev) = record.get("currentEnvelope").cloned() {
                record.insert("previousEnvelope".into(), prev);
            } else if let Ok((emb_env, _)) = verify_and_parse_envelope(EMBEDDED_PACK_JSON) {
                record.insert("previousEnvelope".into(), serde_json::to_value(emb_env).unwrap_or(Value::Null));
            }
            record.insert("currentEnvelope".into(), serde_json::to_value(env).unwrap_or(Value::Null));
            record.insert("source".into(), json!(src));
        }
        record.insert("error".into(), json!(""));
        let _ = store.set_kv("source_pack", &Value::Object(record));
        get_status(store)
    } else {
        record.insert("error".into(), json!(last_err));
        let _ = store.set_kv("source_pack", &Value::Object(record));
        let mut st = get_status(store);
        if let Some(obj) = st.as_object_mut() {
            obj.insert("error".into(), json!(last_err));
        }
        st
    }
}

pub fn set_enabled(store: &SqliteStore, enabled: bool) -> Value {
    let mut record = store.get_kv("source_pack").and_then(|v| v.as_object().cloned()).unwrap_or_default();
    record.insert("enabled".into(), json!(enabled));
    let _ = store.set_kv("source_pack", &Value::Object(record));
    get_status(store)
}

pub fn rollback(store: &SqliteStore) -> Value {
    let mut record = store.get_kv("source_pack").and_then(|v| v.as_object().cloned()).unwrap_or_default();
    if let Some(prev) = record.remove("previousEnvelope") {
        if prev.is_null() {
            record.remove("currentEnvelope");
            record.insert("source".into(), json!("embedded"));
        } else {
            record.insert("currentEnvelope".into(), prev);
            record.insert("source".into(), json!("rollback"));
        }
    } else {
        record.remove("currentEnvelope");
        record.insert("source".into(), json!("embedded"));
    }
    record.insert("error".into(), json!(""));
    let _ = store.set_kv("source_pack", &Value::Object(record));
    get_status(store)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_pack_ed25519_signature_valid() {
        let (env, payload) = verify_and_parse_envelope(EMBEDDED_PACK_JSON).expect("embedded pack must verify");
        assert_eq!(env.format, 2);
        assert_eq!(payload.id, "hongguo-playback");
        assert!(payload.revision >= 1);
    }
}
