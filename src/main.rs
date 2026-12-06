mod config;
mod epg;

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
use config::{Config, atomic_write, encode, http_url, inline_logo};
use flate2::{Compression, write::GzEncoder};
use futures_util::{StreamExt, stream};
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    env,
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex as SyncMutex, OnceLock, Weak},
    time::Duration,
};
use tokio::sync::{Mutex, RwLock, Semaphore};

const PREFIX: &str = "/app/iptv-manager";
const MAX_SETTINGS: usize = 32 << 20;

struct App {
    data: PathBuf,
    public_base: Option<String>,
    subscription_only: bool,
    state: RwLock<AppState>,
    client: reqwest::Client,
    logo_locks: KeyLocks,
    epg_locks: KeyLocks,
    logo_limit: Semaphore,
    assets: HashMap<&'static str, Representation>,
}

struct AppState {
    config: Config,
    epg: HashMap<String, Arc<epg::Guide>>,
    guide_response: Option<Arc<Representation>>,
}

#[derive(Default)]
struct KeyLocks(SyncMutex<HashMap<String, Weak<Mutex<()>>>>);

impl KeyLocks {
    fn lock(&self, key: &str) -> Arc<Mutex<()>> {
        let mut locks = self.0.lock().unwrap();
        if let Some(lock) = locks.get(key).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() != 0);
        let lock = Arc::new(Mutex::new(()));
        locks.insert(key.into(), Arc::downgrade(&lock));
        lock
    }
}

struct Representation {
    body: axum::body::Bytes,
    etag: String,
    gzip: OnceLock<axum::body::Bytes>,
    mime: &'static str,
}

impl Representation {
    fn new(body: impl Into<axum::body::Bytes>, mime: &'static str) -> Self {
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
        if tags
            .split(',')
            .any(|tag| matches!(tag.trim(), "*") || tag.trim() == self.etag)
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

async fn download(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
    limit: usize,
) -> Result<Vec<u8>> {
    ensure!(http_url(url), "无效的 HTTP 图片或节目单地址");
    let response = client.get(url).timeout(timeout).send().await?;
    ensure!(
        response.status().is_success(),
        "远程服务器返回 HTTP {}",
        response.status().as_u16()
    );
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        ensure!(
            body.len() + chunk.len() <= limit,
            "下载内容超过 {} MiB",
            limit >> 20
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn logo_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

async fn remote_logo(app: &App, source: &str, refresh: bool) -> Result<(Vec<u8>, &'static str)> {
    let key = format!("{:x}", Sha256::digest(source));
    let path = app.data.join("logos").join(&key);
    let lock = app.logo_locks.lock(&key);
    let _guard = lock.lock().await;
    if !refresh {
        match tokio::fs::read(&path).await {
            Ok(bytes) => {
                if let Some(mime) = logo_type(&bytes) {
                    return Ok((bytes, mime));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let _permit = app.logo_limit.acquire().await?;
    let body = download(&app.client, source, Duration::from_secs(10), 4 << 20).await?;
    let mime =
        logo_type(&body).ok_or_else(|| anyhow::anyhow!("台标需为 PNG、JPEG、WebP 或 GIF 图片"))?;
    atomic_write(&path, &body)?;
    Ok((body, mime))
}

async fn refresh_logos(app: &App) -> Vec<Value> {
    let channels: Vec<_> = app
        .state
        .read()
        .await
        .config
        .channels
        .iter()
        .filter(|channel| http_url(&channel.logo))
        .map(|channel| (channel.id.clone(), channel.logo.clone()))
        .collect();
    let unique: HashSet<_> = channels.iter().map(|(_, source)| source.clone()).collect();
    let results: HashMap<_, _> = stream::iter(unique)
        .map(|source| async move {
            let error = remote_logo(app, &source, true)
                .await
                .err()
                .map(|error| error.to_string())
                .unwrap_or_default();
            (source, error)
        })
        .buffer_unordered(4)
        .collect()
        .await;
    channels
        .iter()
        .map(|(id, source)| json!({"id": id, "source": source, "error": results[source.as_str()]}))
        .collect()
}

fn playlist(state: &AppState, origin: &str) -> String {
    let config = &state.config;
    let direct = config.epg_sources.first().filter(|source| {
        config.epg_sources.len() == 1 && epg::current(&state.epg, source).is_none()
    });
    let mut output = String::from("#EXTM3U");
    let attribute = |value: &str| value.replace(['"', '\r', '\n'], " ").trim().to_owned();
    if !config.epg_sources.is_empty() {
        let local = format!("{origin}/epg.xml");
        output.push_str(&format!(
            " x-tvg-url=\"{}\"",
            attribute(direct.map_or(&local, |source| &source.url))
        ));
    }
    output.push('\n');
    for channel in &config.channels {
        let source = config
            .epg_sources
            .iter()
            .find(|source| source.id == channel.epg_source_id);
        let id = source
            .filter(|_| !channel.epg_id.is_empty())
            .map(|source| {
                if direct.is_some() {
                    channel.epg_id.clone()
                } else {
                    epg::guide_id(source, &channel.epg_id, &config.epg_sources)
                }
            })
            .unwrap_or_default();
        let logo = if channel.logo.is_empty() {
            String::new()
        } else {
            format!("{origin}/logos/{}", encode(&channel.id))
        };
        output.push_str("#EXTINF:-1");
        for (key, value) in [
            ("tvg-id", &id),
            ("tvg-name", &channel.name),
            ("tvg-logo", &logo),
            ("group-title", &channel.group),
        ] {
            if !value.is_empty() {
                output.push_str(&format!(" {key}=\"{}\"", attribute(value)));
            }
        }
        output.push(',');
        output.push_str(&channel.name.replace(['\r', '\n'], " "));
        output.push('\n');
        for line in &channel.lines {
            let (fcc, kind) = config.fcc_for(line);
            output.push_str(&format!("{}://{}", line.protocol, line.target));
            if !fcc.is_empty() {
                output.push_str(&format!("/?fcc={fcc}"));
                if kind == "huawei" {
                    output.push_str("&fcc-type=huawei");
                }
            }
            if !line.label.is_empty() {
                output.push('$');
                output.push_str(&line.label);
            }
            output.push('\n');
        }
    }
    output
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

async fn save_config(app: &App, request: Request) -> Response {
    if field(request.headers(), "content-type")
        .split(';')
        .next()
        .unwrap()
        .trim()
        != "application/json"
    {
        return error(415, "请使用 JSON 提交设置");
    }
    let Ok(Ok(bytes)) = tokio::time::timeout(
        Duration::from_secs(30),
        to_bytes(request.into_body(), MAX_SETTINGS),
    )
    .await
    else {
        return error(413, "配置内容超过 32 MiB 或请求超时");
    };
    let mut state = app.state.write().await;
    let result = (|| -> Result<Config> {
        let mut value: Value = serde_json::from_slice(&bytes)?;
        ensure!(value.is_object(), "配置不是 JSON 对象");
        if value.get("epgRefreshTimes").is_none_or(Value::is_null) {
            value["epgRefreshTimes"] = json!(state.config.epg_refresh_times);
        }
        let mut config: Config = serde_json::from_value(value)?;
        config.validate()?;
        atomic_write(
            &app.data.join("settings.json"),
            &serde_json::to_vec_pretty(&config)?,
        )?;
        Ok(config)
    })();
    match result {
        Ok(config) => {
            let remaining: HashSet<_> = config
                .epg_sources
                .iter()
                .map(|source| source.id.as_str())
                .collect();
            for source in &state.config.epg_sources {
                if !remaining.contains(source.id.as_str()) && config::source_id(&source.id) {
                    let _ = std::fs::remove_file(
                        app.data.join("epg").join(format!("{}.json", source.id)),
                    );
                }
            }
            state.epg.retain(|id, _| remaining.contains(id.as_str()));
            state.config = config;
            state.guide_response = None;
            json_response(200, json!({"saved": true}))
        }
        Err(reason) => error(400, reason),
    }
}

async fn dispatch(app: &App, request: Request, gateway: bool) -> Response {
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
    } else if app.subscription_only
        && !(reading
            && (matches!(path, "/playlist.m3u" | "/epg.xml") || path.starts_with("/logos/")))
    {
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
            return json_response(200, json!({"results": refresh_logos(app).await}));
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
            let errors: Vec<_> = stream::iter(sources)
                .map(|source| async move {
                    epg::refresh(app, &source)
                        .await
                        .err()
                        .map(|error| format!("{}：{error}", source.name))
                })
                .buffered(4)
                .filter_map(std::future::ready)
                .collect()
                .await;
            let state = app.state.read().await;
            return json_response(
                200,
                json!({"sources": epg::report(&state.config, &state.epg), "errors": errors}),
            );
        }
        _ if !reading => return not_found(),
        _ => {}
    }
    match path {
        "/api/state" => json_response(200, json!({"state": app.state.read().await.config})),
        "/api/epg" => {
            let state = app.state.read().await;
            json_response(200, json!(epg::report(&state.config, &state.epg)))
        }
        "/epg.xml" => {
            let mut state = app.state.write().await;
            let guide = match &state.guide_response {
                Some(guide) => guide.clone(),
                None => {
                    let guide = Arc::new(Representation::new(
                        epg::xmltv(&state.config, &state.epg),
                        "application/xml; charset=utf-8",
                    ));
                    state.guide_response = Some(guide.clone());
                    guide
                }
            };
            drop(state);
            guide.response(headers, true)
        }
        "/playlist.m3u" if !gateway => {
            let host = field(headers, "host");
            let fallback = format!("http://{host}");
            let state = app.state.read().await;
            let mut result = response(
                200,
                "audio/x-mpegurl; charset=utf-8",
                playlist(&state, app.public_base.as_deref().unwrap_or(&fallback)),
            );
            if query.contains_key("download") {
                result.headers_mut().insert(
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"iptv.m3u\"".parse().unwrap(),
                );
            }
            result
        }
        _ if path.starts_with("/logos/") => {
            let Ok(id) = percent_decode_str(&path[7..]).decode_utf8() else {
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
                    Ok(decoded) => response(200, mime, decoded),
                    Err(_) => not_found(),
                };
            }
            if http_url(&source) {
                return match remote_logo(app, &source, false).await {
                    Ok((bytes, mime)) => response(200, mime, bytes),
                    Err(error) => {
                        eprintln!("无法加载频道 {id} 的台标: {error}");
                        response(502, "text/plain; charset=utf-8", "台标暂不可用")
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

fn router(app: Arc<App>, gateway: bool) -> Router {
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

#[tokio::main]
async fn main() -> Result<()> {
    let port = env::var("PORT")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "8787".into())
        .parse::<u16>()?;
    if env::args().nth(1).as_deref() == Some("--healthcheck") {
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()?
            .head(format!("http://127.0.0.1:{port}/playlist.m3u"))
            .timeout(Duration::from_millis(800))
            .send()
            .await?;
        ensure!(response.status().is_success(), "订阅端口尚未就绪");
        return Ok(());
    }
    let socket = env::var_os("FNOS_SOCKET").filter(|value| !value.is_empty());
    let data = env::var_os("DATA_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("data"));
    let public_base = env::var("PUBLIC_BASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
        .map(|value| {
            ensure!(http_url(&value), "PUBLIC_BASE_URL 必须是 HTTP(S) 地址");
            Ok::<_, anyhow::Error>(reqwest::Url::parse(&value)?.origin().ascii_serialization())
        })
        .transpose()?;
    std::fs::create_dir_all(data.join("epg"))?;
    std::fs::create_dir_all(data.join("logos"))?;
    let config = Config::load(&data.join("settings.json"))?;
    let epg = epg::load(&data.join("epg"), &config.epg_sources);
    let assets = [
        (
            "/",
            include_str!("../public/index.html"),
            "text/html; charset=utf-8",
        ),
        (
            "/app.js",
            include_str!("../public/app.js"),
            "text/javascript; charset=utf-8",
        ),
        (
            "/style.css",
            include_str!("../public/style.css"),
            "text/css; charset=utf-8",
        ),
    ]
    .into_iter()
    .map(|(route, body, mime)| (route, Representation::new(body, mime)))
    .collect();
    let app = Arc::new(App {
        data,
        public_base,
        subscription_only: socket.is_some(),
        state: RwLock::new(AppState {
            config,
            epg,
            guide_response: None,
        }),
        client: reqwest::Client::new(),
        logo_locks: KeyLocks::default(),
        epg_locks: KeyLocks::default(),
        logo_limit: Semaphore::new(4),
        assets,
    });
    let tcp = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    let http = axum::serve(tcp, router(app.clone(), false));
    #[cfg(unix)]
    let gateway = socket
        .map(|path| -> Result<_> {
            use std::os::unix::fs::PermissionsExt;
            let path = PathBuf::from(path);
            // Bind the socket in a private directory before exposing it to the gateway.
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(std::path::Path::new("."));
            let private = tempfile::tempdir_in(parent)?;
            std::fs::set_permissions(private.path(), std::fs::Permissions::from_mode(0o700))?;
            let temporary = private.path().join("s");
            let listener = tokio::net::UnixListener::bind(&temporary)?;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
            std::fs::rename(&temporary, &path)?;
            Ok(axum::serve(listener, router(app.clone(), true)))
        })
        .transpose()?;
    #[cfg(not(unix))]
    ensure!(socket.is_none(), "FNOS_SOCKET 仅在 Unix 系统上可用");
    tokio::spawn(epg::schedule(app));
    println!("IPTV HTTP 端口 {port}");
    #[cfg(unix)]
    if let Some(gateway) = gateway {
        tokio::try_join!(http.into_future(), gateway.into_future())?;
        return Ok(());
    }
    http.await?;
    Ok(())
}
