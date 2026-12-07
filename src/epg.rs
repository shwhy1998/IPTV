use crate::{
    App,
    config::{Config, Source, atomic_write, encode, source_id},
    refresh::{Job, download},
};
use anyhow::{Result, ensure};
use chrono::{SecondsFormat, Utc};
use flate2::read::GzDecoder;
use roxmltree::{Document, ParsingOptions};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    ops::Range,
    path::Path,
    sync::Arc,
    time::Duration,
};

#[derive(Deserialize, Serialize)]
struct CacheFile {
    url: String,
    time: String,
    xml: String,
}

#[derive(Serialize)]
struct GuideChannel {
    id: String,
    name: String,
}

struct Entry {
    id: String,
    range: Range<usize>,
    attribute: Range<usize>,
    channel: bool,
}

pub struct Guide {
    file: CacheFile,
    entries: Vec<Entry>,
    channels: Vec<GuideChannel>,
}

impl Guide {
    fn parse(file: CacheFile) -> Result<Self> {
        let document = Document::parse_with_options(
            &file.xml,
            ParsingOptions {
                allow_dtd: true,
                nodes_limit: 3_000_000,
            },
        )?;
        let root = document.root_element();
        ensure!(root.has_tag_name("tv"), "节目单内容不是 XMLTV");
        let mut entries = Vec::new();
        let mut channels = Vec::new();
        for node in root.children().filter(roxmltree::Node::is_element) {
            let channel = match node.tag_name().name() {
                "channel" => true,
                "programme" => false,
                _ => continue,
            };
            let Some(attr) = node.attribute_node(if channel { "id" } else { "channel" }) else {
                continue;
            };
            let id = attr.value();
            if id.is_empty() {
                continue;
            }
            if channel {
                let name = node
                    .children()
                    .find(|item| item.has_tag_name("display-name"))
                    .and_then(|item| item.text())
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .unwrap_or(id);
                channels.push(GuideChannel {
                    id: id.into(),
                    name: name.into(),
                });
            }
            let range = node.range();
            let attribute = attr.range_value();
            ensure!(
                range.start <= attribute.start && attribute.end <= range.end,
                "XMLTV 频道属性必须位于频道或节目元素中"
            );
            entries.push(Entry {
                id: id.into(),
                range,
                attribute,
                channel,
            });
        }
        ensure!(!channels.is_empty(), "XMLTV 中没有频道");
        Ok(Self {
            file,
            entries,
            channels,
        })
    }
}

pub fn guide_id(source: &Source, id: &str, sources: &[Source]) -> String {
    let name = encode(&source.name);
    if sources
        .iter()
        .any(|item| item.id != source.id && item.name == source.name)
    {
        format!("{name}:{}:{}", source.id, encode(id))
    } else {
        format!("{name}:{}", encode(id))
    }
}

pub fn load(directory: &Path, sources: &[Source]) -> HashMap<String, Arc<Guide>> {
    sources
        .iter()
        .filter_map(|source| {
            if !source_id(&source.id) {
                return None;
            }
            let path = directory.join(format!("{}.json", source.id));
            let result = (|| -> Result<Option<Guide>> {
                let bytes = match std::fs::read(path) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(error.into()),
                };
                let file: CacheFile = serde_json::from_slice(&bytes)?;
                (file.url == source.url)
                    .then(|| Guide::parse(file))
                    .transpose()
            })();
            match result {
                Ok(guide) => guide.map(|guide| (source.id.clone(), Arc::new(guide))),
                Err(error) => {
                    eprintln!("无法读取 {} 的 EPG 缓存: {error}", source.name);
                    None
                }
            }
        })
        .collect()
}

pub fn current<'a>(cache: &'a HashMap<String, Arc<Guide>>, source: &Source) -> Option<&'a Guide> {
    cache
        .get(&source.id)
        .filter(|guide| guide.file.url == source.url)
        .map(Arc::as_ref)
}

pub fn report(app: &App, config: &Config, cache: &HashMap<String, Arc<Guide>>) -> Vec<Value> {
    config
        .epg_sources
        .iter()
        .map(|source| {
            let mut item = json!(source);
            let guide = current(cache, source);
            item["refreshedAt"] = json!(guide.map(|guide| &guide.file.time));
            item["error"] = json!(
                app.epg_jobs
                    .result(&(source.id.clone(), source.url.clone()))
                    .and_then(Result::err)
            );
            item["channels"] = json!(
                guide
                    .map(|guide| guide.channels.as_slice())
                    .unwrap_or_default()
            );
            item
        })
        .collect()
}

pub fn xmltv(config: &Config, cache: &HashMap<String, Arc<Guide>>) -> String {
    let mut selected: HashMap<&str, HashSet<&str>> = HashMap::new();
    for channel in &config.channels {
        if !channel.epg_source_id.is_empty() && !channel.epg_id.is_empty() {
            selected
                .entry(&channel.epg_source_id)
                .or_default()
                .insert(&channel.epg_id);
        }
    }
    let mut definitions = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<tv>");
    let mut programmes = String::new();
    for source in &config.epg_sources {
        let (Some(ids), Some(guide)) = (selected.get(source.id.as_str()), current(cache, source))
        else {
            continue;
        };
        let xml = &guide.file.xml;
        for entry in guide
            .entries
            .iter()
            .filter(|entry| ids.contains(entry.id.as_str()))
        {
            let output = if entry.channel {
                &mut definitions
            } else {
                &mut programmes
            };
            output.push_str(&xml[entry.range.start..entry.attribute.start]);
            output.push_str(
                &guide_id(source, &entry.id, &config.epg_sources).replace('\'', "&apos;"),
            );
            output.push_str(&xml[entry.attribute.end..entry.range.end]);
        }
    }
    definitions.push_str(&programmes);
    definitions.push_str("</tv>");
    definitions
}

pub fn start(app: &Arc<App>, source: Source) -> Job {
    let owned = app.clone();
    let key = (source.id.clone(), source.url.clone());
    app.epg_jobs
        .start(key, async move { refresh(&owned, &source).await })
}

async fn refresh(app: &Arc<App>, source: &Source) -> Result<()> {
    ensure!(source_id(&source.id), "EPG 源 ID 无效");
    let _permit = app.epg_limit.acquire().await?;
    let bytes = download(&app.client, &source.url, Duration::from_secs(120), 32 << 20).await?;
    let url = source.url.clone();
    let (guide, serialized) = tokio::task::spawn_blocking(move || -> Result<_> {
        let bytes = if bytes.starts_with(&[31, 139]) {
            let mut decoded = Vec::new();
            GzDecoder::new(bytes.as_slice())
                .take((64 << 20) + 1)
                .read_to_end(&mut decoded)?;
            ensure!(decoded.len() <= 64 << 20, "解压后的节目单超过 64 MiB");
            decoded
        } else {
            bytes
        };
        let xml = String::from_utf8(bytes)?;
        let file = CacheFile {
            url,
            time: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            xml: xml.trim_start_matches('\u{feff}').into(),
        };
        let guide = Guide::parse(file)?;
        let serialized = serde_json::to_vec(&guide.file)?;
        Ok((guide, serialized))
    })
    .await??;
    let persistence = app.persistence.clone().lock_owned().await;
    let app = app.clone();
    let source = source.clone();
    tokio::task::spawn_blocking(move || {
        let _persistence = persistence;
        let current = app
            .state
            .blocking_read()
            .config
            .epg_sources
            .iter()
            .any(|s| s.id == source.id && s.url == source.url);
        if current {
            atomic_write(
                &app.data.join("epg").join(format!("{}.json", source.id)),
                &serialized,
            )?;
            let mut state = app.state.blocking_write();
            state.epg.insert(source.id, Arc::new(guide));
            state.guide_response = Default::default();
        }
        Ok(())
    })
    .await?
}

pub fn warm(app: &Arc<App>, sources: Vec<Source>) {
    for source in sources {
        let name = source.name.clone();
        let job = start(app, source);
        tokio::spawn(async move {
            if let Err(error) = job.wait().await {
                eprintln!("无法刷新 {name} 的 EPG: {error}");
            }
        });
    }
}

pub async fn schedule(app: Arc<App>) {
    let mut interval = tokio::time::interval(Duration::from_secs(10));
    let mut last_slot = String::new();
    let mut startup = true;
    loop {
        interval.tick().await;
        let now = Utc::now().with_timezone(&chrono_tz::Asia::Shanghai);
        let slot = now.format("%Y-%m-%d %H:%M").to_string();
        let state = app.state.read().await;
        let scheduled = slot != last_slot
            && state
                .config
                .epg_refresh_times
                .iter()
                .any(|time| time == &slot[11..]);
        if scheduled {
            last_slot = slot;
        }
        let sources: Vec<_> = state
            .config
            .epg_sources
            .iter()
            .filter(|source| scheduled || (startup && current(&state.epg, source).is_none()))
            .cloned()
            .collect();
        drop(state);
        startup = false;
        warm(&app, sources);
    }
}
