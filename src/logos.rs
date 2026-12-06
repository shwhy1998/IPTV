use crate::{
    App,
    config::{Config, atomic_write, http_url},
    refresh::{Job, download},
};
use anyhow::{Result, ensure};
use futures_util::future::join_all;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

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

pub fn sources(config: &Config) -> impl Iterator<Item = (&str, &str)> {
    config
        .channels
        .iter()
        .filter(|channel| http_url(&channel.logo))
        .map(|channel| (channel.id.as_str(), channel.logo.as_str()))
}

fn cache_path(app: &App, url: &str) -> PathBuf {
    let key = format!("{:x}", Sha256::digest(url));
    app.data.join("logos").join(key)
}

pub async fn cached(app: &App, url: &str) -> Result<Option<(Vec<u8>, &'static str)>> {
    match tokio::fs::read(cache_path(app, url)).await {
        Ok(body) => Ok(logo_type(&body).map(|mime| (body, mime))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn start(app: &Arc<App>, url: String) -> Job {
    let owned = app.clone();
    app.logo_jobs.start(url.clone(), async move {
        let _permit = owned.logo_limit.acquire().await?;
        let bytes = download(&owned.client, &url, Duration::from_secs(10), 4 << 20).await?;
        let path = cache_path(&owned, &url);
        tokio::task::spawn_blocking(move || {
            ensure!(
                logo_type(&bytes).is_some(),
                "台标需为 PNG、JPEG、WebP 或 GIF 图片"
            );
            let mut reader =
                image::ImageReader::new(std::io::Cursor::new(&bytes)).with_guessed_format()?;
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(4096);
            limits.max_image_height = Some(4096);
            limits.max_alloc = Some(64 << 20);
            reader.limits(limits);
            reader
                .decode()
                .map_err(|error| anyhow::anyhow!("台标图片无效或尺寸超限：{error}"))?;
            atomic_write(&path, &bytes)
        })
        .await?
    })
}

pub fn refresh_in_background(app: &Arc<App>, urls: HashSet<String>, only_missing: bool) {
    if urls.is_empty() {
        return;
    }
    let app = app.clone();
    tokio::spawn(async move {
        let mut jobs = Vec::new();
        for url in urls {
            if !only_missing || !matches!(cached(&app, &url).await, Ok(Some(_))) {
                jobs.push(start(&app, url));
            }
        }
        for job in jobs {
            if let Err(error) = job.wait().await {
                eprintln!("无法在后台刷新台标：{error}");
            }
        }
    });
}

pub async fn refresh(app: &Arc<App>) -> Vec<Value> {
    let channels: Vec<_> = sources(&app.state.read().await.config)
        .map(|(id, url)| (id.to_owned(), url.to_owned()))
        .collect();
    let unique: HashSet<_> = channels.iter().map(|(_, url)| url.as_str()).collect();
    let jobs = unique.into_iter().map(|url| {
        let job = start(app, url.to_owned());
        async move { (url, job.wait().await.err().unwrap_or_default()) }
    });
    let results: HashMap<_, _> = join_all(jobs).await.into_iter().collect();
    channels
        .iter()
        .map(|(id, source)| {
            json!({
                "id": id, "source": source, "error": results[source.as_str()]
            })
        })
        .collect()
}

pub fn report(app: &App, config: &Config) -> Vec<Value> {
    sources(config)
        .filter_map(|(id, url)| {
            app.logo_jobs.result(&url.to_owned()).map(|result| {
            json!({"id": id, "source": url, "error": result.err().unwrap_or_default()})
        })
        })
        .collect()
}
