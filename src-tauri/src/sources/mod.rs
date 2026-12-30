pub mod crypto_sign;
pub mod danmaku;
pub mod hema;
pub mod hongguo_app;
pub mod hongguo_new_dramas;
pub mod hongguo_web;
pub mod source_pack;
pub mod xifan;

use reqwest::Client;
use serde_json::{json, Value};

pub fn source_kind_of(series_id: &str) -> &'static str {
    if series_id.starts_with("xifan:") {
        "xifan"
    } else if series_id.starts_with("hema:") {
        "hema"
    } else {
        "hongguo"
    }
}

pub async fn fetch_episode_list_unified(client: &Client, series_id: &str) -> anyhow::Result<Value> {
    match source_kind_of(series_id) {
        "xifan" => xifan::fetch_episode_list(client, series_id).await,
        "hema" => hema::fetch_episode_list(client, series_id).await,
        _ => {
            if let Ok(app_res) = hongguo_app::fetch_app_episode_list(client, series_id).await {
                return Ok(app_res);
            }
            let mut web_preview: Option<Value> = None;
            if let Ok(web_res) = hongguo_web::fetch_episode_list(client, series_id).await {
                if web_res.get("complete").and_then(|v| v.as_bool()) != Some(false) {
                    return Ok(web_res);
                }
                web_preview = Some(web_res);
            }
            if let Ok(album_res) = hongguo_app::fetch_app_album_episode_list(client, series_id).await {
                return Ok(album_res);
            }
            if let Some(preview) = web_preview {
                return Ok(preview);
            }
            anyhow::bail!("红果分集列表获取失败（App 与官网接口均未返回完整分集）")
        }
    }
}

pub async fn fetch_play_url_unified(
    client: &Client,
    vid: &str,
    sid: Option<&str>,
    content_type: &str,
    quality: &str,
    prefer_h264: bool,
    source_order: &[String],
) -> anyhow::Result<Value> {
    if vid.starts_with("xifan:") {
        let res = xifan::fetch_play_url(client, vid, sid).await;
        if res.get("url").and_then(|v| v.as_str()).is_some() {
            return Ok(res);
        }
        anyhow::bail!("{}", res.get("error").and_then(|v| v.as_str()).unwrap_or("西饭取源失败"));
    }
    if vid.starts_with("hema:") {
        let res = hema::fetch_play_url(client, vid, sid).await;
        if res.get("url").and_then(|v| v.as_str()).is_some() {
            return Ok(res);
        }
        anyhow::bail!("{}", res.get("error").and_then(|v| v.as_str()).unwrap_or("河马取源失败"));
    }

    let order = if source_order.is_empty() {
        vec!["app_race".to_string(), "app".to_string(), "web".to_string()]
    } else {
        source_order.to_vec()
    };

    let mut errs: Vec<String> = Vec::new();
    let mut tried_app = false;
    for s in order {
        match s.as_str() {
            "app_race" | "app" if !tried_app => {
                tried_app = true;
                match hongguo_app::fetch_app_play_url(client, vid, content_type, quality, prefer_h264).await {
                    Ok(v) => return Ok(v),
                    Err(e) => errs.push(e.to_string()),
                }
            }
            "web" => {
                match hongguo_web::fetch_play_url(client, vid, sid).await {
                    Ok(v) => return Ok(v),
                    Err(e) => errs.push(e.to_string()),
                }
            }
            _ => {}
        }
    }

    anyhow::bail!("所有线路均未获取到有效片源: {}", errs.join(" | "))
}

pub fn builtin_media_sources(settings: &Value) -> Value {
    let flags = settings.get("builtin_sources").cloned().unwrap_or_else(|| json!({}));
    let enabled = |id: &str| flags.get(id).and_then(|v| v.as_bool()).unwrap_or(true);
    json!({
        "success": true,
        "sources": [
            { "id": "hongguo", "label": "红果短剧", "enabled": enabled("hongguo"), "builtin": true },
            { "id": "xifan", "label": "西饭短剧", "enabled": enabled("xifan"), "builtin": true },
            { "id": "hema", "label": "河马短剧", "enabled": enabled("hema"), "builtin": true },
        ]
    })
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::util::build_http_client;

    #[tokio::test]
    #[ignore = "requires live internet access"]
    async fn live_smoke_all_three_sources() {
        let client = build_http_client(true, "system", "", 0, "", "", 12).unwrap();
        let xf = xifan::browse_list(&client, "", 1, false).await;
        println!("xifan browse success={:?} count={}", xf.get("success"), xf.get("results").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0));
        assert_eq!(xf.get("success").and_then(|v| v.as_bool()), Some(true));

        let hm = hema::browse_list(&client, "", 1, false).await;
        println!("hema browse success={:?} count={}", hm.get("success"), hm.get("results").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0));
        assert_eq!(hm.get("success").and_then(|v| v.as_bool()), Some(true));

        let hg = hongguo_web::browse_list(&client, "real-drama", "", 1, false).await;
        println!("hongguo_web browse success={:?} count={}", hg.get("success"), hg.get("results").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0));
        assert_eq!(hg.get("success").and_then(|v| v.as_bool()), Some(true));
    }

    #[tokio::test]
    #[ignore = "requires live internet access"]
    async fn live_smoke_search_liqingzhao() {
        let client = build_http_client(true, "system", "", 0, "", "", 12).unwrap();
        let app_res = hongguo_app::search_app(&client, "家妻李清照", 1, None).await.expect("app search p1");
        let items = app_res.get("results").and_then(|x| x.as_array()).cloned().unwrap_or_default();
        for item in items.iter().take(5) {
            let title = item.get("series_title").and_then(|t| t.as_str()).unwrap_or("");
            let cover = item.get("cover").and_then(|c| c.as_str()).unwrap_or("");
            println!("item title={:?} cover={:?}", title, cover);
            assert!(!cover.to_ascii_lowercase().contains(".heic"), "unconverted .heic cover found: {}", cover);
        }
        assert!(!items.is_empty());

        let first_cover = items
            .iter()
            .filter_map(|x| x.get("cover").and_then(|c| c.as_str()))
            .find(|c| !c.is_empty())
            .expect("at least one item must have a non-empty cover");
        let resp = client.get(first_cover).send().await.expect("fetch rewritten cover");
        let status = resp.status();
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        println!("cover GET {} -> status={} content-type={}", first_cover, status, ct);
        assert!(status.is_success(), "cover HTTP status {}", status);
        assert!(
            ct.to_ascii_lowercase().starts_with("image/") && !ct.to_ascii_lowercase().contains("heic"),
            "unexpected cover content-type: {}",
            ct
        );

        if app_res.get("hasMore").and_then(|v| v.as_bool()) == Some(true) {
            let p2 = hongguo_app::search_app(&client, "家妻李清照", 2, app_res.get("cursor")).await.expect("app search p2");
            let items2 = p2.get("results").and_then(|x| x.as_array()).cloned().unwrap_or_default();
            println!("hongguo_app p2 OK count={} hasMore={:?}", items2.len(), p2.get("hasMore"));
        }
    }

    #[tokio::test]
    #[ignore = "requires live internet access"]
    async fn live_smoke_new_dramas() {
        let client = build_http_client(true, "system", "", 0, "", "", 12).unwrap();

        let rec = hongguo_new_dramas::fetch_new_drama_recommendations(&client, &json!({
            "gender": "all",
            "genre": "all",
            "page": 1,
            "forceRefresh": true
        })).await;
        let rec_items = rec.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        println!(
            "recommend success={:?} error={:?} count={} hasMore={:?} sample={:?}",
            rec.get("success"),
            rec.get("error"),
            rec_items.len(),
            rec.get("hasMore"),
            rec_items.first().and_then(|x| x.get("series_title")).and_then(|v| v.as_str())
        );
        assert_eq!(rec.get("success").and_then(|v| v.as_bool()), Some(true));
        assert!(rec_items.len() >= 10, "expected >=10 recommendations, got {}", rec_items.len());
        let rec_cover = rec_items.first().and_then(|x| x.get("cover")).and_then(|v| v.as_str()).unwrap_or("");
        assert!(!rec_cover.is_empty() && !rec_cover.to_ascii_lowercase().contains(".heic"), "bad cover: {}", rec_cover);

        let res = hongguo_new_dramas::fetch_new_drama_reservations(&client, &json!({
            "category": "all",
            "page": 1,
            "forceRefresh": true
        })).await;
        let res_items = res.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        println!(
            "reservations success={:?} error={:?} count={} firstRank={:?} sample={:?}",
            res.get("success"),
            res.get("error"),
            res_items.len(),
            res_items.first().and_then(|x| x.get("rank")).and_then(|v| v.as_i64()),
            res_items.first().and_then(|x| x.get("series_title")).and_then(|v| v.as_str())
        );
        assert_eq!(res.get("success").and_then(|v| v.as_bool()), Some(true));
        assert!(res_items.len() >= 5, "expected >=5 reservations, got {}", res_items.len());
        assert_eq!(res_items.first().and_then(|x| x.get("rank")).and_then(|v| v.as_i64()), Some(1));
        let res_cover = res_items.first().and_then(|x| x.get("cover")).and_then(|v| v.as_str()).unwrap_or("");
        assert!(!res_cover.is_empty() && !res_cover.to_ascii_lowercase().contains(".heic"), "bad cover: {}", res_cover);

        let cal = hongguo_new_dramas::fetch_new_drama_calendar(&client, &json!({
            "forceRefresh": true
        })).await;
        let cal_days = cal.get("days").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let total_loaded = cal.get("totalLoaded").and_then(|v| v.as_i64()).unwrap_or(0);
        let day_counts: Vec<(&str, usize)> = cal_days
            .iter()
            .map(|d| (
                d.get("dateKey").and_then(|v| v.as_str()).unwrap_or(""),
                d.get("count").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            ))
            .collect();
        println!(
            "calendar success={:?} error={:?} totalLoaded={} days={:?} unscheduled={} undated={} partial={:?}",
            cal.get("success"),
            cal.get("error"),
            total_loaded,
            day_counts,
            cal.get("unscheduled").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0),
            cal.get("undatedReleased").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0),
            cal.get("partial")
        );
        assert_eq!(cal.get("success").and_then(|v| v.as_bool()), Some(true));
        assert!(!cal_days.is_empty(), "expected >=1 calendar day");
        assert!(total_loaded >= 10, "expected >=10 calendar items, got {}", total_loaded);
    }

    #[tokio::test]
    #[ignore = "requires live internet access"]
    async fn live_smoke_full_episode_list() {
        let client = build_http_client(true, "system", "", 0, "", "", 15).unwrap();
        let search = hongguo_app::search_app(&client, "家妻李清照", 1, None).await.expect("search 家妻李清照");
        let sid = search
            .get("results")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.iter().find(|x| x.get("series_title").and_then(|t| t.as_str()) == Some("家妻李清照")).or_else(|| arr.first()))
            .and_then(|x| x.get("series_id"))
            .and_then(|v| v.as_str())
            .expect("series_id for 家妻李清照")
            .to_string();

        let detail = fetch_episode_list_unified(&client, &sid).await.expect("fetch_episode_list_unified");
        let eps = detail.get("episodes").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        println!(
            "full_episode_list sid={} title={:?} source={:?} total={:?} len={} first={:?} last={:?}",
            sid,
            detail.get("series_title").and_then(|v| v.as_str()),
            detail.get("source").and_then(|v| v.as_str()),
            detail.get("total").and_then(|v| v.as_i64()),
            eps.len(),
            eps.first().and_then(|e| e.get("vid_index")).and_then(|v| v.as_i64()),
            eps.last().and_then(|e| e.get("vid_index")).and_then(|v| v.as_i64()),
        );
        assert_eq!(detail.get("source").and_then(|v| v.as_str()), Some("app"));
        assert!(eps.len() >= 100, "expected full episodes >= 100, got {}", eps.len());
    }

    #[tokio::test]
    #[ignore = "requires live internet access"]
    async fn live_smoke_play_ep432() {
        let client = build_http_client(true, "system", "", 0, "", "", 15).unwrap();
        let sid = "7640032763810155544";
        let detail = fetch_episode_list_unified(&client, sid).await.expect("fetch episode list");
        let ep432 = detail
            .get("episodes")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.iter().find(|e| e.get("vid_index").and_then(|v| v.as_i64()) == Some(432)))
            .expect("episode 432 exists");
        let vid = ep432.get("vid").and_then(|v| v.as_str()).expect("vid 432");
        let ct = ep432.get("content_type").and_then(|v| v.as_str()).unwrap_or("1004");

        let play = fetch_play_url_unified(&client, vid, Some(sid), ct, "auto", true, &[])
            .await
            .expect("fetch_play_url_unified ep432");
        let url = play.get("url").and_then(|v| v.as_str()).expect("play url");
        let ua = play.get("userAgent").and_then(|v| v.as_str()).unwrap_or("");
        let key_str = play
            .get("contentKey")
            .or_else(|| play.get("spadeA"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        println!(
            "ep432 vid={} ct={} source={:?} codec={:?} quality={:?} {}x{} has_key={} host={:?}",
            vid,
            ct,
            play.get("source").and_then(|v| v.as_str()),
            play.get("codec").and_then(|v| v.as_str()),
            play.get("quality").and_then(|v| v.as_str()),
            play.get("width").and_then(|v| v.as_i64()).unwrap_or(0),
            play.get("height").and_then(|v| v.as_i64()).unwrap_or(0),
            !key_str.is_empty(),
            url::Url::parse(url).ok().and_then(|u| u.host_str().map(String::from))
        );

        let mut req = client.get(url);
        if !ua.is_empty() {
            req = req.header("User-Agent", ua);
        }
        let resp = req.send().await.expect("fetch video stream");
        assert!(resp.status().is_success(), "stream status {}", resp.status());
        let raw = resp.bytes().await.expect("read video bytes").to_vec();
        println!("ep432 downloaded bytes={}", raw.len());
        assert!(raw.len() > 100_000, "video too small: {}", raw.len());

        let final_bytes = if !key_str.is_empty() {
            let key = crate::media::decrypt_mp4::derive_key(key_str).expect("derive_key");
            crate::media::decrypt_mp4::decrypt_mp4_buffer(raw, &key).expect("decrypt_mp4_buffer")
        } else {
            raw
        };
        assert!(final_bytes.len() > 100_000);
        assert!(final_bytes.windows(4).take(64).any(|w| w == b"ftyp"), "missing MP4 ftyp header");
        println!("ep432 verified playable MP4 bytes={}", final_bytes.len());
    }

    #[tokio::test]
    #[ignore = "requires live internet access"]
    async fn live_smoke_sequential_prefetch_and_range() {
        use axum::body::to_bytes;
        use bytes::Bytes;
        use std::time::Instant;

        let client = build_http_client(true, "system", "", 0, "", "", 15).unwrap();
        let proxy = crate::media::proxy_server::start_media_proxy(client.clone()).await.unwrap();
        let sid = "7640032763810155544";
        let detail = fetch_episode_list_unified(&client, sid).await.expect("fetch episode list");
        let eps = detail.get("episodes").and_then(|v| v.as_array()).expect("episodes array");

        for ep_num in [432_i64, 433_i64] {
            let t0 = Instant::now();
            let ep = eps
                .iter()
                .find(|e| e.get("vid_index").and_then(|v| v.as_i64()) == Some(ep_num))
                .expect("target episode exists");
            let vid = ep.get("vid").and_then(|v| v.as_str()).expect("vid");
            let ct = ep.get("content_type").and_then(|v| v.as_str()).unwrap_or("1004");

            let play = fetch_play_url_unified(&client, vid, Some(sid), ct, "auto", true, &[])
                .await
                .expect("fetch_play_url_unified");
            let url = play.get("url").and_then(|v| v.as_str()).expect("play url");
            let ua = play.get("userAgent").and_then(|v| v.as_str()).unwrap_or("");
            let key_str = play
                .get("contentKey")
                .or_else(|| play.get("spadeA"))
                .and_then(|v| v.as_str())
                .unwrap_or("");

            let mut req = client.get(url).header(reqwest::header::ACCEPT_ENCODING, "identity");
            if !ua.is_empty() {
                req = req.header("User-Agent", ua);
            }
            let resp = req.send().await.expect("download stream");
            assert!(resp.status().is_success(), "ep {} status {}", ep_num, resp.status());
            let raw = resp.bytes().await.expect("read bytes").to_vec();
            let dec = if !key_str.is_empty() {
                let k = crate::media::decrypt_mp4::derive_key(key_str).expect("derive_key");
                crate::media::decrypt_mp4::decrypt_mp4_buffer(raw, &k).expect("decrypt")
            } else {
                raw
            };
            assert!(dec.windows(4).take(64).any(|w| w == b"ftyp"), "ep {} missing ftyp", ep_num);
            let shared = Bytes::from(dec);

            // 验证本地代理并发 Range 206 零拷贝切片
            let stream_key = format!("smoke_{}", ep_num);
            let stream_url = proxy.register_bytes(stream_key.clone(), shared.clone(), "video/mp4");
            let local_client = crate::util::build_loopback_client(5).unwrap();
            let (r1, r2) = tokio::join!(
                local_client.get(&stream_url).header(reqwest::header::RANGE, "bytes=0-1023").send(),
                local_client.get(&stream_url).header(reqwest::header::RANGE, "bytes=1024-4095").send(),
            );
            let r1 = r1.expect("range1");
            let r2 = r2.expect("range2");
            assert_eq!(r1.status(), reqwest::StatusCode::PARTIAL_CONTENT);
            assert_eq!(r2.status(), reqwest::StatusCode::PARTIAL_CONTENT);
            let b1 = r1.bytes().await.unwrap();
            let b2 = r2.bytes().await.unwrap();
            assert_eq!(b1.as_ref(), &shared[0..1024]);
            assert_eq!(b2.as_ref(), &shared[1024..4096]);
            let direct = crate::media::proxy_server::serve_memory_buffer(&shared, "video/mp4", Some("bytes=0-63"));
            let body_direct = to_bytes(direct.into_body(), 128).await.unwrap();
            assert_eq!(body_direct.as_ref(), &shared[0..64]);
            proxy.remove_source(&stream_key);

            println!(
                "ep {} ok: total={} bytes elapsed={:.2}s route_hint={:?}",
                ep_num,
                shared.len(),
                t0.elapsed().as_secs_f64(),
                play.get("codec")
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires live internet access"]
    async fn live_smoke_danmaku_and_comments() {
        let client = build_http_client(true, "system", "", 0, "", "", 15).unwrap();
        let dir = std::env::temp_dir().join(format!("hg_dm_smoke_{}", uuid::Uuid::new_v4()));
        let store = crate::storage::sqlite::SqliteStore::open(&dir).unwrap();

        let hot = super::hongguo_web::browse_list(&client, "hot-real-drama", "", 1, true).await;
        let hot_sid = hot
            .get("results")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|x| x.get("series_id"))
            .and_then(|v| v.as_str())
            .expect("hot real drama series_id")
            .to_string();

        let detail = fetch_episode_list_unified(&client, &hot_sid).await.expect("episode list");
        let ep1 = detail.get("episodes").and_then(|v| v.as_array()).and_then(|a| a.first()).expect("ep1");
        let vid = ep1.get("vid").and_then(|v| v.as_str()).expect("vid");

        let dm = super::danmaku::fetch_danmaku(&client, &store, &hot_sid, vid, 200, true).await;
        println!(
            "danmaku sid={} vid={} success={:?} total={:?}",
            hot_sid,
            vid,
            dm.get("success"),
            dm.get("total"),
        );
        assert_eq!(dm.get("success").and_then(|v| v.as_bool()), Some(true));
        assert!(dm.get("total").and_then(|v| v.as_u64()).unwrap_or(0) > 0);

        let pub_det = super::hongguo_web::fetch_public_details(&client, &hot_sid, vid).await;
        println!(
            "public_details sid={} success={:?} ep_reviews={:?}",
            hot_sid,
            pub_det.get("success"),
            pub_det.pointer("/episode_reviews/items").and_then(|v| v.as_array()).map(|a| a.len())
        );
        assert_eq!(pub_det.get("success").and_then(|v| v.as_bool()), Some(true));

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
