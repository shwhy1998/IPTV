use anyhow::{Result, ensure};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    net::{Ipv4Addr, SocketAddrV4},
    path::Path,
};

pub const DEFAULT_EPG: &str = "https://epg.deny.vip/sh/tel-epg.xml";
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

pub fn encode(value: &str) -> String {
    utf8_percent_encode(value, URI_COMPONENT).to_string()
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub channels: Vec<Channel>,
    #[serde(default)]
    pub epg_sources: Vec<Source>,
    #[serde(default)]
    pub epg_refresh_times: Vec<String>,
    #[serde(default)]
    pub fcc: String,
    #[serde(default)]
    pub fcc_type: String,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Channel {
    pub id: String,
    pub name: String,
    pub group: String,
    pub logo: String,
    #[serde(default)]
    pub epg_id: String,
    #[serde(default)]
    pub epg_source_id: String,
    pub lines: Vec<Line>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Line {
    pub protocol: String,
    pub target: String,
    pub label: String,
    pub mode: String,
    pub fcc: String,
    pub fcc_type: String,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Source {
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

fn default_times() -> Vec<String> {
    ["00:40", "06:40", "13:40", "18:40"]
        .map(str::to_owned)
        .to_vec()
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    channels: vec![],
                    epg_sources: vec![Source {
                        id: "sh-telecom".into(),
                        name: "上海电信".into(),
                        url: DEFAULT_EPG.into(),
                        extra: BTreeMap::new(),
                    }],
                    epg_refresh_times: default_times(),
                    fcc: String::new(),
                    fcc_type: "telecom".into(),
                    extra: BTreeMap::new(),
                });
            }
            Err(error) => return Err(error.into()),
        };
        let mut value: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("配置不是 JSON 对象"))?;
        let migrate = object.get("epgSources").is_none_or(Value::is_null);
        let old_epg = object.remove("epg");
        object.remove("router");
        if migrate {
            let source = old_epg
                .as_ref()
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty());
            object.insert("epgSources".into(), match source {
                Some(url) => serde_json::json!([{ "id": "sh-telecom", "name": if url == DEFAULT_EPG { "上海电信" } else { "原有 EPG" }, "url": url }]),
                None => serde_json::json!([]),
            });
            if let Some(channels) = object.get_mut("channels").and_then(Value::as_array_mut) {
                for channel in channels {
                    let associated = channel
                        .get("epgId")
                        .and_then(Value::as_str)
                        .is_some_and(|id| !id.is_empty());
                    channel["epgSourceId"] = Value::String(
                        if associated && source.is_some() {
                            "sh-telecom"
                        } else {
                            ""
                        }
                        .into(),
                    );
                }
            }
        }
        if object.get("epgRefreshTimes").is_none_or(Value::is_null) {
            object.insert("epgRefreshTimes".into(), serde_json::json!(default_times()));
        }
        let config = serde_json::from_value(value)?;
        if migrate {
            atomic_write(path, &serde_json::to_vec_pretty(&config)?)?;
        }
        Ok(config)
    }

    pub fn validate(&mut self) -> Result<()> {
        ensure!(
            !self.epg_refresh_times.is_empty()
                && self.epg_refresh_times.iter().all(|time| time.len() == 5
                    && chrono::NaiveTime::parse_from_str(time, "%H:%M").is_ok()),
            "请至少填写一个 24 小时制刷新时间，例如 06:40"
        );
        self.epg_refresh_times.sort();
        self.epg_refresh_times.dedup();
        let mut sources = HashSet::new();
        for source in &self.epg_sources {
            ensure!(
                source_id(&source.id) && sources.insert(&source.id),
                "EPG 源 ID 无效或重复"
            );
            ensure!(
                !source.name.trim().is_empty() && http_url(&source.url),
                "请输入 EPG 源名称和有效的 XMLTV 地址"
            );
        }
        ensure!(
            self.fcc.is_empty() || address(&self.fcc).is_some(),
            "默认 FCC 地址应为 IPv4:端口"
        );
        let mut routes = HashSet::new();
        for channel in &self.channels {
            ensure!(
                channel.epg_source_id.is_empty() || sources.contains(&channel.epg_source_id),
                "频道关联的 EPG 源不存在"
            );
            ensure!(
                !channel.name.trim().is_empty() && !channel.name.contains([',', '/']),
                "频道名不能为空或包含逗号、斜杠"
            );
            ensure!(!channel.group.contains('/'), "分组名不能包含斜杠");
            ensure!(!channel.lines.is_empty(), "请给 {} 添加线路", channel.name);
            ensure!(
                channel.logo.is_empty()
                    || http_url(&channel.logo)
                    || inline_logo(&channel.logo).is_some(),
                "请使用 HTTP 台标或上传图片"
            );
            for line in &channel.lines {
                let (sender, target) = line
                    .target
                    .split_once('@')
                    .map_or((None, line.target.as_str()), |(sender, target)| {
                        (Some(sender), target)
                    });
                ensure!(
                    address(target).is_some_and(|addr| addr.ip().is_multicast())
                        && sender.is_none_or(|ip| ip.parse::<Ipv4Addr>().is_ok())
                        && matches!(line.protocol.as_str(), "rtp" | "udp"),
                    "无效的组播地址 {}",
                    line.target
                );
                ensure!(
                    channel.lines.len() == 1 || !line.label.is_empty(),
                    "请为 {} 的每条线路填写标签",
                    channel.name
                );
                ensure!(
                    !line.label.contains(['$', '/', '\r', '\n']),
                    "线路标签不能包含美元符号、斜杠或换行"
                );
                ensure!(
                    line.mode != "custom" || address(&line.fcc).is_some(),
                    "线路 FCC 地址应为 IPv4:端口"
                );
                let (fcc, _) = self.fcc_for(line);
                ensure!(
                    fcc.is_empty() || line.protocol == "rtp",
                    "FCC 用于 RTP 线路。UDP 线路请选择关闭 FCC"
                );
                let route = [&channel.group, &channel.name, &line.label]
                    .into_iter()
                    .filter(|value| !value.is_empty())
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join("/");
                ensure!(routes.insert(route.clone()), "频道线路路径重复 {route}");
            }
        }
        Ok(())
    }

    pub fn fcc_for<'a>(&'a self, line: &'a Line) -> (&'a str, &'a str) {
        match line.mode.as_str() {
            "inherit" => (&self.fcc, &self.fcc_type),
            "custom" => (&line.fcc, &line.fcc_type),
            _ => ("", ""),
        }
    }
}

pub fn http_url(value: &str) -> bool {
    reqwest::Url::parse(value)
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
}

pub fn source_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn address(value: &str) -> Option<SocketAddrV4> {
    let (_, port) = value.split_once(':')?;
    if !port.bytes().all(|byte| byte.is_ascii_digit()) || port.len() > 5 {
        return None;
    }
    value
        .parse::<SocketAddrV4>()
        .ok()
        .filter(|addr| addr.port() != 0)
}

pub fn inline_logo(value: &str) -> Option<(&'static str, &str)> {
    let (kind, bytes) = value.strip_prefix("data:image/")?.split_once(";base64,")?;
    let mime = match kind {
        "png" => "image/png",
        "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return None,
    };
    (!bytes.is_empty()
        && bytes
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"+/=".contains(&c)))
    .then_some((mime, bytes))
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut file = tempfile::NamedTempFile::new_in(path.parent().expect("data path has a parent"))?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}
