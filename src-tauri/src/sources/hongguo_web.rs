use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use regex::Regex;
use reqwest::Client;
use serde_json::{json, Value};
use url::Url;
use crate::util::is_public_media_url;

pub const SITE_ORIGIN: &str = "https://hongguoduanju.com";
pub const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36";

static CATALOG_CACHE: Mutex<Option<HashMap<String, (Instant, Value)>>> = Mutex::new(None);

pub fn normalize_cover_url(raw: &str) -> String {
    let cleaned = raw
        .trim()
        .replace("\\u002F", "/")
        .replace("\\/", "/")
        .replace("\\u0026", "&")
        .replace("&amp;", "&");
    if cleaned.is_empty() {
        return String::new();
    }
    let text = if cleaned.starts_with("//") {
        format!("https:{}", cleaned)
    } else {
        cleaned
    };
    let Ok(mut u) = Url::parse(&text) else {
        return String::new();
    };
    let _ = u.set_username("");
    let _ = u.set_password(None);
    if !matches!(u.scheme(), "http" | "https") || !is_public_media_url(u.as_str()) {
        return String::new();
    }
    let host = u
        .host_str()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let path = u.path();
    let is_heic = path.to_ascii_lowercase().ends_with(".heic");
    let is_known_host = host == "fqnovelpic.com"
        || host.ends_with(".fqnovelpic.com")
        || host == "byteimg.com"
        || host.ends_with(".byteimg.com");
    let is_novel_pic = is_known_host && path.starts_with("/novel-pic/") && path.contains('~');
    let is_signed_reading_host = host.ends_with("-reading-sign.fqnovelpic.com");
    if is_novel_pic && (is_heic || is_signed_reading_host) {
        let base_path = path.split('~').next().unwrap_or(path);
        return format!("https://p3-novel.byteimg.com{}~tplv-shrink:640:0.image", base_path);
    }
    if is_heic {
        return String::new();
    }
    if is_known_host && u.scheme() == "http" {
        let _ = u.set_scheme("https");
    }
    u.to_string()
}

pub fn decode_html_entities(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&#34;", "\"")
        .replace("&apos;", "'")
        .replace("&#039;", "'")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// 从官网 HTML 提取 window._ROUTER_DATA = { ... }（括号匹配，绝不执行脚本）。
pub fn read_router_data(html: &str) -> anyhow::Result<Value> {
    static ROUTER_DATA_RE: OnceLock<Regex> = OnceLock::new();
    let re = ROUTER_DATA_RE.get_or_init(|| Regex::new(r"(?:window\.)?_ROUTER_DATA\s*=\s*\{").unwrap());
    let m = re.find(html).ok_or_else(|| anyhow::anyhow!("来源页面未返回目录数据，请重试"))?;
    let start = m.end() - 1;
    let bytes = html.as_bytes();
    let mut depth = 0i32;
    let mut quoted = false;
    let mut escaped = false;
    for (idx, &b) in bytes[start..].iter().enumerate() {
        if quoted {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                quoted = false;
            }
        } else if b == b'"' {
            quoted = true;
        } else if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth -= 1;
            if depth == 0 {
                let slice = &html[start..=start + idx];
                return Ok(serde_json::from_str(slice)?);
            }
        }
    }
    anyhow::bail!("来源目录数据不完整，请重试")
}

async fn fetch_site_html(client: &Client, url: &str) -> anyhow::Result<String> {
    let resp = client
        .get(url)
        .header("User-Agent", WEB_UA)
        .header("Referer", format!("{}/", SITE_ORIGIN))
        .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
        .header("Accept-Language", "zh-CN,zh;q=0.9")
        .timeout(Duration::from_secs(12))
        .send()
        .await?;
    if !resp.status().is_success() {
        anyhow::bail!("官网请求失败: HTTP {}", resp.status());
    }
    Ok(resp.text().await?)
}

fn public_metadata(item: &Value) -> (String, String, Option<i64>) {
    let ep_label = item
        .get("episode_right_text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .chars()
        .take(80)
        .collect::<String>();
    let completion = if ep_label.contains("完结") || (ep_label.starts_with('全') && ep_label.ends_with('集')) {
        "completed"
    } else if ep_label.contains("连载") || ep_label.contains("更新至") {
        "ongoing"
    } else {
        "unknown"
    };
    let ts = item.get("first_visible_time").and_then(|v| v.as_i64()).map(|raw| {
        if raw < 1_000_000_000_000 { raw * 1000 } else { raw }
    });
    (ep_label, completion.to_string(), ts)
}

pub fn browse_categories() -> Value {
    json!([
        { "slug": "real-drama", "label": "真人短剧" },
        { "slug": "comic-drama", "label": "漫剧" },
        { "slug": "ai-drama", "label": "AI短剧" },
        { "slug": "hot-drama", "label": "热播总榜", "group": "rank" },
        { "slug": "new-drama-rank", "label": "新剧榜", "group": "rank" },
        { "slug": "hot-real-drama", "label": "真人热播", "group": "rank" },
        { "slug": "hot-comic-drama", "label": "漫剧热播", "group": "rank" },
        { "slug": "hot-ai-drama", "label": "AI热播", "group": "rank" },
    ])
}

pub async fn browse_list(client: &Client, category: &str, genre: &str, page: i64, force_refresh: bool) -> Value {
    let cat = if category.is_empty() { "real-drama" } else { category };
    let pg = page.max(1);
    let cache_key = format!("hg:{}:{}:{}", cat, genre, pg);

    if !force_refresh {
        if let Ok(guard) = CATALOG_CACHE.lock() {
            if let Some(map) = guard.as_ref() {
                if let Some((exp, val)) = map.get(&cache_key) {
                    if *exp > Instant::now() {
                        return val.clone();
                    }
                }
            }
        }
    }

    let rank_path = match cat {
        "hot-drama" => Some("hot-drama"),
        "new-drama-rank" | "new-drama" => Some("new-drama"),
        "hot-real-drama" => Some("hot-real-drama"),
        "hot-comic-drama" => Some("hot-comic-drama"),
        "hot-ai-drama" => Some("hot-ai-drama"),
        _ => None,
    };

    let res = if let Some(rp) = rank_path {
        let url = if pg > 1 {
            format!("{}/rank/{}?page={}", SITE_ORIGIN, rp, pg)
        } else {
            format!("{}/rank/{}", SITE_ORIGIN, rp)
        };
        match fetch_site_html(client, &url).await.and_then(|h| parse_ranking(&h, rp, pg, &url)) {
            Ok(v) => v,
            Err(e) => return json!({ "success": false, "error": e.to_string() }),
        }
    } else {
        let mut url = format!("{}/category/{}", SITE_ORIGIN, cat);
        if !genre.is_empty() && genre != "all" {
            url.push('/');
            url.push_str(&urlencoding_simple(genre));
        }
        let mut qs = Vec::new();
        if pg > 1 {
            qs.push(format!("page={}", pg));
        }
        if !qs.is_empty() {
            url.push('?');
            url.push_str(&qs.join("&"));
        }
        match fetch_site_html(client, &url).await.and_then(|h| parse_catalog(&h, cat, pg, &url)) {
            Ok(v) => v,
            Err(e) => return json!({ "success": false, "error": e.to_string() }),
        }
    };

    if let Ok(mut guard) = CATALOG_CACHE.lock() {
        let map = guard.get_or_insert_with(HashMap::new);
        if map.len() > 64 {
            map.clear();
        }
        map.insert(cache_key, (Instant::now() + Duration::from_secs(120), res.clone()));
    }
    res
}

fn urlencoding_simple(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
                (b as char).to_string()
            } else {
                format!("%{:02X}", b)
            }
        })
        .collect()
}

fn parse_catalog(html: &str, category: &str, page: i64, source_url: &str) -> anyhow::Result<Value> {
    let router = read_router_data(html)?;
    let loader = router.get("loaderData").and_then(|v| v.as_object()).ok_or_else(|| anyhow::anyhow!("目录数据异常"))?;
    let data = loader
        .values()
        .find(|v| v.get("categoryRoute").and_then(|c| c.get("contentType")).and_then(|s| s.as_str()) == Some(category))
        .ok_or_else(|| anyhow::anyhow!("来源目录暂不可用，请重试"))?;
    if data.get("isSuccess").and_then(|v| v.as_bool()) == Some(false) {
        anyhow::bail!("来源目录暂不可用");
    }
    let list = data.get("recommendList").and_then(|v| v.as_array()).ok_or_else(|| anyhow::anyhow!("来源目录为空"))?;
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    for item in list {
        let sid = item.get("series_id").and_then(|v| v.as_str()).unwrap_or("");
        let title = item.get("series_name").and_then(|v| v.as_str()).unwrap_or("").trim();
        if sid.len() < 6 || !sid.bytes().all(|b| b.is_ascii_digit()) || title.is_empty() || !seen.insert(sid.to_string()) {
            continue;
        }
        let cover = normalize_cover_url(item.get("series_cover").and_then(|v| v.as_str()).unwrap_or(""));
        let ep_cnt = item.get("episode_cnt").and_then(|v| v.as_i64()).unwrap_or(0);
        let tags: Vec<String> = item
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).take(4).collect())
            .unwrap_or_default();
        let (ep_label, comp, pub_at) = public_metadata(item);
        results.push(json!({
            "series_id": sid,
            "series_title": title,
            "cover": cover,
            "episode_count": ep_cnt,
            "tags": tags,
            "episode_label": ep_label,
            "completion_status": comp,
            "published_at": pub_at,
            "source": "hongguo",
            "url": format!("{}/detail?series_id={}", SITE_ORIGIN, sid),
        }));
    }

    let mut genres = Vec::new();
    if let Some(rows) = data.get("selectorList").and_then(|v| v.as_array()) {
        for row in rows {
            if let Some(items) = row.get("items").and_then(|v| v.as_array()) {
                for it in items {
                    if let (Some(slug), Some(label)) = (
                        it.get("selector_item_id").and_then(|v| v.as_str()),
                        it.get("show_name").and_then(|v| v.as_str()),
                    ) {
                        genres.push(json!({ "slug": slug, "label": label }));
                    }
                }
            }
        }
    }

    let pag = data.get("pagination").cloned().unwrap_or(Value::Null);
    let cur_pg = pag.get("pageNum").and_then(|v| v.as_i64()).unwrap_or(page);
    let total_pg = pag.get("totalPages").and_then(|v| v.as_i64()).unwrap_or(cur_pg);
    let total = pag.get("total").and_then(|v| v.as_i64()).unwrap_or(0);
    let has_more = cur_pg < total_pg;
    Ok(json!({
        "success": true,
        "results": results,
        "page": cur_pg,
        "total": total,
        "totalPages": total_pg,
        "hasMore": has_more,
        "nextPage": if has_more { Value::from(cur_pg + 1) } else { Value::Null },
        "genres": genres,
        "pageTitle": data.get("seo").and_then(|s| s.get("title")).and_then(|v| v.as_str()).unwrap_or("红果短剧"),
        "sourceUrl": source_url,
    }))
}

fn parse_ranking(html: &str, category: &str, page: i64, source_url: &str) -> anyhow::Result<Value> {
    let mut data: Option<Value> = None;
    let script_re = Regex::new(r#"(?is)<script\b([^>]*)>"#).unwrap();
    let args_re = Regex::new(r#"data-fn-args=(?:"([^"]*)"|'([^']*)')"#).unwrap();
    let target_key = format!("rank_{}/page", category);

    for cap in script_re.captures_iter(html) {
        let attrs = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        if !attrs.contains("mergeLoaderData") {
            continue;
        }
        if let Some(ac) = args_re.captures(attrs) {
            let raw_args = ac.get(1).or_else(|| ac.get(2)).map(|m| m.as_str()).unwrap_or("");
            if let Ok(args) = serde_json::from_str::<Value>(&decode_html_entities(raw_args)) {
                if args.get(0).and_then(|v| v.as_str()) == Some(&target_key) {
                    if let Some(arr) = args.get(1).and_then(|v| v.as_array()) {
                        for it in arr {
                            if it.get("key").and_then(|v| v.as_str()) == Some("content") {
                                if let Some(s) = it.get("routerDataFnArgs").and_then(|a| a.get(0)).and_then(|v| v.as_str()) {
                                    if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                                        data = Some(parsed);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut results = Vec::new();
    let mut seen = HashSet::new();
    if let Some(d) = &data {
        if let Some(list) = d.get("rankList").and_then(|v| v.as_array()) {
            for item in list {
                let id = item.get("seriesId").map(|v| match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    _ => String::new(),
                }).unwrap_or_default();
                let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
                if id.len() < 6 || title.is_empty() || !seen.insert(id.clone()) {
                    continue;
                }
                let cover = normalize_cover_url(item.get("cover").and_then(|v| v.as_str()).unwrap_or(""));
                let ep_cnt = item.get("episodeVids").and_then(|v| v.as_array()).map(|a| a.len() as i64).unwrap_or(0);
                let tags: Vec<String> = item
                    .get("tags")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).take(4).collect())
                    .unwrap_or_default();
                results.push(json!({
                    "series_id": id,
                    "series_title": title,
                    "cover": cover,
                    "episode_count": ep_cnt,
                    "tags": tags,
                    "rank": item.get("rank").and_then(|v| v.as_i64()).unwrap_or(0),
                    "heat": item.get("heatText").and_then(|v| v.as_str()).unwrap_or(""),
                    "source": "hongguo",
                    "url": format!("{}/detail?series_id={}", SITE_ORIGIN, id),
                }));
            }
        }
    }

    // SSR HTML <article> fallback
    if results.is_empty() {
        let art_re = Regex::new(r#"(?is)<article\b[^>]*>([\s\S]*?)</article>"#).unwrap();
        let h2_re = Regex::new(r#"(?is)<h2\b[^>]*\bid=["']rank-title-(\d+)["'][^>]*>([\s\S]*?)</h2>"#).unwrap();
        let img_re = Regex::new(r#"(?is)<img\b[^>]*\bsrc=(?:"([^"]*)"|'([^']*)')"#).unwrap();
        let strip_re = Regex::new(r"<[^>]*>").unwrap();
        for (idx, ac) in art_re.captures_iter(html).enumerate() {
            let block = ac.get(1).map(|m| m.as_str()).unwrap_or("");
            if let Some(hc) = h2_re.captures(block) {
                let id = hc.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
                let title = decode_html_entities(&strip_re.replace_all(hc.get(2).map(|m| m.as_str()).unwrap_or(""), "")).trim().to_string();
                if id.len() < 6 || title.is_empty() || !seen.insert(id.clone()) {
                    continue;
                }
                let cover = img_re
                    .captures(block)
                    .and_then(|ic| ic.get(1).or_else(|| ic.get(2)))
                    .map(|m| normalize_cover_url(&decode_html_entities(m.as_str())))
                    .unwrap_or_default();
                results.push(json!({
                    "series_id": id,
                    "series_title": title,
                    "cover": cover,
                    "episode_count": 0,
                    "tags": [],
                    "rank": (idx + 1) as i64,
                    "heat": "",
                    "source": "hongguo",
                    "url": format!("{}/detail?series_id={}", SITE_ORIGIN, id),
                }));
            }
        }
    }

    if results.is_empty() {
        anyhow::bail!("来源榜单暂不可用，请重试");
    }
    let pag = data.as_ref().and_then(|d| d.get("pagination")).cloned().unwrap_or(Value::Null);
    let cur = pag.get("pageNum").and_then(|v| v.as_i64()).unwrap_or(page);
    let total_pages = pag.get("totalPages").and_then(|v| v.as_i64()).unwrap_or(cur);
    let has_more = cur < total_pages;
    Ok(json!({
        "success": true,
        "results": results,
        "page": cur,
        "total": 0,
        "totalPages": total_pages,
        "hasMore": has_more,
        "nextPage": if has_more { Value::from(cur + 1) } else { Value::Null },
        "genres": [],
        "pageTitle": "红果短剧排行榜",
        "sourceUrl": source_url,
    }))
}

fn parse_rating_val(val: Option<&Value>) -> Option<f64> {
    let raw = val?;
    let s = match raw {
        Value::Number(n) => n.to_string(),
        Value::String(st) => st.trim().trim_end_matches('分').trim().to_string(),
        _ => return None,
    };
    let num: f64 = s.parse().ok()?;
    if num > 0.0 && num <= 10.0 {
        Some((num * 10.0).round() / 10.0)
    } else {
        None
    }
}

fn format_heat_count(num: f64) -> String {
    if !num.is_finite() || num <= 0.0 {
        return String::new();
    }
    if num >= 1e8 {
        let s = format!("{:.1}", num / 1e8);
        format!("{}亿热度", s.trim_end_matches(".0"))
    } else if num >= 1e4 {
        let s = format!("{:.1}", num / 1e4);
        format!("{}万热度", s.trim_end_matches(".0"))
    } else {
        format!("{}热度", num.round() as i64)
    }
}

fn extract_heat(v: &Value, item: &Value) -> String {
    for src in [v, item] {
        for key in ["heat_text", "heatText", "hot_text", "hotText", "heat", "popularity_text", "read_count_text", "play_count_text"] {
            if let Some(val) = src.get(key) {
                match val {
                    Value::Number(n) => {
                        let fmt = format_heat_count(n.as_f64().unwrap_or(0.0));
                        if !fmt.is_empty() { return fmt; }
                    }
                    Value::String(s) => {
                        let t = decode_html_entities(s).trim().to_string();
                        if !t.is_empty() {
                            if let Ok(n) = t.parse::<f64>() {
                                return format_heat_count(n);
                            }
                            return t.chars().take(32).collect();
                        }
                    }
                    _ => {}
                }
            }
        }
        for key in ["hot_score", "popularity", "heat_value", "heat_num", "play_count", "watch_count", "read_count"] {
            if let Some(n) = src.get(key).and_then(|x| x.as_f64()) {
                let fmt = format_heat_count(n);
                if !fmt.is_empty() { return fmt; }
            }
        }
    }
    String::new()
}

pub async fn search(client: &Client, keyword: &str, page: i64) -> Value {
    let kw = keyword.trim();
    if kw.is_empty() {
        return json!({ "success": false, "error": "请输入搜索关键词" });
    }
    let pg = page.clamp(1, 50);
    let resp = match client
        .get(format!("{}/api/search/result", SITE_ORIGIN))
        .query(&[
            ("aid", "8662"),
            ("query", kw),
            ("page", &pg.to_string()),
        ])
        .header("User-Agent", WEB_UA)
        .header("Referer", format!("{}/", SITE_ORIGIN))
        .header("Accept", "application/json, text/plain, */*")
        .header("Accept-Language", "zh-CN,zh;q=0.9")
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return json!({ "success": false, "error": format!("红果官网搜索失败: {}", e) }),
    };

    let status = resp.status();
    let raw_text = match resp.text().await {
        Ok(t) => t,
        Err(e) => return json!({ "success": false, "error": e.to_string() }),
    };
    let parsed: Value = match serde_json::from_str(&raw_text) {
        Ok(v) => v,
        Err(_) => return json!({ "success": false, "error": format!("红果官网搜索返回格式异常 (HTTP {})", status) }),
    };

    if let Some(code_str) = parsed.get("code").and_then(|v| v.as_str()) {
        let msg = parsed.get("message").and_then(|v| v.as_str()).unwrap_or(code_str);
        return json!({ "success": false, "error": format!("搜索服务暂不可用（{}）", msg) });
    }

    let list = parsed
        .get("searchList")
        .or_else(|| parsed.pointer("/data/searchList"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let ep_re = Regex::new(r"(\d+)\s*集").unwrap();
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    for item in list {
        let video = item
            .get("video_data")
            .filter(|v| v.as_object().map(|m| !m.is_empty()).unwrap_or(false))
            .unwrap_or(&item);
        let sid = video
            .get("series_id")
            .or_else(|| item.get("series_id"))
            .or_else(|| item.get("keyword"))
            .map(|v| match v {
                Value::String(s) => s.trim().to_string(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default();
        let raw_title = video
            .get("series_name")
            .or_else(|| video.get("series_title"))
            .or_else(|| item.get("name"))
            .or_else(|| video.get("title"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let title = decode_html_entities(raw_title).trim().to_string();
        if sid.len() < 6 || !sid.bytes().all(|b| b.is_ascii_digit()) || title.is_empty() || !seen.insert(sid.clone()) {
            continue;
        }
        let cover = normalize_cover_url(
            video.get("series_cover")
                .or_else(|| video.get("cover"))
                .and_then(|v| v.as_str())
                .unwrap_or(""),
        );
        let ep_cnt = video
            .get("episode_cnt")
            .and_then(|v| v.as_i64())
            .filter(|&n| n > 0)
            .unwrap_or_else(|| {
                let right = video.get("episode_right_text").and_then(|v| v.as_str()).unwrap_or("");
                ep_re
                    .captures(right)
                    .and_then(|c| c.get(1))
                    .and_then(|m| m.as_str().parse::<i64>().ok())
                    .unwrap_or(0)
            });
        let tags: Vec<String> = video
            .get("tags")
            .or_else(|| video.get("category_list"))
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().or_else(|| x.get("name").and_then(|n| n.as_str())))
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .take(4)
                    .collect()
            })
            .unwrap_or_default();
        let desc = decode_html_entities(video.get("series_intro").and_then(|v| v.as_str()).unwrap_or("")).trim().to_string();

        let mut obj = serde_json::Map::new();
        obj.insert("series_id".into(), json!(sid));
        obj.insert("series_title".into(), json!(title));
        obj.insert("cover".into(), json!(cover));
        obj.insert("episode_count".into(), json!(ep_cnt));
        obj.insert("tags".into(), json!(tags));
        obj.insert("description".into(), json!(desc));
        obj.insert("source".into(), json!("hongguo"));
        obj.insert("url".into(), json!(format!("{}/detail?series_id={}", SITE_ORIGIN, sid)));

        for src in [video, &item] {
            if let Some(r) = ["rating", "score", "series_score", "book_score", "score_text"]
                .iter()
                .find_map(|k| parse_rating_val(src.get(*k)))
            {
                obj.entry("rating").or_insert(json!(r));
                break;
            }
        }
        let heat = extract_heat(video, &item);
        if !heat.is_empty() {
            obj.insert("heat".into(), json!(heat));
        }
        if let Some(play_cnt) = video.get("play_cnt").or_else(|| video.get("play_count")).or_else(|| item.get("play_cnt")).and_then(|v| v.as_i64()).filter(|&n| n > 0) {
            obj.insert("play_count".into(), json!(play_cnt));
        }
        if let Some(fav_cnt) = video.get("favorite_count").or_else(|| video.get("collect_count")).and_then(|v| v.as_i64()).filter(|&n| n > 0) {
            obj.insert("favorite_count".into(), json!(fav_cnt));
        }
        if let Some(like_cnt) = video.get("like_count").or_else(|| video.get("digg_count")).and_then(|v| v.as_i64()).filter(|&n| n > 0) {
            obj.insert("like_count".into(), json!(like_cnt));
        }
        results.push(Value::Object(obj));
    }

    let has_more = parsed
        .get("hasMore")
        .or_else(|| parsed.pointer("/data/hasMore"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        && !results.is_empty();
    let total = parsed
        .get("totalCount")
        .or_else(|| parsed.pointer("/data/total"))
        .and_then(|v| v.as_i64())
        .unwrap_or(results.len() as i64);
    let total_pages = parsed.get("totalPages").and_then(|v| v.as_i64()).unwrap_or(0);
    let page_num = parsed.get("pageNum").and_then(|v| v.as_i64()).unwrap_or(pg);

    json!({
        "success": true,
        "results": results,
        "page": page_num,
        "total": total,
        "totalPages": total_pages,
        "hasMore": has_more,
        "nextPage": if has_more { Value::from(page_num + 1) } else { Value::Null },
        "channel": "web",
        "genres": [],
        "source": "hongguo",
    })
}

pub fn extract_series_id_from_input(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.len() >= 6 && trimmed.len() <= 30 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Some(trimmed.to_string());
    }
    if trimmed.starts_with("xifan:") || trimmed.starts_with("hema:") {
        return Some(trimmed.to_string());
    }
    let re = Regex::new(r"(?:series_id=|/player/|/detail/|book_id=)(\d{6,30})").unwrap();
    if let Some(c) = re.captures(trimmed) {
        return Some(c.get(1)?.as_str().to_string());
    }
    None
}

pub async fn resolve_share_url(client: &Client, input: &str) -> anyhow::Result<String> {
    if let Some(sid) = extract_series_id_from_input(input) {
        return Ok(sid);
    }
    let url_re = Regex::new(r#"https?://[^\s"'<>]+"#).unwrap();
    let target = url_re
        .find(input)
        .map(|m| m.as_str().to_string())
        .ok_or_else(|| anyhow::anyhow!("未识别到有效的剧集 ID 或分享链接"))?;
    if !is_public_media_url(&target) {
        anyhow::bail!("分享链接地址不合法");
    }
    let resp = client
        .get(&target)
        .header("User-Agent", WEB_UA)
        .timeout(Duration::from_secs(10))
        .send()
        .await?;
    let final_url = resp.url().to_string();
    if let Some(sid) = extract_series_id_from_input(&final_url) {
        return Ok(sid);
    }
    let html = resp.text().await?;
    extract_series_id_from_input(&html).ok_or_else(|| anyhow::anyhow!("无法从分享链接解析出短剧编号"))
}

pub async fn fetch_episode_list(client: &Client, series_id: &str) -> anyhow::Result<Value> {
    let url = format!("{}/player/{}", SITE_ORIGIN, series_id);
    let html = fetch_site_html(client, &url).await?;
    let router = read_router_data(&html)?;
    let loader = router.get("loaderData").and_then(|v| v.as_object()).ok_or_else(|| anyhow::anyhow!("官网页面缺少剧集数据"))?;
    let data = loader
        .get("player_(series_id)/page")
        .or_else(|| loader.get("player_(series_id)/(vid)/page"))
        .or_else(|| loader.get("detail_page"))
        .ok_or_else(|| anyhow::anyhow!("官网页面未找到分集数据"))?;
    let detail = data.get("seriesDetail").ok_or_else(|| anyhow::anyhow!("官网未返回 seriesDetail"))?;
    let vids = detail
        .get("vid_list")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow::anyhow!("官网页面未找到 vid_list"))?;
    if vids.is_empty() {
        anyhow::bail!("官网分集列表为空");
    }
    let series_title = detail
        .get("series_name")
        .and_then(|v| v.as_str())
        .unwrap_or("未命名短剧")
        .to_string();
    let cover = normalize_cover_url(detail.get("series_cover").and_then(|v| v.as_str()).unwrap_or(""));
    let accessible = detail.get("accessible_episode_cnt").and_then(|v| v.as_i64());

    let episodes: Vec<Value> = vids
        .iter()
        .enumerate()
        .filter_map(|(i, v)| {
            let vid = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => return None,
            };
            let web_avail = accessible.map(|cnt| (i as i64) < cnt);
            Some(json!({
                "vid": vid,
                "vid_index": (i + 1) as i64,
                "title": "",
                "series_id": series_id,
                "series_title": series_title,
                "cover": cover,
                "web_available": web_avail,
                "source": "web",
            }))
        })
        .collect();

    let episode_count = detail
        .get("episode_cnt")
        .or_else(|| detail.pointer("/series_episode_info/episode_cnt"))
        .and_then(|v| v.as_i64());
    let complete = episode_count
        .map(|ec| ec <= 0 || episodes.len() as i64 >= ec)
        .unwrap_or(true);

    Ok(json!({
        "series_id": series_id,
        "series_title": series_title,
        "cover": cover,
        "total": episodes.len(),
        "episode_count": episode_count.unwrap_or(episodes.len() as i64),
        "complete": complete,
        "web_accessible_episodes": accessible,
        "episodes": episodes,
        "source": "web",
    }))
}

pub async fn fetch_play_url(client: &Client, vid: &str, sid: Option<&str>) -> anyhow::Result<Value> {
    // 1. 优先请求官网公开兜底直链接口
    let fallback_resp = client
        .post(format!("{}/api/video/protected/fallback-play-info", SITE_ORIGIN))
        .header("User-Agent", WEB_UA)
        .header("Referer", format!("{}/", SITE_ORIGIN))
        .json(&json!({ "item_id": vid }))
        .timeout(Duration::from_secs(6))
        .send()
        .await;

    if let Ok(r) = fallback_resp {
        if r.status().is_success() {
            if let Ok(payload) = r.json::<Value>().await {
                if let Some(main_url) = payload.get("main_url").and_then(|v| v.as_str()) {
                    let clean = main_url.replace("\\u0026", "&").replace("\\/", "/");
                    if is_public_media_url(&clean) {
                        return Ok(json!({
                            "url": clean,
                            "spadeA": Value::Null,
                            "contentKey": Value::Null,
                            "codec": "h264",
                            "source": "web",
                            "vid": vid,
                            "quality": "360p",
                            "width": 360,
                            "height": 640,
                            "userAgent": WEB_UA,
                            "referer": format!("{}/", SITE_ORIGIN),
                        }));
                    }
                }
            }
        }
    }

    // 2. 从 player HTML 提取 VideoObject.contentUrl
    let target_sid = sid.filter(|s| !s.is_empty()).unwrap_or("_");
    let page_url = format!("{}/player/{}/{}", SITE_ORIGIN, target_sid, vid);
    let html = fetch_site_html(client, &page_url).await?;
    static CONTENT_URL_RE: OnceLock<Regex> = OnceLock::new();
    let content_url_re = CONTENT_URL_RE.get_or_init(|| Regex::new(r#""contentUrl"\s*:\s*"([^"]+)""#).unwrap());
    if let Some(cap) = content_url_re.captures(&html) {
        let raw = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let clean = raw.replace("\\u002F", "/").replace("\\/", "/").replace("\\u0026", "&");
        if is_public_media_url(&clean) {
            return Ok(json!({
                "url": clean,
                "spadeA": Value::Null,
                "contentKey": Value::Null,
                "codec": "h264",
                "source": "web",
                "vid": vid,
                "quality": "720p",
                "userAgent": WEB_UA,
                "referer": format!("{}/", SITE_ORIGIN),
            }));
        }
    }

    anyhow::bail!("官网未返回可用播放直链")
}

fn parse_reviews_block(value: Option<&Value>, max: usize) -> Value {
    let Some(obj) = value.and_then(|v| v.as_object()) else {
        return json!({ "total": 0, "items": [] });
    };
    let total = obj.get("total_count").and_then(|v| v.as_i64());
    let items: Vec<Value> = obj
        .get("reviews")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let content = item.get("content").and_then(|v| v.as_str())?.trim();
            if content.is_empty() {
                return None;
            }
            let created = item.get("create_time").and_then(|v| v.as_i64()).map(|c| {
                if c < 1_000_000_000_000 { c * 1000 } else { c }
            });
            Some(json!({
                "author": item.get("user_name").and_then(|v| v.as_str()).unwrap_or("").chars().take(200).collect::<String>(),
                "avatar": normalize_cover_url(item.get("user_avatar").and_then(|v| v.as_str()).unwrap_or("")),
                "content": content.chars().take(20000).collect::<String>(),
                "created_at": created,
                "likes": item.get("digg_count").and_then(|v| v.as_i64()),
                "rating": item.get("rating").and_then(|v| v.as_f64()),
            }))
        })
        .take(max)
        .collect();
    json!({
        "total": total,
        "items": items,
    })
}

pub async fn fetch_public_details(client: &Client, series_id: &str, vid: &str) -> Value {
    let url = if vid.is_empty() {
        format!("{}/detail?series_id={}", SITE_ORIGIN, series_id)
    } else {
        format!("{}/player/{}/{}", SITE_ORIGIN, series_id, vid)
    };
    let mut router_res = Err(anyhow::anyhow!("未请求"));
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(350)).await;
        }
        match fetch_site_html(client, &url).await.and_then(|html| read_router_data(&html)) {
            Ok(r) => {
                router_res = Ok(r);
                break;
            }
            Err(e) => {
                router_res = Err(e);
            }
        }
    }
    let mut fallback_episode_reviews = false;
    let router = match router_res {
        Ok(r) => r,
        Err(_) if !vid.is_empty() => {
            let fallback_url = format!("{}/detail?series_id={}", SITE_ORIGIN, series_id);
            let Ok(html) = fetch_site_html(client, &fallback_url).await else {
                return json!({ "success": false, "error": "获取详情失败" });
            };
            let Ok(r) = read_router_data(&html) else {
                return json!({ "success": false, "error": "详情页面格式异常" });
            };
            fallback_episode_reviews = true;
            r
        }
        Err(_) => return json!({ "success": false, "error": "获取详情失败" }),
    };

    let Some(data) = router
        .get("loaderData")
        .and_then(|v| v.as_object())
        .and_then(|m| m.values().find(|v| v.get("seriesDetail").is_some() && v.get("isSuccess").and_then(|x| x.as_bool()) != Some(false)))
    else {
        return json!({ "success": false, "error": "未找到公开剧集信息" });
    };
    let detail = data.get("seriesDetail").cloned().unwrap_or(Value::Null);
    let social = data.get("seriesSocialInfo").cloned().unwrap_or(Value::Null);
    let (ep_label, comp, pub_at) = public_metadata(&detail);
    let series_reviews = parse_reviews_block(social.get("reviews"), 50);
    let episode_reviews = if vid.is_empty() {
        Value::Null
    } else if fallback_episode_reviews {
        series_reviews.clone()
    } else {
        parse_reviews_block(data.pointer("/episodeSocialInfo/reviews"), 50)
    };
    json!({
        "success": true,
        "series_id": series_id,
        "episode_id": if vid.is_empty() { Value::Null } else { json!(vid) },
        "episode_label": ep_label,
        "completion_status": comp,
        "published_at": pub_at,
        "episode_count": detail.get("episode_cnt").and_then(|v| v.as_i64()).unwrap_or(0),
        "tags": detail.get("tags").cloned().unwrap_or_else(|| json!([])),
        "heat": social.pointer("/hot_score_data/text").and_then(|v| v.as_str()).unwrap_or(""),
        "description": detail.get("series_intro").and_then(|v| v.as_str()).unwrap_or(""),
        "cover": normalize_cover_url(detail.get("series_cover").and_then(|v| v.as_str()).unwrap_or("")),
        "rating": social.get("rating").cloned().unwrap_or(Value::Null),
        "rating_count": social.get("rating_count").cloned().unwrap_or(Value::Null),
        "like_count": social.get("series_like_count").cloned().unwrap_or(Value::Null),
        "favorite_count": social.get("series_favorite_count").cloned().unwrap_or(Value::Null),
        "reviews": series_reviews,
        "episode_reviews": episode_reviews,
        "sourceUrl": url,
    })
}

#[cfg(test)]
mod tests {
    use super::normalize_cover_url;

    #[test]
    fn normalize_cover_url_rewrites_heic_and_signed_fqnovelpic() {
        assert_eq!(
            normalize_cover_url("https://p3-reading-sign.fqnovelpic.com/novel-pic/abc123~tplv-resize:225:0.heic?lk3s=123"),
            "https://p3-novel.byteimg.com/novel-pic/abc123~tplv-shrink:640:0.image"
        );
        assert_eq!(
            normalize_cover_url("https://p6-reading-sign.fqnovelpic.com/novel-pic/abc123~tplv-resize:225:0.jpeg?x-expires=1"),
            "https://p3-novel.byteimg.com/novel-pic/abc123~tplv-shrink:640:0.image"
        );
        assert_eq!(
            normalize_cover_url("//p3-novel.byteimg.com/novel-pic/xyz~tplv-resize:225:0.heic"),
            "https://p3-novel.byteimg.com/novel-pic/xyz~tplv-shrink:640:0.image"
        );
        assert_eq!(
            normalize_cover_url("https://cdn.example.com/covers/poster.heic"),
            ""
        );
        assert_eq!(
            normalize_cover_url("https://cdn.example.com/covers/poster.webp?w=600"),
            "https://cdn.example.com/covers/poster.webp?w=600"
        );
        assert_eq!(
            normalize_cover_url("http://127.0.0.1/a.jpg"),
            ""
        );
    }
}
