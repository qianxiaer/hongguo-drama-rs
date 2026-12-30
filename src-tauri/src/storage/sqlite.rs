use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const DB_FILENAME: &str = "hongguo.db";

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS kv (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS progress (
  series_id TEXT PRIMARY KEY,
  vid TEXT DEFAULT '',
  vid_index INTEGER DEFAULT 0,
  position REAL DEFAULT 0,
  duration REAL DEFAULT 0,
  updated_at INTEGER NOT NULL,
  synced INTEGER DEFAULT 0,
  payload TEXT DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS downloads (
  id TEXT PRIMARY KEY,
  series_id TEXT DEFAULT '',
  vid TEXT DEFAULT '',
  vid_index INTEGER DEFAULT 0,
  status TEXT DEFAULT '',
  save_path TEXT DEFAULT '',
  has_danmaku INTEGER DEFAULT 0,
  has_comments INTEGER DEFAULT 0,
  updated_at INTEGER NOT NULL,
  payload TEXT DEFAULT '{}'
);

CREATE INDEX IF NOT EXISTS idx_downloads_series ON downloads(series_id, vid_index);
CREATE INDEX IF NOT EXISTS idx_progress_updated ON progress(updated_at DESC);
"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqliteHealth {
    pub path: String,
    pub healthy: bool,
    pub repaired: bool,
    pub backup_path: String,
    pub message: String,
}

#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
    pub health: SqliteHealth,
    pub app_data_dir: PathBuf,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn sync_alias_str(
    obj: &mut serde_json::Map<String, Value>,
    saved: &serde_json::Map<String, Value>,
    a: &str,
    b: &str,
) {
    match (saved.get(a), saved.get(b)) {
        (Some(v), None) => {
            obj.insert(b.to_string(), v.clone());
        }
        (None, Some(v)) => {
            obj.insert(a.to_string(), v.clone());
        }
        _ => {}
    }
}

fn sync_alias_val(
    obj: &mut serde_json::Map<String, Value>,
    saved: &serde_json::Map<String, Value>,
    a: &str,
    b: &str,
) {
    sync_alias_str(obj, saved, a, b);
}

fn open_and_verify(db_path: &Path) -> anyhow::Result<Connection> {
    let conn = Connection::open(db_path)?;
    let check: String = conn.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))?;
    if !check.eq_ignore_ascii_case("ok") {
        anyhow::bail!("SQLite integrity_check failed: {}", check);
    }
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;",
    )?;
    conn.execute_batch(SCHEMA_SQL)?;
    Ok(conn)
}

impl SqliteStore {
    pub fn open(app_data_dir: &Path) -> anyhow::Result<Self> {
        fs::create_dir_all(app_data_dir)?;
        let db_path = app_data_dir.join(DB_FILENAME);
        match open_and_verify(&db_path) {
            Ok(conn) => Ok(Self {
                conn: Arc::new(Mutex::new(conn)),
                app_data_dir: app_data_dir.to_path_buf(),
                health: SqliteHealth {
                    path: db_path.to_string_lossy().into_owned(),
                    healthy: true,
                    repaired: false,
                    backup_path: String::new(),
                    message: String::new(),
                },
            }),
            Err(err) => {
                let backup_path = app_data_dir.join(format!("{}.corrupt-{}.bak", DB_FILENAME, now_ms()));
                if db_path.exists() {
                    let _ = fs::rename(&db_path, &backup_path);
                }
                for suffix in ["-wal", "-shm"] {
                    let aux = PathBuf::from(format!("{}{}", db_path.display(), suffix));
                    if aux.exists() {
                        let _ = fs::remove_file(&aux);
                    }
                }
                let conn = open_and_verify(&db_path)?;
                Ok(Self {
                    conn: Arc::new(Mutex::new(conn)),
                    app_data_dir: app_data_dir.to_path_buf(),
                    health: SqliteHealth {
                        path: db_path.to_string_lossy().into_owned(),
                        healthy: false,
                        repaired: true,
                        backup_path: backup_path.to_string_lossy().into_owned(),
                        message: err.to_string(),
                    },
                })
            }
        }
    }

    pub fn get_kv(&self, key: &str) -> Option<Value> {
        let conn = self.conn.lock();
        let raw: Option<String> = conn
            .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |r| r.get(0))
            .optional()
            .ok()
            .flatten();
        raw.and_then(|s| serde_json::from_str(&s).ok())
    }

    pub fn set_kv(&self, key: &str, value: &Value) -> anyhow::Result<()> {
        let json_str = serde_json::to_string(value)?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![key, json_str, now_ms()],
        )?;
        Ok(())
    }

    pub fn default_download_dir(&self) -> String {
        directories::UserDirs::new()
            .and_then(|u| u.download_dir().map(|d| d.join("HongguoDrama")))
            .unwrap_or_else(|| self.app_data_dir.join("downloads"))
            .to_string_lossy()
            .into_owned()
    }

    pub fn get_settings(&self) -> Value {
        let default_dir = self.default_download_dir();
        let mut base = json!({
            "root": default_dir,
            "download_dir": default_dir,
            "quality": "auto",
            "download_quality": "auto",
            "online_quality": "auto",
            "download_codec": "h264",
            "download_encoder": "auto",
            "download_allow_lower_quality": true,
            "fast_conversion": false,
            "max_concurrent": 3,
            "concurrency": 3,
            "max_concurrent_transcode": 1,
            "app_update_concurrency": 4,
            "name_format": "剧名 集数",
            "filename_format": "剧名 集数",
            "auto_merge": false,
            "auto_update": true,
            "app_updates_enabled": true,
            "cleanup_watched": false,
            "auto_delete_watched": false,
            "cache_next_episode": true,
            "compat_mode": true,
            "background_compat_transcode": false,
            "lights_off_mode": false,
            "pure_watch_mode": false,
            "picture_in_picture_mode": "custom",
            "tray_enabled": false,
            "auto_next_season": true,
            "watch_updates_enabled": true,
            "watch_sequels_enabled": true,
            "watch_notifications_enabled": false,
            "search_app_enabled": true,
            "show_danmaku_controls": true,
            "ui_zoom": 1.0,
            "proxy_enabled": false,
            "proxy_mode": "system",
            "proxy_host": "",
            "proxy_port": 7890,
            "proxy_username": "",
            "proxy_password_set": false,
            "ffmpeg_path": "",
            "source_order": ["app_race", "app", "web"],
            "disabled_sources": [],
            "builtin_sources": { "hongguo": true, "xifan": true, "hema": true },
            "taste_prefer_tags": [],
            "taste_preferred_tags": [],
            "taste_block_tags": [],
            "taste_disliked_tags": [],
            "disliked_series_ids": [],
            "boss_key": "",
            "boss_key_enabled": false,
            "mouse_passthrough_key": "CommandOrControl+Shift+T",
            "stealth_wake_region": { "corner": "bottom-right", "width": 120, "height": 120 }
        });
        if let Some(Value::Object(saved)) = self.get_kv("settings") {
            if let Some(obj) = base.as_object_mut() {
                for (k, v) in &saved {
                    if k == "proxy_password" {
                        continue;
                    }
                    obj.insert(k.clone(), v.clone());
                }
                // 双向别名同步（优先最新传入或已有非空字段）
                sync_alias_str(obj, &saved, "root", "download_dir");
                sync_alias_str(obj, &saved, "name_format", "filename_format");
                sync_alias_val(obj, &saved, "max_concurrent", "concurrency");
                sync_alias_val(obj, &saved, "app_updates_enabled", "auto_update");
                sync_alias_val(obj, &saved, "taste_prefer_tags", "taste_preferred_tags");
                sync_alias_val(obj, &saved, "taste_block_tags", "taste_disliked_tags");

                let has_pw = obj
                    .get("proxy_password_enc")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.is_empty())
                    .unwrap_or(false);
                obj.insert("proxy_password_set".to_string(), Value::Bool(has_pw));
                obj.remove("proxy_password_enc");
            }
        }
        base
    }

    pub fn save_settings(&self, patch: &Value) -> anyhow::Result<Value> {
        let mut current = self.get_kv("settings").and_then(|v| v.as_object().cloned()).unwrap_or_default();
        if let Some(obj) = patch.as_object() {
            for (k, v) in obj {
                if k == "proxy_password" {
                    if let Some(pw) = v.as_str() {
                        if !pw.is_empty() {
                            let enc = crate::win_platform::dpapi_encrypt(pw);
                            current.insert("proxy_password_enc".to_string(), Value::String(enc));
                        }
                    }
                } else if k == "clear_proxy_password" && v.as_bool() == Some(true) {
                    current.remove("proxy_password_enc");
                } else if k != "proxy_password_set" {
                    current.insert(k.clone(), v.clone());
                }
            }
            for (a, b) in [
                ("root", "download_dir"),
                ("name_format", "filename_format"),
                ("max_concurrent", "concurrency"),
                ("app_updates_enabled", "auto_update"),
                ("taste_prefer_tags", "taste_preferred_tags"),
                ("taste_block_tags", "taste_disliked_tags"),
            ] {
                if let Some(val) = obj.get(a) {
                    current.insert(b.to_string(), val.clone());
                } else if let Some(val) = obj.get(b) {
                    current.insert(a.to_string(), val.clone());
                }
            }
        }
        self.set_kv("settings", &Value::Object(current))?;
        Ok(self.get_settings())
    }

    pub fn get_proxy_password(&self) -> String {
        self.get_kv("settings")
            .and_then(|v| v.get("proxy_password_enc").and_then(|x| x.as_str()).map(|s| s.to_string()))
            .map(|raw| crate::win_platform::dpapi_decrypt(&raw))
            .unwrap_or_default()
    }

    pub fn save_progress_with_ts(
        &self,
        series_id: &str,
        vid: &str,
        vid_index: i64,
        position: f64,
        duration: f64,
        updated_at: i64,
        payload: &Value,
    ) -> anyhow::Result<()> {
        let payload_str = serde_json::to_string(payload)?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO progress(series_id, vid, vid_index, position, duration, updated_at, synced, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)
             ON CONFLICT(series_id) DO UPDATE SET
               vid = excluded.vid,
               vid_index = excluded.vid_index,
               position = excluded.position,
               duration = excluded.duration,
               updated_at = excluded.updated_at,
               payload = excluded.payload",
            params![series_id, vid, vid_index, position, duration, updated_at, payload_str],
        )?;
        Ok(())
    }

    pub fn save_progress(
        &self,
        series_id: &str,
        vid: &str,
        vid_index: i64,
        position: f64,
        duration: f64,
        payload: &Value,
    ) -> anyhow::Result<()> {
        self.save_progress_with_ts(series_id, vid, vid_index, position, duration, now_ms(), payload)
    }

    pub fn get_progress(&self, series_id: &str) -> Option<Value> {
        let conn = self.conn.lock();
        let row: Option<(String, i64, f64, f64, i64, String)> = conn
            .query_row(
                "SELECT vid, vid_index, position, duration, updated_at, payload FROM progress WHERE series_id = ?1",
                params![series_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()
            .ok()
            .flatten();
        row.map(|(vid, vid_index, position, duration, updated_at, payload_str)| {
            let mut obj = serde_json::from_str::<Value>(&payload_str)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            obj.insert("series_id".into(), json!(series_id));
            obj.insert("vid".into(), json!(vid));
            obj.insert("vid_index".into(), json!(vid_index));
            obj.insert("position".into(), json!(position));
            obj.insert("currentTime".into(), json!(position));
            obj.insert("duration".into(), json!(duration));
            obj.insert("updated_at".into(), json!(updated_at));
            obj.insert("updatedAt".into(), json!(updated_at));
            Value::Object(obj)
        })
    }

    pub fn list_progress(&self, limit: usize) -> Vec<Value> {
        let conn = self.conn.lock();
        let Ok(mut stmt) = conn.prepare(
            "SELECT series_id, vid, vid_index, position, duration, updated_at, payload FROM progress ORDER BY updated_at DESC LIMIT ?1",
        ) else {
            return vec![];
        };
        let Ok(rows) = stmt.query_map(params![limit as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, f64>(3)?,
                r.get::<_, f64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, String>(6)?,
            ))
        }) else {
            return vec![];
        };
        rows.flatten()
            .map(|(series_id, vid, vid_index, position, duration, updated_at, payload_str)| {
                let mut obj = serde_json::from_str::<Value>(&payload_str)
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                obj.insert("series_id".into(), json!(series_id));
                obj.insert("vid".into(), json!(vid));
                obj.insert("vid_index".into(), json!(vid_index));
                obj.insert("position".into(), json!(position));
                obj.insert("currentTime".into(), json!(position));
                obj.insert("duration".into(), json!(duration));
                obj.insert("updated_at".into(), json!(updated_at));
                obj.insert("updatedAt".into(), json!(updated_at));
                Value::Object(obj)
            })
            .collect()
    }

    pub fn remove_progress(&self, series_id: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        conn.execute("DELETE FROM progress WHERE series_id = ?1", params![series_id])?;
        Ok(())
    }

    pub fn upsert_download(&self, task: &Value) -> anyhow::Result<()> {
        let id = task.get("id").and_then(|v| v.as_str()).unwrap_or_default();
        if id.is_empty() {
            return Ok(());
        }
        let series_id = task.get("series_id").and_then(|v| v.as_str()).unwrap_or_default();
        let vid = task.get("vid").and_then(|v| v.as_str()).unwrap_or_default();
        let vid_index = task.get("vid_index").and_then(|v| v.as_i64()).unwrap_or(0);
        let status = task.get("status").and_then(|v| v.as_str()).unwrap_or_default();
        let save_path = task.get("save_path").and_then(|v| v.as_str()).unwrap_or_default();
        let payload_str = serde_json::to_string(task)?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO downloads(id, series_id, vid, vid_index, status, save_path, has_danmaku, has_comments, updated_at, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
               series_id = excluded.series_id,
               vid = excluded.vid,
               vid_index = excluded.vid_index,
               status = excluded.status,
               save_path = excluded.save_path,
               updated_at = excluded.updated_at,
               payload = excluded.payload",
            params![id, series_id, vid, vid_index, status, save_path, now_ms(), payload_str],
        )?;
        Ok(())
    }

    pub fn list_downloads(&self) -> Vec<Value> {
        let conn = self.conn.lock();
        let Ok(mut stmt) = conn.prepare("SELECT payload FROM downloads ORDER BY updated_at DESC") else {
            return vec![];
        };
        let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) else {
            return vec![];
        };
        rows.flatten()
            .filter_map(|s| serde_json::from_str::<Value>(&s).ok())
            .collect()
    }

    pub fn delete_download(&self, id: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        conn.execute("DELETE FROM downloads WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn delete_downloads_by_series(&self, series_id: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        conn.execute("DELETE FROM downloads WHERE series_id = ?1", params![series_id])?;
        Ok(())
    }

    pub fn clear_all_downloads(&self) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        conn.execute("DELETE FROM downloads", [])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_wal_and_corrupt_self_heal() {
        let dir = std::env::temp_dir().join(format!("hg_sql_test_{}", uuid::Uuid::new_v4()));
        let store = SqliteStore::open(&dir).expect("open fresh db");
        assert!(store.health.healthy);
        store.save_progress("123456", "999", 3, 12.5, 60.0, &json!({"series_title": "测试剧"})).unwrap();
        let got = store.get_progress("123456").expect("progress exists");
        assert_eq!(got.get("vid_index").and_then(|v| v.as_i64()), Some(3));
        assert_eq!(got.get("currentTime").and_then(|v| v.as_f64()), Some(12.5));
        let orig_ts = got.get("updatedAt").and_then(|v| v.as_i64()).unwrap_or(0);
        assert!(orig_ts > 0);
        store.save_progress_with_ts("123456", "999", 3, 12.5, 60.0, 1700000000123, &got).unwrap();
        let got2 = store.get_progress("123456").expect("progress exists after ts update");
        assert_eq!(got2.get("updatedAt").and_then(|v| v.as_i64()), Some(1700000000123));
        drop(store);

        // Corrupt db header and verify automatic backup & rebuild
        fs::write(dir.join(DB_FILENAME), b"not-a-valid-sqlite-database").unwrap();
        let healed = SqliteStore::open(&dir).expect("reopen corrupt db");
        assert!(healed.health.repaired);
        assert!(!healed.health.backup_path.is_empty());
        assert!(Path::new(&healed.health.backup_path).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_bidirectional_aliases_and_dpapi_proxy_password() {
        let dir = std::env::temp_dir().join(format!("hg_set_test_{}", uuid::Uuid::new_v4()));
        let store = SqliteStore::open(&dir).expect("open db");

        let updated = store
            .save_settings(&json!({
                "root": r"D:\Videos\HG",
                "name_format": "剧名 集数 标题",
                "max_concurrent": 5,
                "app_updates_enabled": false,
                "proxy_password": "secret-proxy-password"
            }))
            .unwrap();

        assert_eq!(updated.get("root").and_then(|v| v.as_str()), Some(r"D:\Videos\HG"));
        assert_eq!(updated.get("download_dir").and_then(|v| v.as_str()), Some(r"D:\Videos\HG"));
        assert_eq!(updated.get("name_format").and_then(|v| v.as_str()), Some("剧名 集数 标题"));
        assert_eq!(updated.get("filename_format").and_then(|v| v.as_str()), Some("剧名 集数 标题"));
        assert_eq!(updated.get("max_concurrent").and_then(|v| v.as_u64()), Some(5));
        assert_eq!(updated.get("concurrency").and_then(|v| v.as_u64()), Some(5));
        assert_eq!(updated.get("app_updates_enabled").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(updated.get("auto_update").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(updated.get("proxy_password_set").and_then(|v| v.as_bool()), Some(true));
        assert!(updated.get("proxy_password").is_none());

        let raw = store.get_kv("settings").unwrap();
        let stored_enc = raw.get("proxy_password_enc").and_then(|v| v.as_str()).unwrap();
        assert!(stored_enc.starts_with("dpapi:"));
        assert_ne!(stored_enc, "secret-proxy-password");
        assert_eq!(store.get_proxy_password(), "secret-proxy-password");

        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }
}
