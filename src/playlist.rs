use crate::{
    config::{Config, encode},
    epg,
};

pub fn render(config: &Config, origin: &str) -> String {
    let attribute = |value: &str| value.replace(['"', '\r', '\n'], " ").trim().to_owned();
    let mut output = format!(
        "#EXTM3U x-tvg-url=\"{}\"\n",
        attribute(&format!("{origin}/epg.xml"))
    );
    for channel in &config.channels {
        let source = config
            .epg_sources
            .iter()
            .find(|source| source.id == channel.epg_source_id);
        let id = source
            .filter(|_| !channel.epg_id.is_empty())
            .map(|source| epg::guide_id(source, &channel.epg_id, &config.epg_sources))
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
