use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use regex::Regex;
use serde_json::{json, Map, Value};
use crate::sources::hongguo_web::normalize_cover_url;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSeasonTitle {
    pub base: String,
    pub season: i64,
    pub explicit: bool,
    pub invalid: bool,
}

pub fn total_episodes(series: &Value) -> i64 {
    let t = series.get("total").and_then(|v| v.as_i64()).unwrap_or(0);
    let ec = series.get("episode_count").and_then(|v| v.as_i64()).unwrap_or(0);
    let len = series
        .get("episodes")
        .and_then(|v| v.as_array())
        .map(|a| a.len() as i64)
        .unwrap_or(0);
    t.max(ec).max(len)
}

pub fn source_of(id: &str) -> Option<&'static str> {
    if (6..=30).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit()) {
        return Some("hongguo");
    }
    if id.starts_with("xifan:") && id.split(':').count() == 3 {
        return Some("xifan");
    }
    if let Some(rest) = id.strip_prefix("hema:") {
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            return Some("hema");
        }
    }
    None
}

fn normalize_title_for_season(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    for ch in title.chars() {
        let mapped = match ch {
            '\u{3000}' => ' ',
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(ch as u32 - 0xfee0).unwrap_or(ch),
            _ => ch,
        };
        if !mapped.is_whitespace() {
            for lc in mapped.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

fn strip_season_separator(value: &str) -> String {
    value
        .trim_end_matches(|c: char| matches!(c, ':' | '：' | '-' | '—' | '·' | '/' | '_' | '、' | ',' | '，'))
        .to_string()
}

fn parse_chinese_or_ascii_season(raw: &str) -> Option<i64> {
    if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
        return raw.parse::<i64>().ok();
    }
    let digit_val = |c: char| -> Option<i64> {
        match c {
            '零' | '〇' => Some(0),
            '一' => Some(1),
            '二' | '两' => Some(2),
            '三' => Some(3),
            '四' => Some(4),
            '五' => Some(5),
            '六' => Some(6),
            '七' => Some(7),
            '八' => Some(8),
            '九' => Some(9),
            _ => None,
        }
    };
    if raw.contains('十') || raw.contains('百') {
        let mut n = 0i64;
        let mut digit = 0i64;
        for ch in raw.chars() {
            if ch == '十' {
                n += (if digit == 0 { 1 } else { digit }) * 10;
                digit = 0;
            } else if ch == '百' {
                n += (if digit == 0 { 1 } else { digit }) * 100;
                digit = 0;
            } else {
                digit = digit_val(ch)?;
            }
        }
        Some(n + digit)
    } else {
        let mut buf = String::new();
        for ch in raw.chars() {
            let d = digit_val(ch)?;
            buf.push_str(&d.to_string());
        }
        buf.parse::<i64>().ok()
    }
}

pub fn season_title(title: &str) -> ParsedSeasonTitle {
    static SEASON_RE: OnceLock<Regex> = OnceLock::new();
    let text = normalize_title_for_season(title);
    let re = SEASON_RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(.*?)(?:(?:第)?([一二三四五六七八九十百零〇两\d]+)[季部]|[（(](?:第)?([一二三四五六七八九十百零〇两\d]+)(?:[季部])?[）)]|season(\d+))$"
        ).unwrap()
    });
    let Some(cap) = re.captures(&text) else {
        return ParsedSeasonTitle {
            base: strip_season_separator(&text),
            season: 1,
            explicit: false,
            invalid: false,
        };
    };
    let prefix = cap.get(1).map(|m| m.as_str()).unwrap_or("");
    let raw_val = cap
        .get(2)
        .or_else(|| cap.get(3))
        .or_else(|| cap.get(4))
        .map(|m| m.as_str())
        .unwrap_or("");
    let season = parse_chinese_or_ascii_season(raw_val).unwrap_or(0);
    if cap.get(3).is_some() && season > 99 {
        return ParsedSeasonTitle {
            base: strip_season_separator(&text),
            season: 1,
            explicit: false,
            invalid: false,
        };
    }
    if season < 1 {
        return ParsedSeasonTitle {
            base: strip_season_separator(&text),
            season: 1,
            explicit: false,
            invalid: true,
        };
    }
    ParsedSeasonTitle {
        base: strip_season_separator(prefix),
        season,
        explicit: true,
        invalid: false,
    }
}

pub fn family_key(series_id: &str, series_title: &str) -> String {
    let parsed = season_title(series_title);
    let Some(src) = source_of(series_id) else {
        return String::new();
    };
    if parsed.base.is_empty() || parsed.invalid {
        return String::new();
    }
    format!("{}\0{}", src, parsed.base)
}

pub fn season_of(series_title: &str) -> i64 {
    let parsed = season_title(series_title);
    if parsed.invalid { 0 } else { parsed.season }
}

pub fn sequel_keyword(series_title: &str) -> String {
    season_title(series_title).base
}

pub fn find_sequels(series_id: &str, series_title: &str, candidates: &[Value], after_season: i64) -> Vec<Value> {
    let current = season_title(series_title);
    let Some(source) = source_of(series_id) else {
        return Vec::new();
    };
    if current.base.is_empty() || current.invalid {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    seen.insert(series_id.to_string());
    let mut matched: Vec<(i64, String, String)> = Vec::new();
    let threshold = current.season.max(after_season);

    for cand in candidates {
        let id = cand.get("series_id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let title = cand.get("series_title").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if id.is_empty() || title.is_empty() || seen.contains(&id) || source_of(&id) != Some(source) {
            continue;
        }
        let next = season_title(&title);
        if !next.explicit || next.invalid || next.base != current.base || next.season <= threshold {
            continue;
        }
        seen.insert(id.clone());
        matched.push((next.season, id, title));
    }
    matched.sort_by(|a, b| a.0.cmp(&b.0));
    matched
        .into_iter()
        .take(10)
        .map(|(_, id, title)| json!({ "series_id": id, "series_title": title }))
        .collect()
}

/// 查找上一季（按季号降序返回，同时判断是否已在第 1 季）。
pub fn find_prequels(series_id: &str, series_title: &str, candidates: &[Value]) -> (Vec<Value>, bool) {
    let current = season_title(series_title);
    let Some(source) = source_of(series_id) else {
        return (Vec::new(), false);
    };
    if current.base.is_empty() || current.invalid {
        return (Vec::new(), false);
    }
    if current.season <= 1 {
        return (Vec::new(), true);
    }
    let mut seen = HashSet::new();
    seen.insert(series_id.to_string());
    let mut matched: Vec<(i64, String, String)> = Vec::new();
    for cand in candidates {
        let id = cand.get("series_id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let title = cand.get("series_title").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if id.is_empty() || title.is_empty() || seen.contains(&id) || source_of(&id) != Some(source) {
            continue;
        }
        let prev = season_title(&title);
        if prev.invalid || prev.base != current.base || prev.season >= current.season {
            continue;
        }
        seen.insert(id.clone());
        matched.push((prev.season, id, title));
    }
    matched.sort_by(|a, b| b.0.cmp(&a.0));
    let items = matched
        .into_iter()
        .take(10)
        .map(|(_, id, title)| json!({ "series_id": id, "series_title": title }))
        .collect();
    (items, false)
}

fn normalize_for_similarity(title: &str) -> String {
    let mut stripped = String::with_capacity(title.len());
    let mut in_num = false;
    for ch in title.chars() {
        let is_num = matches!(ch, '零' | '〇' | '一' | '二' | '三' | '四' | '五' | '六' | '七' | '八' | '九' | '十' | '百' | '两')
            || ch.is_ascii_digit();
        if is_num {
            if !in_num {
                stripped.push('#');
                in_num = true;
            }
            continue;
        }
        in_num = false;
        if ch.is_alphanumeric() {
            stripped.push(ch);
        }
    }
    stripped
}

fn similar_titles(left: &str, right: &str) -> bool {
    let a: Vec<char> = left.chars().collect();
    let b: Vec<char> = right.chars().collect();
    let length = a.len().max(b.len());
    let limit = 2usize.min(length / 5);
    if a.len().min(b.len()) < 4 || length > 200 || a.len().abs_diff(b.len()) > limit {
        return false;
    }
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut current = Vec::with_capacity(b.len() + 1);
        current.push(i);
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let val = (current[j - 1] + 1).min(previous[j] + 1).min(previous[j - 1] + cost);
            current.push(val);
        }
        if current.iter().copied().min().unwrap_or(usize::MAX) > limit {
            return false;
        }
        previous = current;
    }
    previous[b.len()] <= limit
}

pub fn find_similar_series(series_id: &str, series_title: &str, candidates: &[Value]) -> Vec<Value> {
    let current = season_title(series_title);
    let family = family_key(series_id, series_title);
    if family.is_empty() {
        return Vec::new();
    }
    let Some(source) = source_of(series_id) else {
        return Vec::new();
    };
    let norm_base = normalize_for_similarity(&current.base);
    let mut seen = HashSet::new();
    seen.insert(series_id.to_string());
    let mut results = Vec::new();

    for cand in candidates {
        let id = cand.get("series_id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let title = cand.get("series_title").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if id.is_empty() || title.is_empty() || seen.contains(&id) || source_of(&id) != Some(source) {
            continue;
        }
        let next = season_title(&title);
        if next.invalid || family_key(&id, &title) == family {
            continue;
        }
        if !similar_titles(&norm_base, &normalize_for_similarity(&next.base)) {
            continue;
        }
        seen.insert(id.clone());
        results.push(json!({ "series_id": id, "series_title": title }));
        if results.len() >= 5 {
            break;
        }
    }
    results
}

pub fn record_playback(
    previous: Option<&Value>,
    series: Option<&Value>,
    vid_index: i64,
    current_time: f64,
    now_ms: i64,
    metadata: Option<&Value>,
) -> Value {
    let mut obj = previous
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    let series_total = series.map(total_episodes).unwrap_or(0);
    let baseline = obj
        .get("knownTotal")
        .and_then(|v| v.as_i64())
        .unwrap_or(series_total);

    let meta = metadata.and_then(|v| v.as_object());
    let duration = meta
        .and_then(|m| m.get("duration"))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let ended = meta.and_then(|m| m.get("ended")).and_then(|v| v.as_bool()) == Some(true);
    let completed = ended
        && duration.is_finite()
        && duration > 0.0
        && current_time >= duration - 1.0_f64.min(duration * 0.01)
        && current_time <= duration + 1.0
        && vid_index == series_total.max(baseline);

    if completed {
        let prev_comp = obj.get("completedEpisode").and_then(|v| v.as_i64()).unwrap_or(0);
        obj.insert("completedEpisode".into(), json!(prev_comp.max(vid_index)));
    }

    if let Some(m) = meta {
        for k in ["vid", "duration", "ended"] {
            if let Some(val) = m.get(k) {
                obj.insert(k.into(), val.clone());
            }
        }
    }

    if let Some(s) = series {
        if let Some(sid) = s.get("series_id").and_then(|v| v.as_str()).filter(|id| !id.is_empty()) {
            obj.entry("series_id").or_insert_with(|| json!(sid));
        }
        if let Some(t) = s.get("series_title").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            obj.insert("series_title".into(), json!(t));
        }
        if let Some(c) = s.get("cover").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            obj.insert("cover".into(), json!(normalize_cover_url(c)));
        }
        for k in ["rating", "heat", "favorite_count", "play_count"] {
            if let Some(val) = s.get(k).filter(|v| !v.is_null()) {
                obj.insert(k.into(), val.clone());
            }
        }
        if series_total > 0 {
            obj.insert("total".into(), json!(series_total));
        }
    }

    obj.insert("vid_index".into(), json!(vid_index));
    obj.insert("currentTime".into(), json!(current_time));
    obj.insert("position".into(), json!(current_time));
    obj.insert("updatedAt".into(), json!(now_ms));
    obj.insert("updated_at".into(), json!(now_ms));
    obj.insert("watched".into(), json!(true));
    obj.insert("knownTotal".into(), json!(baseline));
    if !obj.contains_key("acknowledgedTotal") {
        obj.insert("acknowledgedTotal".into(), json!(baseline));
    }
    Value::Object(obj)
}

pub fn apply_episode_update(previous: &Value, old_series: Option<&Value>, fresh_series: &Value, now_ms: i64) -> Value {
    let mut obj = previous.as_object().cloned().unwrap_or_default();
    let old_total = old_series.map(total_episodes).unwrap_or(0);
    let baseline = obj.get("knownTotal").and_then(|v| v.as_i64()).unwrap_or(0).max(old_total);
    let fresh_total = total_episodes(fresh_series);
    let known_total = baseline.max(fresh_total);
    let acknowledged_total = obj.get("acknowledgedTotal").and_then(|v| v.as_i64()).unwrap_or(baseline);
    let unread_episodes = (known_total - acknowledged_total).max(0);

    if let Some(t) = fresh_series.get("series_title").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        obj.insert("series_title".into(), json!(t));
    }
    if let Some(c) = fresh_series.get("cover").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        obj.insert("cover".into(), json!(normalize_cover_url(c)));
    }
    if fresh_total > 0 {
        obj.insert("total".into(), json!(known_total));
    }
    obj.insert("knownTotal".into(), json!(known_total));
    obj.insert("acknowledgedTotal".into(), json!(acknowledged_total));
    obj.insert("unreadEpisodes".into(), json!(unread_episodes));
    obj.insert("lastCheckedAt".into(), json!(now_ms));
    obj.insert("lastEpisodeCheckError".into(), json!(""));
    let sequel_err = obj.get("lastSequelCheckError").and_then(|v| v.as_str()).unwrap_or("").to_string();
    obj.insert("lastCheckError".into(), json!(sequel_err));
    Value::Object(obj)
}

pub fn acknowledge_updates(previous: &Value, snapshot: Option<&Value>) -> Value {
    let mut obj = previous.as_object().cloned().unwrap_or_default();
    let known_total = obj.get("knownTotal").and_then(|v| v.as_i64()).unwrap_or(0);
    let visible_total = snapshot
        .and_then(|s| s.get("total"))
        .and_then(|v| v.as_i64())
        .unwrap_or(known_total);
    let prev_ack = obj.get("acknowledgedTotal").and_then(|v| v.as_i64()).unwrap_or(0);
    let acknowledged_total = prev_ack.max(known_total.min(visible_total));

    let known_ids: HashSet<String> = obj
        .get("sequels")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.get("series_id").and_then(|s| s.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let visible_ids: Vec<String> = snapshot
        .and_then(|s| s.get("sequelIds"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_else(|| known_ids.iter().cloned().collect());

    let mut seen: Vec<String> = obj
        .get("seenSequelIds")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    for id in visible_ids {
        if known_ids.contains(&id) && !seen.contains(&id) {
            seen.push(id);
        }
    }

    obj.insert("acknowledgedTotal".into(), json!(acknowledged_total));
    obj.insert("unreadEpisodes".into(), json!((known_total - acknowledged_total).max(0)));
    obj.insert("seenSequelIds".into(), json!(seen));
    Value::Object(obj)
}

pub fn build_history_rows(series_map: &HashMap<String, Value>, progress_rows: &[Value], show_sequels: bool) -> Vec<Value> {
    let mut watched_items: Vec<(&Value, Option<&Value>, String, String, String, i64, f64, i64)> = Vec::new();
    let mut watched_series_candidates: Vec<Value> = Vec::new();
    let mut latest_by_family: HashMap<String, i64> = HashMap::new();

    for rec in progress_rows {
        let sid = rec.get("series_id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let vid_index = rec.get("vid_index").and_then(|v| v.as_i64()).unwrap_or(0);
        let updated_at = rec
            .get("updatedAt")
            .or_else(|| rec.get("updated_at"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let current_time = rec
            .get("currentTime")
            .or_else(|| rec.get("position"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let watched_flag = rec.get("watched").and_then(|v| v.as_bool()).unwrap_or(false);
        if sid.is_empty() || vid_index <= 0 || updated_at <= 0 || (!watched_flag && current_time <= 0.0 && vid_index < 1) {
            continue;
        }

        let series_opt = series_map.get(&sid);
        let title = series_opt
            .and_then(|s| s.get("series_title").and_then(|v| v.as_str()))
            .filter(|s| !s.trim().is_empty())
            .or_else(|| rec.get("series_title").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()))
            .unwrap_or("未命名短剧")
            .to_string();
        let raw_cover = series_opt
            .and_then(|s| s.get("cover").and_then(|v| v.as_str()))
            .filter(|s| !s.trim().is_empty())
            .or_else(|| rec.get("cover").and_then(|v| v.as_str()))
            .unwrap_or("");
        let cover = normalize_cover_url(raw_cover);

        let fam = family_key(&sid, &title);
        if !fam.is_empty() {
            let s = season_of(&title);
            latest_by_family
                .entry(fam)
                .and_modify(|cur| *cur = (*cur).max(s))
                .or_insert(s);
        }
        watched_series_candidates.push(json!({ "series_id": sid, "series_title": title }));
        watched_items.push((rec, series_opt, sid, title, cover, vid_index, current_time, updated_at));
    }

    let mut out: Vec<Value> = watched_items
        .into_iter()
        .map(|(rec, series_opt, sid, title, cover, vid_index, current_time, updated_at)| {
            let family = family_key(&sid, &title);
            let season = season_of(&title);
            let max_season = latest_by_family.get(&family).copied().unwrap_or(0);

            let sequels = if show_sequels {
                if let Some(arr) = rec.get("sequels").and_then(|v| v.as_array()) {
                    find_sequels(&sid, &title, arr, max_season)
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };

            let confirmed_ids: HashSet<String> = sequels
                .iter()
                .filter_map(|x| x.get("series_id").and_then(|v| v.as_str()).map(String::from))
                .collect();
            let seen_sequels: HashSet<String> = rec
                .get("seenSequelIds")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let unread_sequel_ids: Vec<String> = sequels
                .iter()
                .filter_map(|c| c.get("series_id").and_then(|v| v.as_str()))
                .filter(|id| !seen_sequels.contains(*id))
                .map(String::from)
                .collect();

            let similar_series = if show_sequels {
                let mut combined = Vec::new();
                if let Some(arr) = rec.get("similarSeries").and_then(|v| v.as_array()) {
                    combined.extend(arr.iter().cloned());
                }
                combined.extend(watched_series_candidates.iter().cloned());
                find_similar_series(&sid, &title, &combined)
                    .into_iter()
                    .filter(|c| {
                        let cid = c.get("series_id").and_then(|v| v.as_str()).unwrap_or("");
                        !confirmed_ids.contains(cid)
                    })
                    .collect::<Vec<Value>>()
            } else {
                Vec::new()
            };

            let s_total = series_opt.map(total_episodes).unwrap_or(0);
            let known_total = rec.get("knownTotal").and_then(|v| v.as_i64()).unwrap_or(0);
            let rec_total = rec.get("total").and_then(|v| v.as_i64()).unwrap_or(0);
            let total = s_total.max(known_total).max(rec_total);
            let completed_ep = rec.get("completedEpisode").and_then(|v| v.as_i64()).unwrap_or(0);
            let completed = total > 0 && completed_ep >= total;
            let unread_episodes = rec.get("unreadEpisodes").and_then(|v| v.as_i64()).unwrap_or(0);
            let has_updates = unread_episodes > 0 || !unread_sequel_ids.is_empty();

            let mut row = Map::new();
            row.insert("series_id".into(), json!(sid));
            row.insert("series_title".into(), json!(title));
            row.insert("cover".into(), json!(cover));
            row.insert("total".into(), json!(total));
            row.insert("completed".into(), json!(completed));
            row.insert("vid_index".into(), json!(vid_index));
            row.insert("currentTime".into(), json!(current_time));
            row.insert("updatedAt".into(), json!(updated_at));
            row.insert("unreadEpisodes".into(), json!(unread_episodes));
            row.insert("sequels".into(), json!(sequels));
            row.insert("unreadSequelIds".into(), json!(unread_sequel_ids));
            row.insert("similarSeries".into(), json!(similar_series));
            row.insert("hasUpdates".into(), json!(has_updates));
            row.insert("family".into(), json!(family));
            row.insert("season".into(), json!(season));
            row.insert("isLatestSeason".into(), json!(!row["family"].as_str().unwrap_or("").is_empty() && season == max_season));
            row.insert("hasHigherSeason".into(), json!(!row["family"].as_str().unwrap_or("").is_empty() && season < max_season));
            row.insert("lastCheckedAt".into(), json!(rec.get("lastCheckedAt").and_then(|v| v.as_i64()).unwrap_or(0)));
            row.insert("lastCheckError".into(), json!(rec.get("lastCheckError").and_then(|v| v.as_str()).unwrap_or("")));
            row.insert("lastEpisodeCheckError".into(), json!(rec.get("lastEpisodeCheckError").and_then(|v| v.as_str()).unwrap_or("")));
            row.insert("lastSequelCheckError".into(), json!(rec.get("lastSequelCheckError").and_then(|v| v.as_str()).unwrap_or("")));

            for k in ["rating", "heat", "favorite_count", "play_count"] {
                if let Some(v) = series_opt.and_then(|s| s.get(k)).or_else(|| rec.get(k)).filter(|v| !v.is_null()) {
                    row.insert(k.into(), v.clone());
                }
            }
            Value::Object(row)
        })
        .collect();

    out.sort_by(|a, b| {
        let ta = a.get("updatedAt").and_then(|v| v.as_i64()).unwrap_or(0);
        let tb = b.get("updatedAt").and_then(|v| v.as_i64()).unwrap_or(0);
        tb.cmp(&ta)
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_season_title_and_family_grouping() {
        let p1 = season_title("大宋逍遥王家妻李清照第二季");
        assert_eq!(p1.base, "大宋逍遥王家妻李清照");
        assert_eq!(p1.season, 2);
        assert!(p1.explicit);

        let p2 = season_title("持械入宋：第十二季");
        assert_eq!(p2.base, "持械入宋");
        assert_eq!(p2.season, 12);

        let p3 = season_title("短剧 Season 3");
        assert_eq!(p3.base, "短剧");
        assert_eq!(p3.season, 3);
    }

    #[test]
    fn test_record_playback_build_rows_and_preserve_order() {
        let mut series_map = HashMap::new();
        series_map.insert(
            "7400000000000000001".to_string(),
            json!({
                "series_id": "7400000000000000001",
                "series_title": "持械入宋：第十二季",
                "cover": "https://p3-reading-sign.fqnovelpic.com/novel-pic/abc~tplv-resize:225:0.heic",
                "total": 142
            }),
        );

        let prev = json!({
            "knownTotal": 142,
            "acknowledgedTotal": 142,
            "lastCheckedAt": 1700000000000i64
        });
        let saved = record_playback(
            Some(&prev),
            series_map.get("7400000000000000001"),
            142,
            59.8,
            1798596060000i64,
            Some(&json!({ "duration": 60.0, "ended": true })),
        );
        assert_eq!(saved.get("completedEpisode").and_then(|v| v.as_i64()), Some(142));
        assert_eq!(saved.get("currentTime").and_then(|v| v.as_f64()), Some(59.8));

        let fresh = json!({
            "series_id": "7400000000000000001",
            "series_title": "持械入宋：第十二季",
            "cover": "https://p3-novel.byteimg.com/novel-pic/abc~tplv-shrink:640:0.image",
            "total": 145
        });
        let updated = apply_episode_update(&saved, series_map.get("7400000000000000001"), &fresh, 1798596100000);
        assert_eq!(updated.get("updatedAt").and_then(|v| v.as_i64()), Some(1798596060000));
        assert_eq!(updated.get("unreadEpisodes").and_then(|v| v.as_i64()), Some(3));

        let rows = build_history_rows(&series_map, &[updated.clone()], true);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("series_title").and_then(|v| v.as_str()), Some("持械入宋：第十二季"));
        assert_eq!(rows[0].get("total").and_then(|v| v.as_i64()), Some(145));
        assert_eq!(rows[0].get("unreadEpisodes").and_then(|v| v.as_i64()), Some(3));
        assert_eq!(
            rows[0].get("cover").and_then(|v| v.as_str()),
            Some("https://p3-novel.byteimg.com/novel-pic/abc~tplv-shrink:640:0.image")
        );

        let acked = acknowledge_updates(&updated, Some(&json!({ "total": 145, "sequelIds": [] })));
        assert_eq!(acked.get("unreadEpisodes").and_then(|v| v.as_i64()), Some(0));
        assert_eq!(acked.get("updatedAt").and_then(|v| v.as_i64()), Some(1798596060000));
    }

    #[test]
    fn find_prequels_identifies_first_season_and_orders_descending() {
        let candidates = vec![
            json!({ "series_id": "7400000000000000001", "series_title": "大宋逍遥王家妻李清照" }),
            json!({ "series_id": "7400000000000000002", "series_title": "大宋逍遥王家妻李清照第二季" }),
            json!({ "series_id": "7400000000000000003", "series_title": "大宋逍遥王家妻李清照第三季" }),
            json!({ "series_id": "7400000000000000004", "series_title": "大宋逍遥王家妻李清照第四季" }),
        ];
        let (prevs, at_first) = find_prequels("7400000000000000003", "大宋逍遥王家妻李清照第三季", &candidates);
        assert!(!at_first);
        assert_eq!(prevs.len(), 2);
        assert_eq!(prevs[0]["series_id"], "7400000000000000002");
        assert_eq!(prevs[1]["series_id"], "7400000000000000001");

        let (empty, is_first) = find_prequels("7400000000000000001", "大宋逍遥王家妻李清照", &candidates);
        assert!(is_first);
        assert!(empty.is_empty());
    }
}
