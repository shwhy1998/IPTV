use crate::{
    App,
    config::{self, Config, atomic_write, http_url, inline_logo},
    epg, logos, playlist,
};
use anyhow::{Result, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::Response,
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use flate2::{Compression, write::GzEncoder};
use futures_util::future::join_all;
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    io::Write,
    sync::{Arc, OnceLock},
    time::Duration,
};

const PREFIX: &str = "/app/iptv-manager";
const MAX_SETTINGS: usize = 32 << 20;
const LOGO_PATH: &str = "/logos/";
const LOGO_PREVIEW_PATH: &str = "/api/logo-preview/";

pub(crate) struct Representation {
    body: axum::body::Bytes,
    etag: String,
    gzip: OnceLock<axum::body::Bytes>,
    mime: &'static str,
}

impl Representation {
    pub(crate) fn new(body: impl Into<axum::body::Bytes>, mime: &'static str) -> Self {
        let body = body.into();
        let etag = format!("W/\"{}\"", URL_SAFE_NO_PAD.encode(Sha256::digest(&body)));
        Self {
            body,
            etag,
            gzip: OnceLock::new(),
            mime,
        }
    }

    fn response(&self, headers: &HeaderMap, compressed: bool) -> Response {
        let tags = field(headers, header::IF_NONE_MATCH.as_str());
        let mut builder = Response::builder()
            .header(header::ETAG, &self.etag)
            .header(header::CACHE_CONTROL, "no-cache")
            .header(header::CONTENT_TYPE, self.mime);
        if compressed {
            builder = builder.header(header::VARY, "Accept-Encoding");
        }
        // If-None-Match uses weak comparison for both GET and HEAD.
        if tags
            .split(',')
            .map(str::trim)
            .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == &self.etag[2..])
        {
            return builder.status(304).body(Body::empty()).unwrap();
        }
        let accepts_gzip = field(headers, header::ACCEPT_ENCODING.as_str())
            .split(',')
            .any(|item| {
                let mut parts = item.trim().split(';');
                parts
                    .next()
                    .is_some_and(|name| name.trim().eq_ignore_ascii_case("gzip"))
                    && parts
                        .filter_map(|param| param.trim().strip_prefix("q="))
                        .all(|quality| quality.parse::<f32>().is_ok_and(|q| q > 0.0 && q <= 1.0))
            });
        let body = if compressed && accepts_gzip {
            builder = builder.header(header::CONTENT_ENCODING, "gzip");
            self.gzip.get_or_init(|| {
                let mut encoder = GzEncoder::new(Vec::new(), Compression::new(3));
                encoder.write_all(&self.body).expect("gzip into memory");
                encoder.finish().expect("gzip into memory").into()
            })
        } else {
            &self.body
        };
        builder.body(Body::from(body.clone())).unwrap()
    }
}

fn response(status: u16, mime: &'static str, body: impl Into<Body>) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, mime)
        .body(body.into())
        .unwrap()
}

fn json_response(status: u16, value: Value) -> Response {
    response(status, "application/json; charset=utf-8", value.to_string())
}

fn error(status: u16, message: impl ToString) -> Response {
    json_response(status, json!({"error": message.to_string()}))
}

fn field<'a>(headers: &'a HeaderMap, key: &str) -> &'a str {
    headers
        .get(key)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

pub(crate) fn config_tag(config: &Config) -> Result<String> {
    Ok(format!(
        "\"{}\"",
        URL_SAFE_NO_PAD.encode(Sha256::digest(serde_json::to_vec(config)?))
    ))
}

async fn save_config(app: &Arc<App>, request: Request) -> Response {
    if field(request.headers(), "content-type")
        .split(';')
        .next()
        .unwrap()
        .trim()
        != "application/json"
    {
        return error(415, "请使用 JSON 提交设置");
    }
    let expected = request.headers().get(header::IF_MATCH).cloned();
    let Ok(Ok(bytes)) = tokio::time::timeout(
        Duration::from_secs(30),
        to_bytes(request.into_body(), MAX_SETTINGS),
    )
    .await
    else {
        return error(413, "配置内容超过 32 MiB 或请求超时");
    };
    let app = app.clone();
    let persistence = app.persistence.clone().lock_owned().await;
    match tokio::task::spawn_blocking(move || {
        let _persistence = persistence;
        persist_config(&app, &bytes, expected.as_ref())
    })
    .await
    {
        Ok(response) => response,
        Err(reason) => error(500, reason),
    }
}

fn persist_config(
    app: &Arc<App>,
    bytes: &[u8],
    expected: Option<&header::HeaderValue>,
) -> Response {
    let current = app.state.blocking_read().config_tag.clone();
    if expected.is_some_and(|value| {
        !value.to_str().is_ok_and(|tags| {
            tags.split(',')
                .map(str::trim)
                .any(|tag| tag == "*" || tag == current)
        })
    }) {
        return error(
            412,
            "配置已在其他页面更新，请先保留本页未保存的修改，刷新页面后再合并保存",
        );
    }
    let result = (|| -> Result<(Config, String)> {
        let mut value: Value = serde_json::from_slice(bytes)?;
        ensure!(value.is_object(), "配置不是 JSON 对象");
        if value.get("epgRefreshTimes").is_none_or(Value::is_null) {
            value["epgRefreshTimes"] = json!(app.state.blocking_read().config.epg_refresh_times);
        }
        let mut config: Config = serde_json::from_value(value)?;
        config.validate()?;
        let tag = config_tag(&config)?;
        atomic_write(
            &app.data.join("settings.json"),
            &serde_json::to_vec_pretty(&config)?,
        )?;
        Ok((config, tag))
    })();
    match result {
        Ok((config, tag)) => {
            let state = app.state.blocking_read();
            let new_epg = config
                .epg_sources
                .iter()
                .filter(|source| {
                    !state
                        .config
                        .epg_sources
                        .iter()
                        .any(|old| old.id == source.id && old.url == source.url)
                })
                .cloned()
                .collect();
            let old_logos: HashSet<_> = logos::sources(&state.config).collect();
            let urls: HashSet<_> = logos::sources(&config).map(|(_, url)| url).collect();
            let prune_logos = old_logos.iter().any(|(_, url)| !urls.contains(url));
            let new_logos = logos::sources(&config)
                .filter(|source| !old_logos.contains(source))
                .map(|(_, url)| url)
                .map(str::to_owned)
                .collect();
            let remaining: HashSet<_> = config
                .epg_sources
                .iter()
                .map(|source| source.id.as_str())
                .collect();
            let removed: Vec<_> = state
                .config
                .epg_sources
                .iter()
                .filter(|source| {
                    !remaining.contains(source.id.as_str()) && config::source_id(&source.id)
                })
                .map(|source| source.id.clone())
                .collect();
            drop(state);
            for id in removed {
                let _ = std::fs::remove_file(app.data.join("epg").join(format!("{id}.json")));
            }
            let mut state = app.state.blocking_write();
            state.epg.retain(|id, _| remaining.contains(id.as_str()));
            let source_keys: HashSet<_> = config
                .epg_sources
                .iter()
                .map(|source| (source.id.clone(), source.url.clone()))
                .collect();
            app.epg_jobs.retain(|key| source_keys.contains(key));
            app.logo_jobs.retain(|key| urls.contains(key.as_str()));
            let config = Arc::new(config);
            state.config = config.clone();
            state.config_tag = tag.clone();
            state.guide_response = Default::default();
            *state.playlist_response.get_mut().unwrap() = None;
            drop(state);
            if prune_logos {
                logos::prune(&app.data.join("logos"), &config);
            }
            epg::warm(app, new_epg);
            logos::refresh_in_background(app, new_logos, false);
            json_response(200, json!({"saved": true, "version": tag}))
        }
        Err(reason) => error(400, reason),
    }
}

async fn dispatch(app: &Arc<App>, request: Request, gateway: bool) -> Response {
    let uri = request.uri();
    let reading = matches!(*request.method(), Method::GET | Method::HEAD);
    let headers = request.headers();
    let mut path = uri.path();
    let query: HashMap<_, _> = reqwest::Url::parse(&format!(
        "http://localhost/?{}",
        uri.query().unwrap_or_default()
    ))
    .expect("fixed URL")
    .query_pairs()
    .into_owned()
    .collect();
    if gateway {
        let id = field(headers, "x-trim-userid");
        if id.is_empty()
            || !id.bytes().all(|c| c.is_ascii_digit())
            || field(headers, "x-trim-isadmin") != "true"
        {
            return error(403, "请通过飞牛桌面使用管理员账号打开 IPTV 管理台");
        }
        if path == PREFIX && reading {
            let suffix = uri
                .query()
                .map(|query| format!("?{query}"))
                .unwrap_or_default();
            return Response::builder()
                .status(308)
                .header(header::LOCATION, format!("{PREFIX}/{suffix}"))
                .body(Body::empty())
                .unwrap();
        }
        let Some(stripped) = path
            .strip_prefix(PREFIX)
            .filter(|path| path.starts_with('/'))
        else {
            return not_found();
        };
        path = stripped;
    }
    let subscription = matches!(path, "/playlist.m3u" | "/epg.xml") || path.starts_with(LOGO_PATH);
    if (gateway && subscription) || (!gateway && !(reading && subscription)) {
        return not_found();
    }
    if !reading
        && !matches!(
            field(headers, "sec-fetch-site"),
            "" | "same-origin" | "none"
        )
    {
        return error(403, "跨站请求已拒绝");
    }
    match (request.method(), path) {
        (&Method::PUT, "/api/state") => return save_config(app, request).await,
        (&Method::POST, "/api/logos/refresh") => {
            return json_response(200, json!({"results": logos::refresh(app).await}));
        }
        (&Method::POST, "/api/epg/refresh") => {
            let sources: Vec<_> = app
                .state
                .read()
                .await
                .config
                .epg_sources
                .iter()
                .filter(|source| {
                    query
                        .get("source")
                        .is_none_or(|id| id.is_empty() || id == &source.id)
                })
                .cloned()
                .collect();
            if sources.is_empty() {
                return error(400, "没有可刷新的 EPG 源");
            }
            let jobs = sources.into_iter().map(|source| {
                let name = source.name.clone();
                let job = epg::start(app, source);
                async move {
                    job.wait()
                        .await
                        .err()
                        .map(|error| format!("{name}：{error}"))
                }
            });
            let errors: Vec<_> = join_all(jobs).await.into_iter().flatten().collect();
            let state = app.state.read().await;
            return json_response(
                200,
                json!({"sources": epg::report(app, &state.config, &state.epg), "errors": errors}),
            );
        }
        _ if !reading => return not_found(),
        _ => {}
    }
    match path {
        "/api/state" => {
            let state = app.state.read().await;
            json_response(
                200,
                json!({"state": &*state.config, "version": state.config_tag}),
            )
        }
        "/api/epg" => {
            let state = app.state.read().await;
            json_response(200, json!(epg::report(app, &state.config, &state.epg)))
        }
        "/api/logos" => {
            let state = app.state.read().await;
            json_response(200, json!(logos::report(app, &state.config)))
        }
        "/epg.xml" => {
            let (cached, config, epg) = {
                let state = app.state.read().await;
                if let Some(guide) = state.guide_response.get().cloned() {
                    drop(state);
                    return guide.response(headers, true);
                }
                (
                    state.guide_response.clone(),
                    state.config.clone(),
                    state.epg.clone(),
                )
            };
            match cached
                .get_or_try_init(|| {
                    tokio::task::spawn_blocking(move || {
                        Arc::new(Representation::new(
                            epg::xmltv(&config, &epg),
                            "application/xml; charset=utf-8",
                        ))
                    })
                })
                .await
            {
                Ok(guide) => guide.response(headers, true),
                Err(reason) => error(500, reason),
            }
        }
        "/playlist.m3u" => {
            let host = field(headers, "host");
            let fallback = format!("http://{host}");
            let state = app.state.read().await;
            let origin = app.public_base.as_deref().unwrap_or(&fallback);
            let playlist = {
                let mut cached = state.playlist_response.lock().unwrap();
                match &*cached {
                    Some((key, body)) if key == origin => body.clone(),
                    _ => {
                        let body = Arc::new(Representation::new(
                            playlist::render(&state.config, origin),
                            "audio/x-mpegurl; charset=utf-8",
                        ));
                        *cached = Some((origin.to_owned(), body.clone()));
                        body
                    }
                }
            };
            drop(state);
            let mut result = playlist.response(headers, false);
            if query.contains_key("download") {
                result.headers_mut().insert(
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"iptv.m3u\"".parse().unwrap(),
                );
            }
            result
        }
        _ if path.starts_with(LOGO_PATH) || path.starts_with(LOGO_PREVIEW_PATH) => {
            let id = path
                .strip_prefix(LOGO_PATH)
                .or_else(|| path.strip_prefix(LOGO_PREVIEW_PATH))
                .unwrap();
            let Ok(id) = percent_decode_str(id).decode_utf8() else {
                return not_found();
            };
            let source = app
                .state
                .read()
                .await
                .config
                .channels
                .iter()
                .find(|channel| channel.id == id)
                .map(|channel| channel.logo.clone());
            let Some(source) = source else {
                return not_found();
            };
            if let Some((mime, bytes)) = inline_logo(&source) {
                return match STANDARD.decode(bytes) {
                    Ok(decoded) => Representation::new(decoded, mime).response(headers, false),
                    Err(_) => not_found(),
                };
            }
            if http_url(&source) {
                return match logos::cached(app, &source).await {
                    Ok(Some((bytes, mime))) => {
                        Representation::new(bytes, mime).response(headers, false)
                    }
                    Ok(None) => response(503, "text/plain; charset=utf-8", "台标尚未缓存"),
                    Err(error) => {
                        eprintln!("无法读取频道 {id} 的台标缓存: {error}");
                        response(500, "text/plain; charset=utf-8", "无法读取台标缓存")
                    }
                };
            }
            not_found()
        }
        _ => app
            .assets
            .get(path)
            .map_or_else(not_found, |asset| asset.response(headers, false)),
    }
}

fn not_found() -> Response {
    response(404, "text/plain", "Not found")
}

pub(crate) fn router(app: Arc<App>, gateway: bool) -> Router {
    Router::new()
        .fallback(
            move |State(app): State<Arc<App>>, request: Request| async move {
                let head = request.method() == Method::HEAD;
                let mut response = dispatch(&app, request, gateway).await;
                if head || response.status() == StatusCode::NOT_MODIFIED {
                    *response.body_mut() = Body::empty();
                }
                response
                    .headers_mut()
                    .entry(header::CACHE_CONTROL)
                    .or_insert("no-store".parse().unwrap());
                response
                    .headers_mut()
                    .insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
                response
            },
        )
        .with_state(app)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppState, refresh::Jobs};
    use tokio::sync::{RwLock, Semaphore};

    #[tokio::test]
    async fn subscriptions_follow_saved_config_and_requested_origin() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("settings.json");
        let config = Config::load(&path).unwrap();
        let app = Arc::new(App {
            data: data.path().to_owned(),
            public_base: None,
            state: RwLock::new(AppState {
                config_tag: config_tag(&config).unwrap(),
                config: Arc::new(config),
                epg: HashMap::new(),
                guide_response: Default::default(),
                playlist_response: Default::default(),
            }),
            persistence: Default::default(),
            client: reqwest::Client::new(),
            logo_jobs: Jobs::default(),
            epg_jobs: Jobs::default(),
            logo_limit: Semaphore::new(1),
            epg_limit: Semaphore::new(1),
            assets: HashMap::new(),
        });
        let request = |method: &str, uri: &str, host: &str, etag: &str, body: Body| {
            Request::builder()
                .method(method)
                .uri(uri)
                .header("host", host)
                .header("if-none-match", etag)
                .header("content-type", "application/json")
                .header("x-trim-userid", "1000")
                .header("x-trim-isadmin", "true")
                .body(body)
                .unwrap()
        };
        let save = |config: Value| {
            request(
                "PUT",
                "/app/iptv-manager/api/state",
                "localhost",
                "",
                Body::from(config.to_string()),
            )
        };
        let read =
            |host: &str, etag: &str| request("GET", "/playlist.m3u", host, etag, Body::empty());
        let first = dispatch(&app, read("first.local:8787", ""), false).await;
        let old_tag = field(first.headers(), "etag").to_owned();
        assert_eq!(
            dispatch(&app, read("first.local:8787", &old_tag), false)
                .await
                .status(),
            304
        );
        let alternate = dispatch(&app, read("second.local:8787", &old_tag), false).await;
        assert_eq!(alternate.status(), 200);
        let alternate = to_bytes(alternate.into_body(), 4096).await.unwrap();
        assert!(
            str::from_utf8(&alternate)
                .unwrap()
                .contains("http://second.local:8787/epg.xml")
        );

        let mut config = json!({"channels": [{
            "id": "sample", "name": "Example", "group": "News", "logo": "",
            "lines": [{"protocol":"rtp", "target":"239.1.2.3:1234", "label":"高清",
                       "mode":"inherit", "fcc":"", "fccType":""}]
        }], "epgSources": [], "fcc": "10.0.0.8:9000", "fccType": "huawei"});
        let read_state = request(
            "GET",
            "/app/iptv-manager/api/state",
            "localhost",
            "",
            Body::empty(),
        );
        let snapshot = dispatch(&app, read_state, true).await;
        let snapshot: Value =
            serde_json::from_slice(&to_bytes(snapshot.into_body(), 4096).await.unwrap()).unwrap();
        let version = snapshot["version"].as_str().unwrap();
        let guarded_save = |config: Value, tag: &str| {
            let mut request = save(config);
            request
                .headers_mut()
                .insert(header::IF_MATCH, tag.parse().unwrap());
            request
        };
        let saved = dispatch(&app, guarded_save(config.clone(), version), true).await;
        assert_eq!(saved.status(), 200);
        let saved: Value =
            serde_json::from_slice(&to_bytes(saved.into_body(), 4096).await.unwrap()).unwrap();
        let saved_version = saved["version"].as_str().unwrap();
        assert_ne!(saved_version, version);
        let mut stale = config.clone();
        stale["channels"][0]["name"] = json!("Stale edit");
        assert_eq!(
            dispatch(&app, guarded_save(stale, version), true)
                .await
                .status(),
            412
        );
        assert_eq!(Config::load(&path).unwrap().channels[0].name, "Example");
        let saved = dispatch(&app, read("first.local:8787", &old_tag), false).await;
        assert_eq!(saved.status(), 200);
        let saved_tag = field(saved.headers(), "etag").to_owned();
        let body = to_bytes(saved.into_body(), 4096).await.unwrap();
        let m3u = str::from_utf8(&body).unwrap();
        assert!(m3u.contains("rtp://239.1.2.3:1234/?fcc=10.0.0.8:9000&fcc-type=huawei$高清"));

        config["channels"][0]["lines"][0]["target"] = json!("invalid");
        assert_eq!(
            dispatch(&app, save(config.clone()), true).await.status(),
            400
        );
        assert_eq!(
            dispatch(&app, read("first.local:8787", &saved_tag), false)
                .await
                .status(),
            304
        );
        assert_eq!(
            Config::load(&path).unwrap().channels[0].lines[0].target,
            "239.1.2.3:1234"
        );
        assert_eq!(dispatch(&app, save(json!({})), false).await.status(), 404);
        assert_eq!(
            dispatch(&app, read("first.local:8787", ""), true)
                .await
                .status(),
            404
        );

        let guide = || request("GET", "/epg.xml", "first.local:8787", "", Body::empty());
        let empty = dispatch(&app, guide(), false).await;
        let empty_tag = field(empty.headers(), "etag").to_owned();
        let mut cached_request = guide();
        cached_request
            .headers_mut()
            .insert(header::IF_NONE_MATCH, empty_tag.parse().unwrap());
        assert_eq!(dispatch(&app, cached_request, false).await.status(), 304);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let upstream = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/", axum::routing::get(|| async {
                r#"<tv><channel id="one"><display-name>Example</display-name></channel></tv>"#
            }))).await.unwrap();
        });
        std::fs::create_dir(data.path().join("epg")).unwrap();
        config["channels"][0]["lines"][0]["target"] = json!("239.1.2.3:1234");
        config["channels"][0]["epgId"] = json!("one");
        config["channels"][0]["epgSourceId"] = json!("fixture");
        config["epgSources"] =
            json!([{"id":"fixture", "name":"Local fixture", "url":format!("http://{address}/")}]);
        assert_eq!(
            dispatch(&app, guarded_save(config.clone(), saved_version), true)
                .await
                .status(),
            200
        );
        let source = app.state.read().await.config.epg_sources[0].clone();
        epg::start(&app, source.clone()).wait().await.unwrap();
        let refreshed = dispatch(&app, guide(), false).await;
        let refreshed_tag = field(refreshed.headers(), "etag").to_owned();
        assert_ne!(refreshed_tag, empty_tag);
        let bytes = to_bytes(refreshed.into_body(), 4096).await.unwrap();
        assert!(
            str::from_utf8(&bytes)
                .unwrap()
                .contains("<display-name>Example</display-name>")
        );
        upstream.abort();
        let _ = upstream.await;
        assert!(epg::start(&app, source).wait().await.is_err());
        assert_eq!(
            field(dispatch(&app, guide(), false).await.headers(), "etag"),
            refreshed_tag
        );
        config["channels"][0]["epgSourceId"] = json!("");
        config["epgSources"] = json!([]);
        assert_eq!(dispatch(&app, save(config), true).await.status(), 200);
        assert_eq!(
            field(dispatch(&app, guide(), false).await.headers(), "etag"),
            empty_tag
        );
        assert!(!data.path().join("epg/fixture.json").exists());
    }
}
