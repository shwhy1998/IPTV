mod config;
mod epg;
mod http;
mod logos;
mod playlist;
mod refresh;

use anyhow::{Result, ensure};
use config::{Config, http_url};
use http::{Representation, router};
use refresh::Jobs;
use std::{collections::HashMap, env, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::{RwLock, Semaphore};

struct App {
    data: PathBuf,
    public_base: Option<String>,
    subscription_only: bool,
    state: RwLock<AppState>,
    client: reqwest::Client,
    logo_jobs: Jobs<String>,
    epg_jobs: Jobs<(String, String)>,
    logo_limit: Semaphore,
    epg_limit: Semaphore,
    assets: HashMap<&'static str, Representation>,
}

struct AppState {
    config: Config,
    epg: HashMap<String, Arc<epg::Guide>>,
    guide_response: Option<Arc<Representation>>,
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
        logo_jobs: Jobs::default(),
        epg_jobs: Jobs::default(),
        epg_limit: Semaphore::new(4),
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
    let logo_sources = logos::sources(&app.state.read().await.config)
        .map(|(_, url)| url.to_owned())
        .collect();
    logos::refresh_in_background(&app, logo_sources, true);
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
