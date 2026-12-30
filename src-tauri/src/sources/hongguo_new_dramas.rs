use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use chrono::{Datelike, FixedOffset, NaiveDate, TimeZone, Timelike};
use futures_util::future::join_all;
use parking_lot::Mutex;
use regex::Regex;
use reqwest::Client;
use serde_json::{json, Map, Value};

use super::crypto_sign::{sign_account_get_request, sign_metadata_request};
use super::hongguo_app::ensure_device_identity;
use super::hongguo_web::{decode_html_entities, normalize_cover_url, SITE_ORIGIN};

const CATEGORY_API: &str = "/reading/distribution/category/landpage/v/";
const RANK_API: &str = "/reading/bookapi/bookmall/cell/change/v";
const MULTI_DETAIL_API: &str = "/reading/bookapi/multi-detail/v1/";
const MULTI_DETAIL_HOST: &str = "api5-normal-lq.fqnovel.com";
const RANK_CELL_ID: &str = "7470092475068071998";
const CACHE_TTL: Duration = Duration::from_secs(120);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const CALENDAR_LIST_TIMEOUT: Duration = Duration::from_secs(12);
const CALENDAR_DETAIL_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_CALENDAR_ROUNDS: usize = 6;
const MULTI_DETAIL_BATCH_SIZE: usize = 40;
const MULTI_DETAIL_CONCURRENCY: usize = 5;
const MAX_SESSIONS: usize = 24;
const WEEKDAYS: [&str; 7] = ["周日", "周一", "周二", "周三", "周四", "周五", "周六"];

#[derive(Clone, Copy)]
enum CalendarSourceKind {
    Released,
    Upcoming,
}

#[derive(Clone, Copy)]
struct CalendarSource {
    key: &'static str,
    kind: CalendarSourceKind,
    genre: &'static str,
    sort: &'static str,
    selected: &'static str,
    sub_selected: &'static str,
    limit: usize,
    initial_pages: usize,
    more_pages: usize,
}

const CALENDAR_SOURCES: [CalendarSource; 8] = [
    CalendarSource { key: "land:short_play:online_time", kind: CalendarSourceKind::Released, genre: "short_play", sort: "online_time", selected: "", sub_selected: "", limit: 50, initial_pages: 3, more_pages: 3 },
    CalendarSource { key: "land:short_play:hot_score", kind: CalendarSourceKind::Released, genre: "short_play", sort: "hot_score", selected: "", sub_selected: "", limit: 40, initial_pages: 1, more_pages: 1 },
    CalendarSource { key: "land:comic_series:online_time", kind: CalendarSourceKind::Released, genre: "comic_series", sort: "online_time", selected: "", sub_selected: "", limit: 40, initial_pages: 2, more_pages: 2 },
    CalendarSource { key: "land:ai_series:online_time", kind: CalendarSourceKind::Released, genre: "ai_series", sort: "online_time", selected: "", sub_selected: "", limit: 40, initial_pages: 2, more_pages: 2 },
    CalendarSource { key: "sub:all", kind: CalendarSourceKind::Upcoming, genre: "", sort: "", selected: "all", sub_selected: "ranklist_subscribe", limit: 20, initial_pages: 3, more_pages: 3 },
    CalendarSource { key: "sub:human", kind: CalendarSourceKind::Upcoming, genre: "", sort: "", selected: "human", sub_selected: "human_subscribe", limit: 20, initial_pages: 2, more_pages: 2 },
    CalendarSource { key: "sub:comic", kind: CalendarSourceKind::Upcoming, genre: "", sort: "", selected: "comic_series_rank", sub_selected: "comic_series_subscribe", limit: 20, initial_pages: 2, more_pages: 2 },
    CalendarSource { key: "sub:ai", kind: CalendarSourceKind::Upcoming, genre: "", sort: "", selected: "ai_playlet", sub_selected: "ai_playlet_subscribe", limit: 20, initial_pages: 2, more_pages: 2 },
];

#[derive(Clone, Debug)]
struct Cursor {
    offset: i64,
    session_id: String,
    page: i64,
}

#[derive(Clone)]
struct RecSession {
    expires_at: Instant,
    pages: HashMap<i64, Value>,
    cursors: HashMap<i64, HashMap<String, Cursor>>,
}

#[derive(Clone)]
struct ResSession {
    expires_at: Instant,
    pages: HashMap<i64, Value>,
    cursors: HashMap<i64, Cursor>,
    counts: HashMap<i64, usize>,
}

#[derive(Clone, Debug, Default)]
struct MultiDetailInfo {
    rating: Option<f64>,
    play_count: i64,
    favorite_count: i64,
    episode_count: i64,
    schedule_publish_time: i64,
    first_online_time: i64,
    description: String,
}

#[derive(Clone)]
struct CalendarSession {
    expires_at: Instant,
    round: usize,
    by_id: HashMap<String, Value>,
    detail_map: HashMap<String, MultiDetailInfo>,
    cursors: HashMap<String, Cursor>,
    order_ids: Vec<String>,
}

#[derive(Clone)]
struct CalendarCache {
    expires_at: Instant,
    data: Value,
}

#[derive(Default)]
struct NewDramaStore {
    rec_sessions: HashMap<String, RecSession>,
    res_sessions: HashMap<String, ResSession>,
    calendar_session: Option<CalendarSession>,
    calendar_cache: Option<CalendarCache>,
}

fn store() -> &'static Mutex<NewDramaStore> {
    static STORE: OnceLock<Mutex<NewDramaStore>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(NewDramaStore::default()))
}

fn genre_scene(genre: &str) -> Option<&'static str> {
    match genre {
        "short_play" => Some("default"),
        "comic_series" => Some("comic_series"),
        "ai_series" => Some("ai_series"),
        _ => None,
    }
}

fn subscribe_rank_pair(category: &str) -> (&'static str, &'static str) {
    match category {
        "human" => ("human", "human_subscribe"),
        "comic" => ("comic_series_rank", "comic_series_subscribe"),
        "ai" => ("ai_playlet", "ai_playlet_subscribe"),
        _ => ("all", "ranklist_subscribe"),
    }
}

fn clean_title(s: &str) -> String {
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

fn is_valid_series_id(id: &str) -> bool {
    (6..=30).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
}

fn parse_integer(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok())).filter(|&x| x >= 0),
        Some(Value::String(s)) => {
            let t = s.trim();
            if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
                t.parse::<i64>().ok()
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_unit_count(num_str: &str, unit: Option<&str>) -> i64 {
    let Ok(num) = num_str.parse::<f64>() else {
        return 0;
    };
    if !num.is_finite() || num <= 0.0 {
        return 0;
    }
    let factor = match unit {
        Some("亿") => 1e8,
        Some("万") => 1e4,
        _ => 1.0,
    };
    (num * factor).round() as i64
}

fn normalize_rating(raw: Option<&Value>) -> Option<f64> {
    let s = match raw? {
        Value::Number(n) => n.to_string(),
        Value::String(st) => st.trim().to_string(),
        _ => return None,
    };
    if s.is_empty() {
        return None;
    }
    let trimmed = s.trim_end_matches('分').trim();
    let num = trimmed.parse::<f64>().ok()?;
    if !num.is_finite() || num <= 0.0 || num > 10.0 {
        return None;
    }
    Some((num * 10.0).round() / 10.0)
}

#[derive(Default, Debug, PartialEq)]
pub(crate) struct SecondaryMetrics {
    pub rating: Option<f64>,
    pub favorite_count: i64,
    pub like_count: i64,
    pub play_count: i64,
    pub reservation_text: String,
    pub schedule_text: String,
    pub heat: String,
    pub expect_text: String,
    pub season_badge: String,
}

fn entry_text(entry: &Value) -> String {
    match entry {
        Value::String(s) => clean_title(s),
        _ => clean_title(
            entry
                .get("content")
                .or_else(|| entry.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or(""),
        ),
    }
}

pub(crate) fn parse_secondary_metrics(video: &Value) -> SecondaryMetrics {
    let mut result = SecondaryMetrics::default();
    if !video.is_object() {
        return result;
    }

    let reason_obj: Option<Value> = match video.get("recommend_reason_list") {
        Some(Value::String(s)) => serde_json::from_str(s).ok(),
        Some(v) if v.is_object() => Some(v.clone()),
        _ => None,
    };

    let re_rating = Regex::new(r"评分\s*(\d+(?:\.\d+)?)").unwrap();
    let re_fav = Regex::new(r"^([\d.]+)\s*(亿|万)?\s*收藏$").unwrap();
    let re_like = Regex::new(r"^([\d.]+)\s*(亿|万)?\s*次?点赞$").unwrap();
    let re_reserve = Regex::new(r"([\d.]+)\s*(亿|万)?\s*人预约").unwrap();
    let re_schedule = Regex::new(r"(?:预计.+?(?:上线|上架)|敬请期待)").unwrap();
    let re_season = Regex::new(r"^第\s*\d+\s*[季部]$").unwrap();
    let re_heat = Regex::new(r"^([\d.,]+)\s*([万亿])(?:\s*(热度|推荐|在看|播放))?$").unwrap();

    let mut secondary_entries: Vec<&Value> = Vec::new();
    if let Some(arr) = video.get("secondary_info_list").and_then(|v| v.as_array()) {
        secondary_entries.extend(arr.iter());
    }
    if let Some(arr) = reason_obj.as_ref().and_then(|r| r.get("secondary_info_list")).and_then(|v| v.as_array()) {
        secondary_entries.extend(arr.iter());
    }

    for entry in secondary_entries {
        let content = entry_text(entry);
        if content.is_empty() {
            continue;
        }
        if result.rating.is_none() {
            if let Some(cap) = re_rating.captures(&content) {
                result.rating = normalize_rating(Some(&Value::String(cap[1].to_string())));
            }
        }
        if result.favorite_count == 0 {
            if let Some(cap) = re_fav.captures(&content) {
                result.favorite_count = parse_unit_count(&cap[1], cap.get(2).map(|m| m.as_str()));
            }
        }
        if result.like_count == 0 {
            if let Some(cap) = re_like.captures(&content) {
                result.like_count = parse_unit_count(&cap[1], cap.get(2).map(|m| m.as_str()));
            }
        }
        if result.reservation_text.is_empty() {
            if let Some(m) = re_reserve.find(&content) {
                result.reservation_text = m.as_str().split_whitespace().collect::<Vec<_>>().join("");
            }
        }
        if result.schedule_text.is_empty() {
            if let Some(m) = re_schedule.find(&content) {
                result.schedule_text = clean_title(m.as_str());
            }
        }
    }

    if result.rating.is_none() {
        for key in ["rating", "score", "series_score", "book_score", "final_score_v2"] {
            if let Some(r) = normalize_rating(video.get(key)) {
                result.rating = Some(r);
                break;
            }
        }
    }

    let rec_text = clean_title(
        video
            .pointer("/rec_text_item/RecommendText")
            .or_else(|| reason_obj.as_ref().and_then(|r| r.pointer("/rec_text_item/RecommendText")))
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    if !rec_text.is_empty() {
        result.heat = rec_text.clone();
        if rec_text.contains("期待") {
            result.expect_text = rec_text;
        }
    }

    let mut sub_entries: Vec<&Value> = Vec::new();
    if let Some(arr) = video.get("sub_title_list").and_then(|v| v.as_array()) {
        sub_entries.extend(arr.iter());
    }
    if let Some(arr) = reason_obj.as_ref().and_then(|r| r.get("sub_title_list")).and_then(|v| v.as_array()) {
        sub_entries.extend(arr.iter());
    }

    for entry in sub_entries {
        let content = entry_text(entry);
        if content.is_empty() {
            continue;
        }
        if result.season_badge.is_empty() && re_season.is_match(&content) {
            result.season_badge = content.split_whitespace().collect::<Vec<_>>().join("");
        }
        if result.heat.is_empty() {
            if let Some(cap) = re_heat.captures(&content) {
                let suffix = cap.get(3).map(|m| m.as_str()).unwrap_or("热度");
                result.heat = format!("{}{}{}", &cap[1], &cap[2], suffix);
            }
        }
    }

    if let Some(p) = parse_integer(
        video
            .get("play_cnt")
            .or_else(|| video.get("play_count"))
            .or_else(|| video.get("read_count"))
            .or_else(|| video.get("read_count_all")),
    ) {
        if p > 0 {
            result.play_count = p;
        }
    }

    if result.favorite_count == 0 {
        if let Some(f) = parse_integer(
            video
                .get("favorite_count")
                .or_else(|| video.get("collect_count"))
                .or_else(|| video.get("shelf_cnt_history")),
        ) {
            if f > 0 {
                result.favorite_count = f;
            }
        }
    }

    if result.like_count == 0 {
        if let Some(l) = parse_integer(
            video
                .get("like_count")
                .or_else(|| video.get("digg_count"))
                .or_else(|| video.get("series_like_count")),
        ) {
            if l > 0 {
                result.like_count = l;
            }
        }
    }

    result
}

pub(crate) fn parse_app_timestamp_map(raw: Option<&Value>) -> i64 {
    let Some(val) = raw else {
        return 0;
    };
    let mut num_val: i64 = 0;
    match val {
        Value::Number(n) => {
            num_val = n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64);
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return 0;
            }
            if trimmed.bytes().all(|b| b.is_ascii_digit()) {
                num_val = trimmed.parse::<i64>().unwrap_or(0);
            } else if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
                num_val = pick_timestamp_from_map(&map);
            }
        }
        Value::Object(map) => {
            num_val = pick_timestamp_from_map(map);
        }
        _ => {}
    }
    if num_val <= 0 {
        return 0;
    }
    if num_val < 1_000_000_000_000 {
        num_val.saturating_mul(1000)
    } else {
        num_val
    }
}

fn pick_timestamp_from_map(map: &Map<String, Value>) -> i64 {
    for k in ["8662", "0"] {
        if let Some(v) = parse_integer(map.get(k)).filter(|&x| x > 0) {
            return v;
        }
    }
    for v in map.values() {
        if let Some(n) = parse_integer(Some(v)).filter(|&x| x > 0) {
            return n;
        }
    }
    0
}

fn clean_tags_from_video(video: &Value, exclude_badges: bool) -> Vec<String> {
    let re_heat = Regex::new(r"^[\d.,]+\s*[万亿](?:\s*(?:热度|推荐|在看|播放))?$").unwrap();
    let mut tags = Vec::new();
    let add = |tags: &mut Vec<String>, raw: &str| {
        let text = clean_title(raw);
        if text.is_empty() {
            return;
        }
        if exclude_badges && (text == "新剧" || text == "今日上新") {
            return;
        }
        if re_heat.is_match(&text) {
            return;
        }
        if !tags.contains(&text) {
            tags.push(text);
        }
    };

    if let Some(arr) = video.get("sub_title_list").and_then(|v| v.as_array()) {
        for item in arr {
            let txt = entry_text(item);
            add(&mut tags, &txt);
        }
    }
    if tags.is_empty() {
        if let Some(s) = video.get("category_schema").and_then(|v| v.as_str()) {
            if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(s) {
                for item in arr {
                    if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                        add(&mut tags, name);
                    }
                }
            }
        }
    }
    tags.truncate(4);
    tags
}

fn to_recommendation_card(video: &Value, fallback_genre: &str) -> Option<Value> {
    if !video.is_object() {
        return None;
    }
    let id = val_id_str(video.get("series_id"));
    if !is_valid_series_id(&id) {
        return None;
    }
    let title = clean_title(
        video
            .get("title")
            .or_else(|| video.get("series_title"))
            .or_else(|| video.get("series_name"))
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    if title.is_empty() {
        return None;
    }
    let metrics = parse_secondary_metrics(video);
    let sub_labels: Vec<String> = video
        .get("sub_title_list")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().map(entry_text).collect())
        .unwrap_or_default();
    let tag_badge = clean_title(video.pointer("/tag_info/text").and_then(|v| v.as_str()).unwrap_or(""));
    let released_today = sub_labels.iter().any(|s| s == "今日上新") || tag_badge == "今日上新";
    let ep_count = parse_integer(video.get("episode_cnt")).unwrap_or(0);
    let content_type = val_id_str(video.get("content_type"));
    let ct = if !content_type.is_empty() {
        content_type
    } else if fallback_genre == "short_play" {
        "1".to_string()
    } else {
        "1004".to_string()
    };

    let mut obj = Map::new();
    obj.insert("series_id".into(), json!(id));
    obj.insert("series_title".into(), json!(title));
    obj.insert("cover".into(), json!(normalize_cover_url(video.get("cover").and_then(|v| v.as_str()).unwrap_or(""))));
    obj.insert("episode_count".into(), json!(ep_count));
    if let Some(r) = metrics.rating {
        obj.insert("rating".into(), json!(r));
    }
    if !metrics.heat.is_empty() {
        obj.insert("heat".into(), json!(metrics.heat));
    }
    if metrics.play_count > 0 {
        obj.insert("play_count".into(), json!(metrics.play_count));
    }
    if metrics.favorite_count > 0 {
        obj.insert("favorite_count".into(), json!(metrics.favorite_count));
    }
    if metrics.like_count > 0 {
        obj.insert("like_count".into(), json!(metrics.like_count));
    }
    if !metrics.season_badge.is_empty() {
        obj.insert("season_badge".into(), json!(metrics.season_badge));
    }
    obj.insert("tags".into(), json!(clean_tags_from_video(video, true)));
    obj.insert(
        "description".into(),
        json!(clean_title(
            video
                .get("video_desc")
                .or_else(|| video.get("series_intro"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
        )),
    );
    obj.insert("released_today".into(), json!(released_today));
    obj.insert("new_release".into(), json!(true));
    obj.insert("content_type".into(), json!(ct));
    obj.insert("source".into(), json!("hongguo"));
    obj.insert("url".into(), json!(format!("{}/detail?series_id={}", SITE_ORIGIN, id)));
    Some(Value::Object(obj))
}

fn to_reservation_card(video: &Value, rank: usize) -> Option<Value> {
    if !video.is_object() {
        return None;
    }
    let id = val_id_str(video.get("series_id"));
    if !is_valid_series_id(&id) {
        return None;
    }
    let title = clean_title(
        video
            .get("title")
            .or_else(|| video.get("series_title"))
            .or_else(|| video.get("series_name"))
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    if title.is_empty() {
        return None;
    }
    let metrics = parse_secondary_metrics(video);
    let ep_count = parse_integer(video.get("episode_cnt")).unwrap_or(0);
    let content_type = val_id_str(video.get("content_type"));
    let ct = if !content_type.is_empty() { content_type } else { "1007".to_string() };

    let mut obj = Map::new();
    obj.insert("rank".into(), json!(rank));
    obj.insert("series_id".into(), json!(id));
    obj.insert("series_title".into(), json!(title));
    obj.insert("cover".into(), json!(normalize_cover_url(video.get("cover").and_then(|v| v.as_str()).unwrap_or(""))));
    obj.insert("episode_count".into(), json!(ep_count));
    obj.insert(
        "description".into(),
        json!(clean_title(
            video
                .get("video_desc")
                .or_else(|| video.get("series_intro"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
        )),
    );
    obj.insert("tags".into(), json!(clean_tags_from_video(video, false)));
    if let Some(r) = metrics.rating {
        obj.insert("rating".into(), json!(r));
    }
    if !metrics.heat.is_empty() {
        obj.insert("heat".into(), json!(metrics.heat));
    }
    if !metrics.schedule_text.is_empty() {
        obj.insert("schedule_text".into(), json!(metrics.schedule_text));
    }
    if !metrics.reservation_text.is_empty() {
        obj.insert("reservation_text".into(), json!(metrics.reservation_text));
    }
    if !metrics.expect_text.is_empty() {
        obj.insert("expect_text".into(), json!(metrics.expect_text));
    }
    obj.insert("content_type".into(), json!(ct));
    obj.insert("upcoming".into(), json!(ep_count == 0));
    obj.insert("source".into(), json!("hongguo"));
    obj.insert("url".into(), json!(format!("{}/detail?series_id={}", SITE_ORIGIN, id)));
    Some(Value::Object(obj))
}

async fn send_signed_json(
    client: &Client,
    url: &str,
    headers: BTreeMap<String, String>,
    body: Option<Vec<u8>>,
    timeout: Duration,
) -> anyhow::Result<Value> {
    let mut req = if let Some(b) = body {
        client.post(url).body(b)
    } else {
        client.get(url)
    };
    for (k, v) in headers {
        req = req.header(&k, &v);
    }
    let resp = req.timeout(timeout).send().await?;
    if !resp.status().is_success() {
        anyhow::bail!("HTTP {}", resp.status());
    }
    Ok(resp.json::<Value>().await?)
}

async fn fetch_landpage_slice(
    client: &Client,
    genre: &str,
    gender: &str,
    sort: &str,
    limit: usize,
    cursor: Option<&Cursor>,
    timeout: Duration,
) -> anyhow::Result<(Vec<Value>, Option<Cursor>)> {
    let req_scene = genre_scene(genre).unwrap_or("default");
    let offset = cursor.map(|c| c.offset).unwrap_or(0);
    let session_id = cursor.map(|c| c.session_id.as_str()).unwrap_or("");
    let gender_arr: Vec<&str> = if gender == "1" || gender == "0" { vec![gender] } else { vec![] };

    let body_bytes = serde_json::to_vec(&json!({
        "filter_ids": "",
        "req_scene": req_scene,
        "offset": offset,
        "need_selector_panel": false,
        "limit": limit,
        "select_items": {
            "genre": [genre],
            "sort": [sort],
            "category_dim_theme": [],
            "category_dim_role": [],
            "category_dim_epoch": [],
            "gender": gender_arr,
            "online_time": ["days_7"],
            "creation_status": [],
        },
        "session_id": session_id,
        "req_type": if offset > 0 { "only_content" } else { "default" },
        "client_req_type": 3,
    }))?;

    let (url, headers) = sign_metadata_request(CATEGORY_API, &[], Some(&body_bytes))?;
    let payload = send_signed_json(client, &url, headers, Some(body_bytes), timeout).await?;
    if payload.get("code").and_then(|v| v.as_i64()).unwrap_or(0) != 0 {
        anyhow::bail!("App 新剧推荐暂不可用");
    }
    let data = payload.get("data").ok_or_else(|| anyhow::anyhow!("App 新剧数据结构异常"))?;
    let rows = data
        .get("video_data")
        .and_then(|v| v.as_array())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("App 新剧数据结构异常"))?;
    let has_more = data.get("has_more").and_then(|v| v.as_bool()) == Some(true);
    let next_offset = parse_integer(data.get("next_offset"));
    let next_session = data.get("session_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let next_cursor = match (has_more, next_offset) {
        (true, Some(no)) if no > offset && !next_session.is_empty() => Some(Cursor {
            offset: no,
            session_id: next_session,
            page: cursor.map(|c| c.page + 1).unwrap_or(2),
        }),
        _ => None,
    };
    Ok((rows, next_cursor))
}

async fn fetch_subscribe_rank_slice(
    client: &Client,
    selected: &str,
    sub_selected: &str,
    limit: usize,
    offset: i64,
    session_id: &str,
    page: i64,
    timeout: Duration,
) -> anyhow::Result<(Vec<Value>, Option<Cursor>)> {
    let values: Vec<(&str, String)> = vec![
        ("tab_type", if page == 1 { "26" } else { "18" }.into()),
        ("client_req_type", "2".into()),
        ("client_template", "2".into()),
        ("background_selected_items", String::new()),
        ("category_id", "0".into()),
        ("limit", limit.to_string()),
        ("cell_sub_id", "0".into()),
        ("gender", "2".into()),
        ("cell_id", RANK_CELL_ID.into()),
        ("selected_items", selected.into()),
        ("sub_selected_items", sub_selected.into()),
        ("panel_selected_items", String::new()),
        ("offset", offset.to_string()),
        ("session_id", session_id.into()),
        ("filter_ids", String::new()),
        ("unlimited_selector_change_type", "0".into()),
    ];
    let (url, headers) = sign_metadata_request(RANK_API, &values, None)?;
    let payload = send_signed_json(client, &url, headers, None, timeout).await?;
    if payload.get("code").and_then(|v| v.as_i64()).unwrap_or(0) != 0 {
        anyhow::bail!("App 预约榜暂不可用");
    }
    let view = payload
        .pointer("/data/cell_view")
        .ok_or_else(|| anyhow::anyhow!("App 预约榜结构异常"))?;
    let cells = view
        .get("cell_data")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow::anyhow!("App 预约榜结构异常"))?;
    let mut rows = Vec::new();
    for cell in cells {
        match cell.get("video_data") {
            Some(Value::Array(arr)) => rows.extend(arr.iter().cloned()),
            Some(obj) if obj.is_object() => rows.push(obj.clone()),
            _ => {}
        }
    }
    let has_more = view.get("has_more").and_then(|v| v.as_bool()) == Some(true);
    let next_offset = parse_integer(view.get("next_offset"));
    let next_session = view.get("session_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let next_cursor = match (has_more, next_offset) {
        (true, Some(no)) if no > offset && !next_session.is_empty() => Some(Cursor {
            offset: no,
            session_id: next_session,
            page: page + 1,
        }),
        _ => None,
    };
    Ok((rows, next_cursor))
}

fn prune_sessions<T>(map: &mut HashMap<String, T>, expires_fn: impl Fn(&T) -> Instant) {
    let now = Instant::now();
    map.retain(|_, v| expires_fn(v) > now);
    while map.len() > MAX_SESSIONS {
        if let Some(oldest_key) = map
            .iter()
            .min_by_key(|(_, v)| expires_fn(v))
            .map(|(k, _)| k.clone())
        {
            map.remove(&oldest_key);
        } else {
            break;
        }
    }
}

pub async fn fetch_new_drama_recommendations(client: &Client, options: &Value) -> Value {
    let gender_raw = options.get("gender").and_then(|v| v.as_str()).unwrap_or("all");
    let genre_raw = options.get("genre").and_then(|v| v.as_str()).unwrap_or("all");
    let pg = parse_integer(options.get("page")).unwrap_or(1);
    let force_refresh = options.get("forceRefresh").and_then(|v| v.as_bool()).unwrap_or(false);

    let norm_gender = if gender_raw == "1" || gender_raw == "0" { gender_raw } else { "all" };
    let norm_genre = if genre_scene(genre_raw).is_some() { genre_raw } else { "all" };
    if !(1..=20).contains(&pg) {
        return json!({ "success": false, "error": "页码超出范围", "items": [], "page": pg, "hasMore": false });
    }

    let key = format!("{}\0{}", norm_gender, norm_genre);
    let cursor_map: HashMap<String, Cursor> = {
        let mut g = store().lock();
        if force_refresh && pg == 1 {
            g.rec_sessions.remove(&key);
        }
        let now = Instant::now();
        if g.rec_sessions.get(&key).map(|s| s.expires_at <= now).unwrap_or(false) {
            g.rec_sessions.remove(&key);
        }
        if !g.rec_sessions.contains_key(&key) {
            if pg != 1 {
                return json!({ "success": false, "error": "分页已过期，请刷新后重试", "items": [], "page": pg, "hasMore": false });
            }
            let mut cursors = HashMap::new();
            cursors.insert(1, HashMap::new());
            g.rec_sessions.insert(
                key.clone(),
                RecSession {
                    expires_at: now + CACHE_TTL,
                    pages: HashMap::new(),
                    cursors,
                },
            );
            prune_sessions(&mut g.rec_sessions, |s| s.expires_at);
        }
        let sess = g.rec_sessions.get(&key).unwrap();
        if !force_refresh {
            if let Some(cached) = sess.pages.get(&pg) {
                return cached.clone();
            }
        }
        match sess.cursors.get(&pg) {
            Some(c) => c.clone(),
            None => {
                return json!({ "success": false, "error": "分页游标已失效，请从第 1 页重新浏览", "items": [], "page": pg, "hasMore": false });
            }
        }
    };

    let genres: Vec<&'static str> = if norm_genre == "all" {
        vec!["short_play", "comic_series", "ai_series"]
    } else {
        vec![genre_scene(norm_genre).map(|_| match norm_genre {
            "comic_series" => "comic_series",
            "ai_series" => "ai_series",
            _ => "short_play",
        }).unwrap()]
    };
    let limit = if norm_genre == "all" { 12 } else { 24 };

    let futs = genres.into_iter().map(|g| {
        let cur = cursor_map.get(g).cloned();
        async move {
            if pg > 1 && cur.is_none() {
                return Ok::<_, anyhow::Error>((g, Vec::new(), None));
            }
            let (rows, next_cur) = fetch_landpage_slice(
                client,
                g,
                norm_gender,
                "online_time",
                limit,
                cur.as_ref(),
                REQUEST_TIMEOUT,
            )
            .await?;
            Ok((g, rows, next_cur))
        }
    });

    let settled = join_all(futs).await;
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    let mut next_cursor_map = HashMap::new();
    let mut has_more = false;
    let mut first_err: Option<String> = None;

    for res in settled {
        match res {
            Ok((g, rows, next_cur)) => {
                if let Some(nc) = next_cur {
                    next_cursor_map.insert(g.to_string(), nc);
                    has_more = true;
                }
                for row in rows {
                    if let Some(card) = to_recommendation_card(&row, g) {
                        let sid = card.get("series_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        if !sid.is_empty() && seen.insert(sid) {
                            items.push(card);
                        }
                    }
                }
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e.to_string());
                }
            }
        }
    }

    if items.is_empty() {
        if let Some(err) = first_err {
            return json!({ "success": false, "error": err, "items": [], "page": pg, "hasMore": false });
        }
    }

    let response = json!({
        "success": true,
        "items": items,
        "page": pg,
        "hasMore": has_more && pg < 20,
    });

    {
        let mut g = store().lock();
        if let Some(sess) = g.rec_sessions.get_mut(&key) {
            sess.pages.insert(pg, response.clone());
            if has_more && pg < 20 {
                sess.cursors.insert(pg + 1, next_cursor_map);
            }
        }
    }
    response
}

pub async fn fetch_new_drama_reservations(client: &Client, options: &Value) -> Value {
    let category_raw = options.get("category").and_then(|v| v.as_str()).unwrap_or("all");
    let pg = parse_integer(options.get("page")).unwrap_or(1);
    let force_refresh = options.get("forceRefresh").and_then(|v| v.as_bool()).unwrap_or(false);

    let norm_category = match category_raw {
        "human" | "comic" | "ai" => category_raw,
        _ => "all",
    };
    if !(1..=20).contains(&pg) {
        return json!({ "success": false, "error": "页码超出范围", "items": [], "page": pg, "hasMore": false });
    }

    let key = norm_category.to_string();
    let (cursor, base_rank) = {
        let mut g = store().lock();
        if force_refresh && pg == 1 {
            g.res_sessions.remove(&key);
        }
        let now = Instant::now();
        if g.res_sessions.get(&key).map(|s| s.expires_at <= now).unwrap_or(false) {
            g.res_sessions.remove(&key);
        }
        if !g.res_sessions.contains_key(&key) {
            if pg != 1 {
                return json!({ "success": false, "error": "分页已过期，请刷新后重试", "items": [], "page": pg, "hasMore": false });
            }
            let mut cursors = HashMap::new();
            cursors.insert(1, Cursor { offset: 0, session_id: String::new(), page: 1 });
            let mut counts = HashMap::new();
            counts.insert(1, 0usize);
            g.res_sessions.insert(
                key.clone(),
                ResSession {
                    expires_at: now + CACHE_TTL,
                    pages: HashMap::new(),
                    cursors,
                    counts,
                },
            );
            prune_sessions(&mut g.res_sessions, |s| s.expires_at);
        }
        let sess = g.res_sessions.get(&key).unwrap();
        if !force_refresh {
            if let Some(cached) = sess.pages.get(&pg) {
                return cached.clone();
            }
        }
        match sess.cursors.get(&pg) {
            Some(c) => (c.clone(), *sess.counts.get(&pg).unwrap_or(&0)),
            None => {
                return json!({ "success": false, "error": "分页游标已失效，请从第 1 页重新浏览", "items": [], "page": pg, "hasMore": false });
            }
        }
    };

    let (selected, sub_selected) = subscribe_rank_pair(norm_category);
    match fetch_subscribe_rank_slice(
        client,
        selected,
        sub_selected,
        20,
        cursor.offset,
        &cursor.session_id,
        pg,
        REQUEST_TIMEOUT,
    )
    .await
    {
        Ok((rows, next_cur)) => {
            let mut seen = HashSet::new();
            let mut items = Vec::new();
            for row in rows {
                if let Some(card) = to_reservation_card(&row, base_rank + items.len() + 1) {
                    let sid = card.get("series_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    if !sid.is_empty() && seen.insert(sid) {
                        items.push(card);
                    }
                }
            }
            let has_more = next_cur.is_some() && pg < 20;
            let count_added = items.len();
            let response = json!({
                "success": true,
                "items": items,
                "page": pg,
                "hasMore": has_more,
            });
            let mut g = store().lock();
            if let Some(sess) = g.res_sessions.get_mut(&key) {
                sess.pages.insert(pg, response.clone());
                if let Some(nc) = next_cur.filter(|_| pg < 20) {
                    sess.cursors.insert(pg + 1, nc);
                    sess.counts.insert(pg + 1, base_rank + count_added);
                }
            }
            response
        }
        Err(e) => {
            json!({ "success": false, "error": e.to_string(), "items": [], "page": pg, "hasMore": false })
        }
    }
}

async fn fetch_multi_detail_map(client: &Client, series_ids: &[String]) -> anyhow::Result<(HashMap<String, MultiDetailInfo>, usize)> {
    let mut unique = Vec::new();
    let mut seen = HashSet::new();
    for raw in series_ids {
        let id = raw.trim();
        if is_valid_series_id(id) && seen.insert(id.to_string()) {
            unique.push(id.to_string());
        }
    }
    if unique.is_empty() {
        return Ok((HashMap::new(), 0));
    }

    let identity = ensure_device_identity(client).await?;
    let chunks: Vec<Vec<String>> = unique.chunks(MULTI_DETAIL_BATCH_SIZE).map(|c| c.to_vec()).collect();
    let mut map = HashMap::new();
    let mut failed_chunks = 0usize;

    for group in chunks.chunks(MULTI_DETAIL_CONCURRENCY) {
        let futs = group.iter().map(|chunk| {
            let book_ids = chunk.join(",");
            let id_ref = &identity;
            async move {
                let (url, headers) = sign_account_get_request(
                    MULTI_DETAIL_API,
                    MULTI_DETAIL_HOST,
                    &[("book_id", book_ids)],
                    id_ref,
                )?;
                let payload = send_signed_json(client, &url, headers, None, CALENDAR_DETAIL_TIMEOUT).await?;
                if payload.get("code").and_then(|v| v.as_i64()).unwrap_or(0) != 0 {
                    anyhow::bail!("App 详情元数据异常");
                }
                let arr = payload
                    .get("data")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("App 详情元数据异常"))?;
                Ok::<Vec<Value>, anyhow::Error>(arr)
            }
        });

        for res in join_all(futs).await {
            match res {
                Ok(rows) => {
                    for row in rows {
                        if !row.is_object() {
                            continue;
                        }
                        let id = val_id_str(row.get("book_id").or_else(|| row.get("series_id")));
                        if !is_valid_series_id(&id) {
                            continue;
                        }
                        let rating = normalize_rating(row.get("score").or_else(|| row.get("final_score_v2")));
                        let play_count = parse_integer(row.get("read_count").or_else(|| row.get("read_count_all"))).unwrap_or(0);
                        let favorite_count = parse_integer(
                            row.get("shelf_cnt_history")
                                .or_else(|| row.get("all_bookshelf_count"))
                                .or_else(|| row.get("add_shelf_count_14d")),
                        )
                        .unwrap_or(0);
                        let episode_count = parse_integer(
                            row.get("drama_chapter_number")
                                .or_else(|| row.get("chapter_number"))
                                .or_else(|| row.get("final_chapter_number")),
                        )
                        .unwrap_or(0);
                        let schedule_publish_time = parse_app_timestamp_map(row.get("schedule_publish_time"));
                        let first_online_time = {
                            let t1 = parse_app_timestamp_map(row.get("first_online_time"));
                            if t1 > 0 { t1 } else { parse_app_timestamp_map(row.get("first_visible_time")) }
                        };
                        let description = clean_title(
                            row.get("book_abstract_v2")
                                .or_else(|| row.get("abstract"))
                                .and_then(|v| v.as_str())
                                .unwrap_or(""),
                        );
                        map.insert(
                            id,
                            MultiDetailInfo {
                                rating,
                                play_count,
                                favorite_count,
                                episode_count,
                                schedule_publish_time,
                                first_online_time,
                                description,
                            },
                        );
                    }
                }
                Err(_) => {
                    failed_chunks += 1;
                }
            }
        }
    }

    Ok((map, failed_chunks))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShanghaiParts {
    pub date_key: String,
    pub md: String,
    pub hm: String,
    pub weekday: String,
}

pub(crate) fn shanghai_parts(timestamp_ms: i64) -> ShanghaiParts {
    let tz = FixedOffset::east_opt(8 * 3600).unwrap();
    let dt = tz.timestamp_millis_opt(timestamp_ms).single().unwrap_or_else(|| tz.timestamp_millis_opt(0).unwrap());
    let weekday_idx = dt.weekday().num_days_from_sunday() as usize;
    ShanghaiParts {
        date_key: format!("{:04}-{:02}-{:02}", dt.year(), dt.month(), dt.day()),
        md: format!("{:02}/{:02}", dt.month(), dt.day()),
        hm: format!("{:02}:{:02}", dt.hour(), dt.minute()),
        weekday: WEEKDAYS[weekday_idx % 7].to_string(),
    }
}

pub(crate) fn shift_date_key(date_key: &str, delta_days: i64) -> String {
    let Ok(nd) = NaiveDate::parse_from_str(date_key, "%Y-%m-%d") else {
        return date_key.to_string();
    };
    let shifted = if delta_days >= 0 {
        nd + chrono::Days::new(delta_days as u64)
    } else {
        nd - chrono::Days::new((-delta_days) as u64)
    };
    format!("{:04}-{:02}-{:02}", shifted.year(), shifted.month(), shifted.day())
}

pub(crate) fn parse_schedule_text_date_key(schedule_text: &str, today_key: &str) -> String {
    let re = Regex::new(r"预计\s*(\d{1,2})\s*月\s*(\d{1,2})\s*日\s*(?:上线|上架)").unwrap();
    let Some(cap) = re.captures(schedule_text) else {
        return String::new();
    };
    let Ok(month) = cap[1].parse::<u32>() else { return String::new(); };
    let Ok(day) = cap[2].parse::<u32>() else { return String::new(); };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return String::new();
    }
    let Ok(today) = NaiveDate::parse_from_str(today_key, "%Y-%m-%d") else {
        return String::new();
    };
    let year = if month < today.month() || (month == today.month() && day < today.day()) {
        today.year() + 1
    } else {
        today.year()
    };
    let Some(target) = NaiveDate::from_ymd_opt(year, month, day) else {
        return String::new();
    };
    format!("{:04}-{:02}-{:02}", target.year(), target.month(), target.day())
}

fn date_key_meta(date_key: &str, today_key: &str, tomorrow_key: &str) -> (String, String, bool, bool, bool) {
    let Ok(nd) = NaiveDate::parse_from_str(date_key, "%Y-%m-%d") else {
        return (String::new(), String::new(), false, false, false);
    };
    let md = format!("{:02}/{:02}", nd.month(), nd.day());
    let wd = WEEKDAYS[(nd.weekday().num_days_from_sunday() as usize) % 7].to_string();
    (
        md,
        wd,
        date_key == today_key,
        date_key == tomorrow_key,
        date_key > today_key,
    )
}

fn parse_reservation_sort_num(text: &str) -> i64 {
    let re = Regex::new(r"([\d.]+)\s*(亿|万)?").unwrap();
    let Some(cap) = re.captures(text) else {
        return 0;
    };
    parse_unit_count(&cap[1], cap.get(2).map(|m| m.as_str()))
}

struct SourcePageFetchResult {
    source: CalendarSource,
    ok: bool,
    rows: Vec<(CalendarSourceKind, &'static str, Value)>,
    next_cursor: Option<Cursor>,
    partial_error: bool,
    timed_out: bool,
    error_msg: Option<String>,
}

async fn fetch_calendar_source_pages(
    client: &Client,
    source: CalendarSource,
    start_cursor: Option<Cursor>,
    max_pages: usize,
    deadline: Instant,
) -> SourcePageFetchResult {
    let mut rows = Vec::new();
    let mut cursor = start_cursor.unwrap_or(Cursor { offset: 0, session_id: String::new(), page: 1 });
    let mut timed_out = false;
    let mut partial_error = false;

    for step in 0..max_pages {
        if Instant::now() >= deadline {
            timed_out = true;
            break;
        }
        let rem = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(500));
        let res = match source.kind {
            CalendarSourceKind::Released => {
                let c_opt = if cursor.offset != 0 || !cursor.session_id.is_empty() {
                    Some(&cursor)
                } else {
                    None
                };
                fetch_landpage_slice(client, source.genre, "all", source.sort, source.limit, c_opt, rem).await
            }
            CalendarSourceKind::Upcoming => {
                fetch_subscribe_rank_slice(
                    client,
                    source.selected,
                    source.sub_selected,
                    source.limit,
                    cursor.offset,
                    &cursor.session_id,
                    cursor.page,
                    rem,
                )
                .await
            }
        };

        match res {
            Ok((fetched_rows, next_cur)) => {
                for row in fetched_rows {
                    rows.push((source.kind, source.genre, row));
                }
                match next_cur {
                    Some(nc) => cursor = nc,
                    None => {
                        return SourcePageFetchResult {
                            source,
                            ok: true,
                            rows,
                            next_cursor: None,
                            partial_error,
                            timed_out,
                            error_msg: None,
                        };
                    }
                }
            }
            Err(e) => {
                if step == 0 {
                    return SourcePageFetchResult {
                        source,
                        ok: false,
                        rows: Vec::new(),
                        next_cursor: Some(cursor),
                        partial_error: false,
                        timed_out: false,
                        error_msg: Some(e.to_string()),
                    };
                }
                partial_error = true;
                break;
            }
        }
    }

    SourcePageFetchResult {
        source,
        ok: true,
        rows,
        next_cursor: Some(cursor),
        partial_error,
        timed_out,
        error_msg: None,
    }
}

fn resolve_calendar_partial_error(released_failed: usize, upcoming_failed: usize, detail_failed: bool, load_more_no_progress: bool) -> &'static str {
    let released_total = CALENDAR_SOURCES.iter().filter(|s| matches!(s.kind, CalendarSourceKind::Released)).count();
    let upcoming_total = CALENDAR_SOURCES.iter().filter(|s| matches!(s.kind, CalendarSourceKind::Upcoming)).count();
    if load_more_no_progress {
        return "部分数据加载失败，未能加载更多排期，请重试。";
    }
    if upcoming_failed >= upcoming_total {
        return "部分数据加载失败：待上线排期获取失败，未来日期可能缺失，请重试。";
    }
    if released_failed >= released_total {
        return "部分数据加载失败：近期已上线剧集获取失败，请重试。";
    }
    if detail_failed && released_failed == 0 && upcoming_failed == 0 {
        return "部分数据加载失败：部分剧集上线时间获取失败，日期归档可能不完整，请重试。";
    }
    "部分数据加载失败，当前展示的剧集或日期可能不完整，请重试。"
}

fn build_calendar_payload(
    session: &CalendarSession,
    now_ms: i64,
    failed_scopes: &[&str],
    failed_count: usize,
    partial_error_override: &str,
) -> Value {
    let today_key = shanghai_parts(now_ms).date_key;
    let tomorrow_key = shift_date_key(&today_key, 1);
    let min_past_key = shift_date_key(&today_key, -7);

    struct DayBucket {
        date_key: String,
        md: String,
        weekday: String,
        is_today: bool,
        is_tomorrow: bool,
        is_future: bool,
        items: Vec<Value>,
    }

    let mut day_buckets: BTreeMap<String, DayBucket> = BTreeMap::new();
    let mut unscheduled: Vec<Value> = Vec::new();
    let mut undated_released: Vec<Value> = Vec::new();

    for id in &session.order_ids {
        let Some(base_item) = session.by_id.get(id) else {
            continue;
        };
        let mut merged = base_item.clone();
        let detail = session.detail_map.get(id);
        if let (Some(obj), Some(d)) = (merged.as_object_mut(), detail) {
            if obj.get("rating").is_none() || obj.get("rating") == Some(&Value::Null) {
                if let Some(r) = d.rating {
                    obj.insert("rating".into(), json!(r));
                }
            }
            if obj.get("play_count").and_then(|v| v.as_i64()).unwrap_or(0) == 0 && d.play_count > 0 {
                obj.insert("play_count".into(), json!(d.play_count));
            }
            if obj.get("favorite_count").and_then(|v| v.as_i64()).unwrap_or(0) == 0 && d.favorite_count > 0 {
                obj.insert("favorite_count".into(), json!(d.favorite_count));
            }
            if obj.get("episode_count").and_then(|v| v.as_i64()).unwrap_or(0) == 0 && d.episode_count > 0 {
                obj.insert("episode_count".into(), json!(d.episode_count));
            }
            if obj.get("description").and_then(|v| v.as_str()).unwrap_or("").is_empty() && !d.description.is_empty() {
                obj.insert("description".into(), json!(d.description));
            }
        }

        let is_upcoming = merged.get("upcoming").and_then(|v| v.as_bool()).unwrap_or(false);
        let ts = if is_upcoming {
            detail.map(|d| d.schedule_publish_time).unwrap_or(0)
        } else {
            detail
                .map(|d| if d.first_online_time > 0 { d.first_online_time } else { d.schedule_publish_time })
                .unwrap_or(0)
        };

        if ts > 0 {
            let parts = shanghai_parts(ts);
            if !is_upcoming && parts.date_key < min_past_key {
                continue;
            }
            if is_upcoming && parts.date_key < today_key {
                unscheduled.push(merged);
                continue;
            }
            if let Some(obj) = merged.as_object_mut() {
                obj.insert("publish_at".into(), json!(ts));
                obj.insert("publish_time_text".into(), json!(format!("{} {}", parts.md, parts.hm)));
                obj.insert("date_key".into(), json!(parts.date_key));
            }
            let dk = parts.date_key.clone();
            day_buckets
                .entry(dk.clone())
                .or_insert_with(|| DayBucket {
                    date_key: dk.clone(),
                    md: parts.md,
                    weekday: parts.weekday,
                    is_today: dk == today_key,
                    is_tomorrow: dk == tomorrow_key,
                    is_future: dk > today_key,
                    items: Vec::new(),
                })
                .items
                .push(merged);
        } else if is_upcoming {
            let st = merged.get("schedule_text").and_then(|v| v.as_str()).unwrap_or("");
            let fallback_dk = parse_schedule_text_date_key(st, &today_key);
            if !fallback_dk.is_empty() && fallback_dk >= today_key {
                let (md, wd, is_today, is_tomorrow, is_future) = date_key_meta(&fallback_dk, &today_key, &tomorrow_key);
                if let Some(obj) = merged.as_object_mut() {
                    obj.insert("date_key".into(), json!(fallback_dk));
                    obj.insert("publish_time_text".into(), json!(md));
                }
                day_buckets
                    .entry(fallback_dk.clone())
                    .or_insert_with(|| DayBucket {
                        date_key: fallback_dk,
                        md,
                        weekday: wd,
                        is_today,
                        is_tomorrow,
                        is_future,
                        items: Vec::new(),
                    })
                    .items
                    .push(merged);
            } else {
                unscheduled.push(merged);
            }
        } else if merged.get("released_today").and_then(|v| v.as_bool()) == Some(true) {
            let (md, wd, is_today, is_tomorrow, is_future) = date_key_meta(&today_key, &today_key, &tomorrow_key);
            if let Some(obj) = merged.as_object_mut() {
                obj.insert("date_key".into(), json!(today_key));
            }
            day_buckets
                .entry(today_key.clone())
                .or_insert_with(|| DayBucket {
                    date_key: today_key.clone(),
                    md,
                    weekday: wd,
                    is_today,
                    is_tomorrow,
                    is_future,
                    items: Vec::new(),
                })
                .items
                .push(merged);
        } else {
            undated_released.push(merged);
        }
    }

    let mut days = Vec::with_capacity(day_buckets.len());
    for (_, mut bucket) in day_buckets {
        bucket.items.sort_by(|a, b| {
            let ua = a.get("upcoming").and_then(|v| v.as_bool()).unwrap_or(false);
            let ub = b.get("upcoming").and_then(|v| v.as_bool()).unwrap_or(false);
            if ua != ub {
                return if ua { std::cmp::Ordering::Less } else { std::cmp::Ordering::Greater };
            }
            if ua && ub {
                let ra = parse_reservation_sort_num(a.get("reservation_text").and_then(|v| v.as_str()).unwrap_or(""));
                let rb = parse_reservation_sort_num(b.get("reservation_text").and_then(|v| v.as_str()).unwrap_or(""));
                return rb.cmp(&ra);
            }
            let pa = a.get("publish_at").and_then(|v| v.as_i64()).unwrap_or(0);
            let pb = b.get("publish_at").and_then(|v| v.as_i64()).unwrap_or(0);
            if pb != pa {
                return pb.cmp(&pa);
            }
            let ca = a.get("play_count").and_then(|v| v.as_i64()).unwrap_or(0);
            let cb = b.get("play_count").and_then(|v| v.as_i64()).unwrap_or(0);
            cb.cmp(&ca)
        });
        let count = bucket.items.len();
        days.push(json!({
            "dateKey": bucket.date_key,
            "md": bucket.md,
            "weekday": bucket.weekday,
            "isToday": bucket.is_today,
            "isTomorrow": bucket.is_tomorrow,
            "isFuture": bucket.is_future,
            "count": count,
            "items": bucket.items,
        }));
    }

    let has_more = !session.cursors.is_empty() && session.round < MAX_CALENDAR_ROUNDS;
    let partial = !failed_scopes.is_empty();
    json!({
        "success": true,
        "todayKey": today_key,
        "days": days,
        "unscheduled": unscheduled,
        "undatedReleased": undated_released,
        "hasMore": has_more,
        "partial": partial,
        "partialError": if partial { partial_error_override } else { "" },
        "failedScopes": failed_scopes,
        "failedCount": failed_count,
        "totalLoaded": session.by_id.len(),
    })
}

pub async fn fetch_new_drama_calendar(client: &Client, options: &Value) -> Value {
    let force_refresh = options.get("forceRefresh").and_then(|v| v.as_bool()).unwrap_or(false);
    let load_more = options.get("loadMore").and_then(|v| v.as_bool()).unwrap_or(false);
    let target_raw = options.get("targetDateKey").and_then(|v| v.as_str()).unwrap_or("").trim();
    let norm_target_date = if NaiveDate::parse_from_str(target_raw, "%Y-%m-%d").is_ok() && target_raw.len() == 10 {
        target_raw
    } else {
        ""
    };

    let now_ms = chrono::Utc::now().timestamp_millis();
    let today_key = shanghai_parts(now_ms).date_key;
    let now_inst = Instant::now();

    let (is_fresh, active_sources, cur_cursors) = {
        let mut g = store().lock();
        if !force_refresh && !load_more && norm_target_date.is_empty() {
            if let Some(cache) = &g.calendar_cache {
                let is_partial = cache.data.get("partial").and_then(|v| v.as_bool()).unwrap_or(false);
                if !is_partial && cache.expires_at > now_inst {
                    return cache.data.clone();
                }
            }
        }
        let expired = g.calendar_session.as_ref().map(|s| s.expires_at <= now_inst).unwrap_or(true);
        let fresh = force_refresh || !load_more || expired;
        if fresh {
            let mut cursors = HashMap::new();
            for src in CALENDAR_SOURCES {
                cursors.insert(src.key.to_string(), Cursor { offset: 0, session_id: String::new(), page: 1 });
            }
            g.calendar_session = Some(CalendarSession {
                expires_at: now_inst + CACHE_TTL,
                round: 0,
                by_id: HashMap::new(),
                detail_map: HashMap::new(),
                cursors,
                order_ids: Vec::new(),
            });
            if force_refresh {
                g.calendar_cache = None;
            }
        } else if let Some(sess) = g.calendar_session.as_mut() {
            sess.expires_at = now_inst + CACHE_TTL;
            if sess.round >= MAX_CALENDAR_ROUNDS && sess.cursors.is_empty() {
                return build_calendar_payload(sess, now_ms, &[], 0, "");
            }
        }

        let sess = g.calendar_session.as_ref().unwrap();
        let remaining: Vec<CalendarSource> = CALENDAR_SOURCES
            .iter()
            .copied()
            .filter(|src| sess.cursors.contains_key(src.key))
            .collect();
        let active: Vec<CalendarSource> = if !fresh && !norm_target_date.is_empty() {
            let want_upcoming = norm_target_date > today_key.as_str();
            let preferred: Vec<CalendarSource> = remaining
                .iter()
                .copied()
                .filter(|src| matches!(src.kind, CalendarSourceKind::Upcoming) == want_upcoming)
                .collect();
            if preferred.is_empty() { remaining } else { preferred }
        } else {
            remaining
        };

        if active.is_empty() {
            return build_calendar_payload(sess, now_ms, &[], 0, "");
        }
        (fresh, active, sess.cursors.clone())
    };

    let list_deadline = Instant::now() + CALENDAR_LIST_TIMEOUT;
    let source_futs = active_sources.iter().copied().map(|src| {
        let start_cur = cur_cursors.get(src.key).cloned();
        let max_pages = if is_fresh { src.initial_pages } else { src.more_pages };
        fetch_calendar_source_pages(client, src, start_cur, max_pages, list_deadline)
    });
    let results = join_all(source_futs).await;

    let mut any_succeeded = false;
    let mut released_failed = 0usize;
    let mut upcoming_failed = 0usize;
    let mut failed_count = 0usize;
    let mut first_err: Option<String> = None;

    for res in &results {
        if !res.ok {
            if first_err.is_none() {
                first_err = res.error_msg.clone();
            }
            failed_count += 1;
            match res.source.kind {
                CalendarSourceKind::Released => released_failed += 1,
                CalendarSourceKind::Upcoming => upcoming_failed += 1,
            }
        } else {
            any_succeeded = true;
            if res.partial_error || res.timed_out {
                failed_count += 1;
                match res.source.kind {
                    CalendarSourceKind::Released => released_failed += 1,
                    CalendarSourceKind::Upcoming => upcoming_failed += 1,
                }
            }
        }
    }

    if is_fresh && !any_succeeded {
        let mut g = store().lock();
        g.calendar_session = None;
        return json!({
            "success": false,
            "error": first_err.unwrap_or_else(|| "上新日历加载失败，请重试".to_string()),
            "todayKey": today_key,
            "days": [],
            "unscheduled": [],
            "undatedReleased": [],
            "hasMore": false,
            "partial": false,
            "partialError": "",
            "failedScopes": [],
            "failedCount": 0,
            "totalLoaded": 0,
        });
    }

    if !is_fresh && !any_succeeded {
        let mut g = store().lock();
        g.calendar_cache = None;
        if let Some(sess) = &g.calendar_session {
            if !sess.by_id.is_empty() {
                let mut failed_scopes = Vec::new();
                if released_failed > 0 {
                    failed_scopes.push("released");
                }
                if upcoming_failed > 0 {
                    failed_scopes.push("upcoming");
                }
                let msg = resolve_calendar_partial_error(released_failed, upcoming_failed, false, true);
                return build_calendar_payload(sess, now_ms, &failed_scopes, failed_count, msg);
            }
        }
    }

    let new_ids: Vec<String> = {
        let mut g = store().lock();
        let Some(sess) = g.calendar_session.as_mut() else {
            return json!({ "success": false, "error": "上新日历会话已失效，请重试", "days": [], "todayKey": today_key });
        };
        for res in results {
            if !res.ok {
                continue;
            }
            match res.next_cursor {
                None => {
                    sess.cursors.remove(res.source.key);
                }
                Some(nc) => {
                    sess.cursors.insert(res.source.key.to_string(), nc);
                }
            }
            for (kind, genre, row) in res.rows {
                let id = val_id_str(row.get("series_id"));
                if !is_valid_series_id(&id) {
                    continue;
                }
                let ep_count = parse_integer(row.get("episode_cnt")).unwrap_or(0);
                let is_upcoming = matches!(kind, CalendarSourceKind::Upcoming) && ep_count == 0;

                if let Some(existing) = sess.by_id.get_mut(&id) {
                    let was_upcoming = existing.get("upcoming").and_then(|v| v.as_bool()).unwrap_or(false);
                    if was_upcoming && !is_upcoming {
                        if let Some(mut converted) = to_recommendation_card(&row, genre) {
                            if let (Some(dst), Some(src)) = (existing.as_object(), converted.as_object_mut()) {
                                let mut merged = dst.clone();
                                for (k, v) in src.iter() {
                                    merged.insert(k.clone(), v.clone());
                                }
                                merged.insert("upcoming".into(), json!(false));
                                *existing = Value::Object(merged);
                            }
                        }
                    }
                    continue;
                }

                let card = if is_upcoming {
                    to_reservation_card(&row, 0).map(|mut c| {
                        if let Some(obj) = c.as_object_mut() {
                            obj.insert("upcoming".into(), json!(true));
                        }
                        c
                    })
                } else {
                    to_recommendation_card(&row, if genre.is_empty() { "short_play" } else { genre }).map(|mut c| {
                        if let Some(obj) = c.as_object_mut() {
                            obj.insert("upcoming".into(), json!(false));
                        }
                        c
                    })
                };
                if let Some(c) = card {
                    sess.order_ids.push(id.clone());
                    sess.by_id.insert(id, c);
                }
            }
        }
        sess.round += 1;
        sess.order_ids
            .iter()
            .filter(|id| !sess.detail_map.contains_key(*id))
            .cloned()
            .collect()
    };

    let mut detail_failed = false;
    if !new_ids.is_empty() {
        match fetch_multi_detail_map(client, &new_ids).await {
            Ok((fetched, failed_chunks)) => {
                if failed_chunks > 0 {
                    detail_failed = true;
                    failed_count += failed_chunks;
                }
                let mut g = store().lock();
                if let Some(sess) = g.calendar_session.as_mut() {
                    sess.detail_map.extend(fetched);
                }
            }
            Err(_) => {
                detail_failed = true;
                failed_count += (new_ids.len() + MULTI_DETAIL_BATCH_SIZE - 1) / MULTI_DETAIL_BATCH_SIZE;
            }
        }
    }

    let mut failed_scopes = Vec::new();
    if released_failed > 0 {
        failed_scopes.push("released");
    }
    if upcoming_failed > 0 {
        failed_scopes.push("upcoming");
    }
    if detail_failed {
        failed_scopes.push("details");
    }
    let partial_msg = if failed_scopes.is_empty() {
        ""
    } else {
        resolve_calendar_partial_error(released_failed, upcoming_failed, detail_failed, false)
    };

    let mut g = store().lock();
    let Some(sess) = g.calendar_session.as_ref() else {
        return json!({ "success": false, "error": "上新日历会话已失效，请重试", "days": [], "todayKey": today_key });
    };
    let data = build_calendar_payload(sess, now_ms, &failed_scopes, failed_count, partial_msg);
    let partial = data.get("partial").and_then(|v| v.as_bool()).unwrap_or(false);
    let has_any = !data.get("days").and_then(|v| v.as_array()).map(|a| a.is_empty()).unwrap_or(true)
        || !data.get("unscheduled").and_then(|v| v.as_array()).map(|a| a.is_empty()).unwrap_or(true)
        || !data.get("undatedReleased").and_then(|v| v.as_array()).map(|a| a.is_empty()).unwrap_or(true);
    if !partial && has_any {
        g.calendar_cache = Some(CalendarCache {
            expires_at: Instant::now() + CACHE_TTL,
            data: data.clone(),
        });
    } else if partial {
        g.calendar_cache = None;
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::crypto_sign::md5_bytes;

    #[test]
    fn test_parse_secondary_metrics_and_timestamp_map() {
        let sample = json!({
            "series_id": "7400000000000000001",
            "title": "测试新剧",
            "play_cnt": 125000,
            "secondary_info_list": [
                { "content": "评分 8.7" },
                { "content": "3.2万收藏" },
                { "content": "1.5万次点赞" },
                { "content": "4.6万人预约" },
                { "content": "预计1月3日上线" }
            ],
            "sub_title_list": [
                { "content": "第2季" },
                { "content": "3921万热度" }
            ]
        });
        let m = parse_secondary_metrics(&sample);
        assert_eq!(m.rating, Some(8.7));
        assert_eq!(m.favorite_count, 32000);
        assert_eq!(m.like_count, 15000);
        assert_eq!(m.play_count, 125000);
        assert_eq!(m.reservation_text, "4.6万人预约");
        assert_eq!(m.schedule_text, "预计1月3日上线");
        assert_eq!(m.season_badge, "第2季");
        assert_eq!(m.heat, "3921万热度");

        assert_eq!(parse_app_timestamp_map(Some(&json!("1735526400"))), 1735526400000);
        assert_eq!(
            parse_app_timestamp_map(Some(&json!(r#"{"8662": 1735526400, "0": 1700000000}"#))),
            1735526400000
        );
    }

    #[test]
    fn test_shanghai_calendar_helpers_and_metadata_signing() {
        // 2026-12-30T01:00:00Z = 北京时间 2026-12-30 09:00 周三
        let ts_ms = 1798592400_000i64;
        let parts = shanghai_parts(ts_ms);
        assert_eq!(parts.date_key, "2026-12-30");
        assert_eq!(parts.md, "12/30");
        assert_eq!(parts.hm, "09:00");
        assert_eq!(parts.weekday, "周三");

        assert_eq!(shift_date_key("2026-12-30", 2), "2027-01-01");
        assert_eq!(parse_schedule_text_date_key("预计1月3日上线", "2026-12-30"), "2027-01-03");
        assert_eq!(parse_schedule_text_date_key("预计12月31日上架", "2026-12-30"), "2026-12-31");

        let body = br#"{"limit":12}"#;
        let (url, headers) = sign_metadata_request(CATEGORY_API, &[], Some(body)).unwrap();
        assert!(url.starts_with("https://api5-normal-sinfonlineb.fqnovel.com/reading/distribution/category/landpage/v/?"));
        assert_eq!(headers.get("x-ss-stub").map(String::as_str), Some(hex::encode_upper(md5_bytes(body)).as_str()));
        assert!(headers.contains_key("x-medusa"));
        assert!(headers.contains_key("x-gorgon"));
    }
}
