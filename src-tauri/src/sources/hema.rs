use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use regex::Regex;
use reqwest::Client;
use serde_json::{json, Value};
use crate::util::is_safe_https_url;

const ORIGIN: &str = "https://www.kuaikaw.cn";

#[derive(Clone)]
struct GenreItem {
    slug: String,
    label: String,
}

static GENRE_CACHE: Mutex<Option<(Instant, Vec<GenreItem>)>> = Mutex::new(None);

fn plain_text(s: &str) -> String {
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    let re = TAG_RE.get_or_init(|| Regex::new(r"<[^>]*>").unwrap());
    re.replace_all(s, "").trim().to_string()
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.len() <= 30 && s.bytes().all(|b| b.is_ascii_digit())
}

pub fn parse_series_id(value: &str) -> anyhow::Result<(String, String)> {
    let parts: Vec<&str> = value.split(':').collect();
    if parts.len() != 2 || parts[0] != "hema" || !is_digits(parts[1]) {
        anyhow::bail!("河马剧集编号无效");
    }
    Ok((parts[1].to_string(), value.to_string()))
}

pub fn parse_episode_id(value: &str) -> anyhow::Result<(String, String, String)> {
    let parts: Vec<&str> = value.split(':').collect();
    if parts.len() != 3 || parts[0] != "hema" || !is_digits(parts[1]) || !is_digits(parts[2]) {
        anyhow::bail!("河马分集编号无效");
    }
    Ok((parts[1].to_string(), parts[2].to_string(), format!("hema:{}", parts[1])))
}

async fn get_html(client: &Client, path: &str) -> anyhow::Result<String> {
    let resp = client
        .get(format!("{}{}", ORIGIN, path))
        .header("User-Agent", "Mozilla/5.0")
        .header("Accept", "text/html")
        .header("pname", "www.kuaikaw.cn")
        .header("Origin", ORIGIN)
        .header("Referer", format!("{}/", ORIGIN))
        .timeout(Duration::from_secs(10))
        .send()
        .await?;
    Ok(resp.text().await?)
}

async fn post_json(client: &Client, path: &str, body: &Value) -> anyhow::Result<Value> {
    let resp = client
        .post(format!("{}{}", ORIGIN, path))
        .header("User-Agent", "Mozilla/5.0")
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("pname", "www.kuaikaw.cn")
        .header("Origin", ORIGIN)
        .header("Referer", format!("{}/", ORIGIN))
        .json(body)
        .timeout(Duration::from_secs(10))
        .send()
        .await?;
    Ok(resp.json().await?)
}

fn page_data(html: &str) -> anyhow::Result<Value> {
    static NEXT_DATA_RE: OnceLock<Regex> = OnceLock::new();
    let re = NEXT_DATA_RE.get_or_init(|| Regex::new(r#"(?is)<script\b[^>]*\bid=["']__NEXT_DATA__["'][^>]*>([\s\S]*?)</script>"#).unwrap());
    let cap = re.captures(html).ok_or_else(|| anyhow::anyhow!("河马目录数据异常，请稍后重试"))?;
    let v: Value = serde_json::from_str(cap.get(1).map(|m| m.as_str()).unwrap_or(""))?;
    let props = v
        .get("props")
        .and_then(|p| p.get("pageProps"))
        .cloned()
        .filter(|p| p.is_object())
        .ok_or_else(|| anyhow::anyhow!("河马目录数据异常，请稍后重试"))?;
    Ok(props)
}

fn normalize_books(books: &[Value]) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    for item in books {
        let book_id = item.get("bookId").map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        }).unwrap_or_default();
        let name = plain_text(item.get("bookName").and_then(|v| v.as_str()).unwrap_or(""));
        if !is_digits(&book_id) || name.is_empty() {
            continue;
        }
        let sid = format!("hema:{}", book_id);
        if !seen.insert(sid.clone()) {
            continue;
        }
        let cover_raw = item.get("coverWap").and_then(|v| v.as_str()).unwrap_or("");
        let cover = if is_safe_https_url(cover_raw) { cover_raw.to_string() } else { String::new() };
        let ep_cnt = item.get("totalChapterNum").and_then(|v| v.as_i64()).unwrap_or(0);
        let tags: Vec<String> = item
            .get("bookTypeThree")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t.get("name").and_then(|n| n.as_str()).map(plain_text))
                    .filter(|s| !s.is_empty())
                    .take(4)
                    .collect()
            })
            .unwrap_or_default();
        results.push(json!({
            "series_id": sid,
            "series_title": name,
            "cover": cover,
            "episode_count": ep_cnt,
            "tags": tags,
            "source": "hema",
            "url": format!("{}/drama/{}", ORIGIN, book_id),
        }));
    }
    results
}

pub async fn browse_list(client: &Client, genre: &str, page: i64, force_refresh: bool) -> Value {
    let pg = page.max(1);
    let slug = if genre.is_empty() { "0" } else { genre };
    match async {
        let mut cached_items = None;
        if !force_refresh {
            if let Ok(guard) = GENRE_CACHE.lock() {
                if let Some((exp, items)) = guard.as_ref() {
                    if *exp > Instant::now() {
                        cached_items = Some(items.clone());
                    }
                }
            }
        }
        let mut first_html: Option<String> = None;
        let items = match cached_items {
            Some(list) => list,
            None => {
                let html = get_html(client, "/browse").await?;
                let dir = page_data(&html)?;
                let mut seen = HashSet::new();
                let mut parsed = Vec::new();
                if let Some(arr) = dir.get("typeThreeList").and_then(|v| v.as_array()) {
                    for item in arr {
                        let Some(ids) = item.get("typeThreeIds").and_then(|v| v.as_array()) else { continue };
                        let id_strs: Vec<String> = ids
                            .iter()
                            .filter_map(|x| match x {
                                Value::String(s) => Some(s.clone()),
                                Value::Number(n) => Some(n.to_string()),
                                _ => None,
                            })
                            .collect();
                        let label = plain_text(item.get("name").and_then(|v| v.as_str()).unwrap_or(""));
                        if id_strs.is_empty() || id_strs.len() > 16 || !id_strs.iter().all(|s| is_digits(s)) || label.is_empty() {
                            continue;
                        }
                        let s = id_strs.join("-");
                        if s != "0" && seen.insert(s.clone()) {
                            parsed.push(GenreItem { slug: s, label });
                        }
                    }
                }
                if parsed.is_empty() {
                    anyhow::bail!("河马没有返回可用题材，请重试");
                }
                if let Ok(mut guard) = GENRE_CACHE.lock() {
                    *guard = Some((Instant::now() + Duration::from_secs(300), parsed.clone()));
                }
                first_html = Some(html);
                parsed
            }
        };

        if slug != "0" && !items.iter().any(|i| i.slug == slug) {
            anyhow::bail!("河马题材无效，请重新选择");
        }
        let api_path = if slug == "0" && pg == 1 {
            "/browse".to_string()
        } else if pg > 1 {
            format!("/browse/{}/{}", slug, pg)
        } else {
            format!("/browse/{}", slug)
        };
        let html = if api_path == "/browse" {
            match first_html {
                Some(h) => h,
                None => get_html(client, &api_path).await?,
            }
        } else {
            get_html(client, &api_path).await?
        };
        let data = page_data(&html)?;
        let books = data
            .get("bookList")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow::anyhow!("河马返回的目录数据无效"))?;
        let results = normalize_books(books);
        let next_href_1 = format!("href=\"/browse/{}/{}\"", slug, pg + 1);
        let next_href_2 = format!("href='/browse/{}/{}'", slug, pg + 1);
        let has_more = !results.is_empty() && (html.contains(&next_href_1) || html.contains(&next_href_2));
        let genres_json: Vec<Value> = items.iter().map(|i| json!({ "slug": i.slug, "label": i.label })).collect();
        Ok::<Value, anyhow::Error>(json!({
            "success": true,
            "results": results,
            "page": pg,
            "total": 0,
            "totalPages": 0,
            "hasMore": has_more,
            "nextPage": if has_more { Value::from(pg + 1) } else { Value::Null },
            "genres": genres_json,
            "pageTitle": "河马短剧",
            "sourceUrl": format!("{}{}", ORIGIN, api_path),
        }))
    }
    .await
    {
        Ok(v) => v,
        Err(e) => json!({ "success": false, "error": e.to_string() }),
    }
}

pub async fn search(client: &Client, keyword: &str, page: i64) -> Value {
    let kw = keyword.trim();
    if kw.is_empty() {
        return json!({ "success": false, "error": "请输入搜索关键词" });
    }
    let pg = page.max(1);
    match post_json(client, "/seo/video/6007", &json!({ "sourceType": 1, "keyword": kw, "index": pg })).await {
        Ok(resp) => {
            if resp.get("retCode").and_then(|v| v.as_i64()) != Some(0) {
                return json!({ "success": false, "error": "河马搜索数据异常，请稍后重试" });
            }
            let data = resp.get("data").cloned().unwrap_or(Value::Null);
            let books = data.get("bookList").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            let results = normalize_books(&books);
            let has_more = data.get("isMore").and_then(|v| v.as_i64()) == Some(1) && !results.is_empty();
            let total = data.get("totalSize").and_then(|v| v.as_i64()).unwrap_or(0);
            json!({
                "success": true,
                "results": results,
                "page": pg,
                "total": total,
                "totalPages": 0,
                "hasMore": has_more,
                "nextPage": if has_more { Value::from(pg + 1) } else { Value::Null },
                "genres": [],
                "pageTitle": "河马短剧",
                "sourceUrl": ORIGIN,
            })
        }
        Err(e) => json!({ "success": false, "error": e.to_string() }),
    }
}

async fn detail(client: &Client, series_id: &str) -> anyhow::Result<Value> {
    let (book_id, _) = parse_series_id(series_id)?;
    let html = get_html(client, &format!("/drama/{}", book_id)).await?;
    let data = page_data(&html)?;
    let ret_id = data
        .get("bookInfoVo")
        .and_then(|b| b.get("bookId"))
        .map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        })
        .unwrap_or_default();
    if ret_id != book_id || !data.get("chapterList").map(|v| v.is_array()).unwrap_or(false) {
        anyhow::bail!("河马返回的剧集与请求不一致");
    }
    Ok(data)
}

pub async fn fetch_episode_list(client: &Client, series_id: &str) -> anyhow::Result<Value> {
    let data = detail(client, series_id).await?;
    let info = data.get("bookInfoVo").cloned().unwrap_or(Value::Null);
    let raw_title = plain_text(info.get("bookName").and_then(|v| v.as_str()).unwrap_or(""));
    let series_title = if raw_title.is_empty() { "未命名短剧".to_string() } else { raw_title };
    let cover_raw = info.get("coverWap").and_then(|v| v.as_str()).unwrap_or("");
    let cover = if is_safe_https_url(cover_raw) { cover_raw.to_string() } else { String::new() };

    let mut episodes: Vec<Value> = data
        .get("chapterList")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(idx, ep)| {
            let cid = ep.get("chapterId").map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            })?;
            if !is_digits(&cid) {
                return None;
            }
            let vid_index = ep.get("chapterIndex").and_then(|v| v.as_i64()).unwrap_or((idx + 1) as i64);
            let title = plain_text(ep.get("chapterName").and_then(|v| v.as_str()).unwrap_or(""));
            let is_charge = ep.get("isCharge").map(|v| match v {
                Value::String(s) => s != "0",
                Value::Number(n) => n.as_i64().unwrap_or(1) != 0,
                _ => true,
            }).unwrap_or(true);
            Some(json!({
                "vid": format!("{}:{}", series_id, cid),
                "vid_index": vid_index,
                "title": title,
                "series_id": series_id,
                "series_title": series_title,
                "cover": cover,
                "locked": is_charge,
                "source": "hema",
            }))
        })
        .collect();
    episodes.sort_by_key(|v| v.get("vid_index").and_then(|x| x.as_i64()).unwrap_or(0));
    if episodes.is_empty() {
        anyhow::bail!("河马分集列表为空");
    }
    Ok(json!({
        "series_id": series_id,
        "series_title": series_title,
        "cover": cover,
        "total": episodes.len(),
        "episodes": episodes,
        "source": "hema",
    }))
}

pub async fn fetch_play_url(client: &Client, vid: &str, sid: Option<&str>) -> Value {
    match async {
        let (_, chapter_id, series_id) = parse_episode_id(vid)?;
        if let Some(s) = sid {
            if !s.is_empty() && s != series_id {
                anyhow::bail!("河马分集不属于当前剧集");
            }
        }
        let data = detail(client, &series_id).await?;
        let ep = data
            .get("chapterList")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                arr.iter().find(|item| {
                    item.get("chapterId")
                        .map(|v| match v {
                            Value::String(s) => s.clone(),
                            Value::Number(n) => n.to_string(),
                            _ => String::new(),
                        })
                        .as_deref()
                        == Some(chapter_id.as_str())
                })
            })
            .ok_or_else(|| anyhow::anyhow!("河马未找到该分集"))?;

        let is_charge = ep.get("isCharge").map(|v| match v {
            Value::String(s) => s != "0",
            Value::Number(n) => n.as_i64().unwrap_or(1) != 0,
            _ => true,
        }).unwrap_or(true);
        if is_charge {
            let idx = ep.get("chapterIndex").and_then(|v| v.as_i64()).unwrap_or(0);
            return Ok(json!({
                "url": Value::Null,
                "spadeA": Value::Null,
                "codec": Value::Null,
                "source": "hema",
                "locked": true,
                "error": format!("第 {} 集当前锁定，请在河马官方平台确认可看范围", idx),
            }));
        }
        let vo = ep.get("chapterVideoVo").cloned().unwrap_or(Value::Null);
        let url_720 = vo.get("mp4720p").and_then(|v| v.as_str()).unwrap_or("");
        let url_raw = vo.get("mp4").and_then(|v| v.as_str()).unwrap_or("");
        let play_url = if is_safe_https_url(url_720) {
            url_720
        } else if is_safe_https_url(url_raw) {
            url_raw
        } else {
            anyhow::bail!("河马未提供有效 HTTPS 播放地址");
        };
        Ok(json!({
            "url": play_url,
            "spadeA": Value::Null,
            "codec": "",
            "source": "hema",
        }))
    }
    .await
    {
        Ok(v) => v,
        Err(e) => json!({ "url": Value::Null, "spadeA": Value::Null, "codec": Value::Null, "source": "hema", "error": e.to_string() }),
    }
}
