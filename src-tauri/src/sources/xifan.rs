use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use regex::Regex;
use reqwest::Client;
use serde_json::{json, Value};
use crate::util::is_safe_https_url;

const API: &str = "https://xifan-api-cn.youlishipin.com";

#[derive(Clone)]
struct GenreItem {
    slug: String,
    label: String,
    category_id: i64,
    version: i64,
}

static GENRE_CACHE: Mutex<Option<(Instant, Vec<GenreItem>)>> = Mutex::new(None);

fn plain_text(s: &str) -> String {
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    let re = TAG_RE.get_or_init(|| Regex::new(r"<[^>]*>").unwrap());
    re.replace_all(s, "").trim().to_string()
}

fn valid_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 200 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn parse_series_id(value: &str) -> anyhow::Result<(String, String, String)> {
    let parts: Vec<&str> = value.split(':').collect();
    if parts.len() != 3 || parts[0] != "xifan" || !parts[1..].iter().all(|p| valid_id(p)) {
        anyhow::bail!("西饭剧集编号无效");
    }
    Ok((parts[1].to_string(), parts[2].to_string(), value.to_string()))
}

pub fn parse_episode_id(value: &str) -> anyhow::Result<(String, String, String, String)> {
    let parts: Vec<&str> = value.split(':').collect();
    if parts.len() != 4 || parts[0] != "xifan" || !parts[1..].iter().all(|p| valid_id(p)) {
        anyhow::bail!("西饭分集编号无效");
    }
    let sid = parts[0..3].join(":");
    Ok((parts[1].to_string(), parts[2].to_string(), parts[3].to_string(), sid))
}

async fn request_api(client: &Client, path: &str, params: &[(&str, String)]) -> anyhow::Result<Value> {
    let mut query: Vec<(&str, String)> = params.to_vec();
    query.push(("version", "2001001".to_string()));
    query.push(("androidVersionCode", "28".to_string()));

    let resp = client
        .get(format!("{}{}", API, path))
        .query(&query)
        .header("User-Agent", "Mozilla/5.0")
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(10))
        .send()
        .await?;

    let body: Value = resp.json().await?;
    if body.get("ret").and_then(|v| v.as_i64()) != Some(0) {
        anyhow::bail!("西饭来源暂不可用，请稍后重试");
    }
    let result = body.get("result").cloned().filter(|v| v.is_object())
        .ok_or_else(|| anyhow::anyhow!("西饭返回数据无效"))?;
    Ok(result)
}

fn contents_of(result: &Value) -> Vec<&Value> {
    result
        .get("elements")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|el| el.get("contents").and_then(|c| c.as_array()))
                .flatten()
                .collect()
        })
        .unwrap_or_default()
}

async fn genres(client: &Client, force_refresh: bool) -> anyhow::Result<Vec<GenreItem>> {
    if !force_refresh {
        if let Ok(guard) = GENRE_CACHE.lock() {
            if let Some((exp, items)) = guard.as_ref() {
                if *exp > Instant::now() {
                    return Ok(items.clone());
                }
            }
        }
    }

    let result = request_api(client, "/xifan/drama/portalPage", &[("reqType", "duanjuCategory".into())]).await?;
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for item in contents_of(&result) {
        let Some(cat) = item.get("categoryItemVo") else { continue };
        let subs: Vec<&Value> = match cat.get("subCategories").and_then(|v| v.as_array()) {
            Some(arr) => arr.iter().collect(),
            None => vec![cat],
        };
        for c in subs {
            let cid = c.get("categoryId").and_then(|v| v.as_i64()).unwrap_or(0);
            let label = plain_text(c.get("oppoCategory").and_then(|v| v.as_str()).unwrap_or(""));
            if cid <= 0 || label.is_empty() {
                continue;
            }
            let slug = format!("{}-{}", cid, hex::encode(label.as_bytes()));
            if seen.insert(slug.clone()) {
                items.push(GenreItem {
                    slug,
                    label,
                    category_id: cid,
                    version: c.get("version").and_then(|v| v.as_i64()).unwrap_or(1),
                });
            }
        }
    }
    if items.is_empty() {
        anyhow::bail!("西饭没有返回可用分类，请重试");
    }
    if let Ok(mut guard) = GENRE_CACHE.lock() {
        *guard = Some((Instant::now() + Duration::from_secs(300), items.clone()));
    }
    Ok(items)
}

fn normalize_list(result: &Value, page: i64, cats: &[GenreItem]) -> Value {
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    for item in contents_of(result) {
        let Some(vo) = item.get("duanjuVo") else { continue };
        let source = vo.get("source").and_then(|v| v.as_str()).unwrap_or("");
        let duanju_id = vo.get("duanjuId").map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        }).unwrap_or_default();
        let title = plain_text(vo.get("title").and_then(|v| v.as_str()).unwrap_or(""));
        if !valid_id(source) || !valid_id(&duanju_id) || title.is_empty() {
            continue;
        }
        let sid = format!("xifan:{}:{}", source, duanju_id);
        if !seen.insert(sid.clone()) {
            continue;
        }
        let cover_raw = vo.get("coverImageUrl").and_then(|v| v.as_str()).unwrap_or("");
        let cover = if is_safe_https_url(cover_raw) { cover_raw.to_string() } else { String::new() };
        let ep_cnt = vo.get("total").and_then(|v| v.as_i64()).unwrap_or(0);
        let tags: Vec<String> = vo
            .get("categories")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t.as_str().map(plain_text))
                    .filter(|s| !s.is_empty())
                    .take(4)
                    .collect()
            })
            .unwrap_or_default();
        results.push(json!({
            "series_id": sid,
            "series_title": title,
            "cover": cover,
            "episode_count": ep_cnt,
            "tags": tags,
            "source": "xifan",
            "url": "",
        }));
    }
    let has_more = result.get("hasMore").and_then(|v| v.as_bool()) == Some(true) && !results.is_empty();
    let genre_list: Vec<Value> = cats.iter().map(|g| json!({ "slug": g.slug, "label": g.label })).collect();
    json!({
        "success": true,
        "results": results,
        "page": page,
        "total": 0,
        "totalPages": 0,
        "hasMore": has_more,
        "nextPage": if has_more { Value::from(page + 1) } else { Value::Null },
        "genres": genre_list,
        "pageTitle": "西饭短剧",
        "sourceUrl": "",
    })
}

pub async fn browse_list(client: &Client, genre: &str, page: i64, force_refresh: bool) -> Value {
    let pg = page.max(1);
    match async {
        let items = genres(client, force_refresh).await?;
        let selected = if !genre.is_empty() {
            items.iter().find(|g| g.slug == genre)
        } else {
            items.iter().find(|g| g.label == "都市").or_else(|| items.first())
        }
        .ok_or_else(|| anyhow::anyhow!("西饭题材无效，请重新选择"))?;

        let result = request_api(
            client,
            "/xifan/drama/portalPage",
            &[
                ("reqType", "aggregationPage".into()),
                ("offset", ((pg - 1) * 30).to_string()),
                ("categoryId", selected.category_id.to_string()),
                ("categoryNames", selected.label.clone()),
                ("categoryVersion", selected.version.to_string()),
            ],
        )
        .await?;
        Ok::<Value, anyhow::Error>(normalize_list(&result, pg, &items))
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
    match request_api(
        client,
        "/xifan/search/getSearchList",
        &[("keyword", kw.to_string()), ("pageIndex", pg.to_string())],
    )
    .await
    {
        Ok(result) => normalize_list(&result, pg, &[]),
        Err(e) => json!({ "success": false, "error": e.to_string() }),
    }
}

async fn detail(client: &Client, series_id: &str) -> anyhow::Result<Value> {
    let (source, duanju_id, _) = parse_series_id(series_id)?;
    let result = request_api(
        client,
        "/xifan/drama/getDuanjuInfo",
        &[("source", source.clone()), ("duanjuId", duanju_id.clone())],
    )
    .await?;
    let ret_src = result.get("source").and_then(|v| v.as_str()).unwrap_or("");
    let ret_id = result.get("duanjuId").map(|v| match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }).unwrap_or_default();
    if ret_src != source || ret_id != duanju_id || !result.get("episodeList").map(|v| v.is_array()).unwrap_or(false) {
        anyhow::bail!("西饭返回的剧集与请求不一致");
    }
    Ok(result)
}

pub async fn fetch_episode_list(client: &Client, series_id: &str) -> anyhow::Result<Value> {
    let result = detail(client, series_id).await?;
    let title = plain_text(result.get("title").and_then(|v| v.as_str()).unwrap_or(""));
    let series_title = if title.is_empty() { "未命名短剧".to_string() } else { title };
    let cover_raw = result.get("coverImageUrl").and_then(|v| v.as_str()).unwrap_or("");
    let cover = if is_safe_https_url(cover_raw) { cover_raw.to_string() } else { String::new() };

    let mut episodes: Vec<Value> = result
        .get("episodeList")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|ep| {
            let eid = ep.get("episodeId").map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            })?;
            if !valid_id(&eid) {
                return None;
            }
            let vid_index = ep.get("index").and_then(|v| v.as_i64()).unwrap_or(0);
            let ep_title = plain_text(ep.get("title").and_then(|v| v.as_str()).unwrap_or(""));
            let unlocked = ep.get("unlock").and_then(|v| v.as_bool()) == Some(true);
            Some(json!({
                "vid": format!("{}:{}", series_id, eid),
                "vid_index": vid_index,
                "title": ep_title,
                "series_id": series_id,
                "series_title": series_title,
                "cover": cover,
                "locked": !unlocked,
                "source": "xifan",
            }))
        })
        .collect();
    episodes.sort_by_key(|v| v.get("vid_index").and_then(|x| x.as_i64()).unwrap_or(0));
    if episodes.is_empty() {
        anyhow::bail!("西饭分集列表为空");
    }
    Ok(json!({
        "series_id": series_id,
        "series_title": series_title,
        "cover": cover,
        "total": episodes.len(),
        "episodes": episodes,
        "source": "xifan",
    }))
}

pub async fn fetch_play_url(client: &Client, vid: &str, sid: Option<&str>) -> Value {
    match async {
        let (_, _, ep_id, series_id) = parse_episode_id(vid)?;
        if let Some(s) = sid {
            if !s.is_empty() && s != series_id {
                anyhow::bail!("西饭分集不属于当前剧集");
            }
        }
        let result = detail(client, &series_id).await?;
        let ep = result
            .get("episodeList")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                arr.iter().find(|item| {
                    item.get("episodeId")
                        .map(|v| match v {
                            Value::String(s) => s.clone(),
                            Value::Number(n) => n.to_string(),
                            _ => String::new(),
                        })
                        .as_deref()
                        == Some(ep_id.as_str())
                })
            })
            .ok_or_else(|| anyhow::anyhow!("西饭未找到该分集"))?;
        if ep.get("unlock").and_then(|v| v.as_bool()) != Some(true) {
            let idx = ep.get("index").and_then(|v| v.as_i64()).unwrap_or(0);
            return Ok(json!({
                "url": Value::Null,
                "spadeA": Value::Null,
                "codec": Value::Null,
                "source": "xifan",
                "locked": true,
                "error": format!("第 {} 集当前锁定，请在西饭官方 App 确认可看范围", idx),
            }));
        }
        let play_url = ep.get("playUrl").and_then(|v| v.as_str()).unwrap_or("");
        if !is_safe_https_url(play_url) {
            anyhow::bail!("西饭未提供有效 HTTPS 播放地址");
        }
        Ok(json!({
            "url": play_url,
            "spadeA": Value::Null,
            "codec": "",
            "source": "xifan",
        }))
    }
    .await
    {
        Ok(v) => v,
        Err(e) => json!({ "url": Value::Null, "spadeA": Value::Null, "codec": Value::Null, "source": "xifan", "error": e.to_string() }),
    }
}
