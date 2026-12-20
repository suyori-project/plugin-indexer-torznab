use roxmltree::Node;
use std::collections::HashMap;
use suyori_contracts::buffa::{EnumValue, MessageField};
use suyori_contracts::buffa_types::google::protobuf::Timestamp;
use suyori_contracts::connectrpc::ConnectError;
use suyori_contracts::suyori::plugin::v1::{ReleaseCandidate, ReleaseProtocol};
use time::OffsetDateTime;
use time::format_description::well_known::{Rfc2822, Rfc3339};
use url::Url;

use crate::{download::payload_url, magnet::Topic, request::document};

pub(super) struct Page {
    pub(super) candidates: Vec<ReleaseCandidate>,
    pub(super) count: u32,
    pub(super) total: Option<u32>,
    pub(super) offset: Option<u32>,
}

pub(super) fn parse_search_xml(
    xml: &str,
    base: &Url,
    fallback: &str,
    key: &str,
) -> Result<Page, ConnectError> {
    let doc = document(xml)?;
    let root = doc.root_element();
    if root.tag_name().name() != "rss" {
        return Err(ConnectError::unavailable("expected RSS response"));
    }
    let channel = root
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "channel")
        .ok_or_else(|| ConnectError::unavailable("missing RSS channel"))?;
    let name = child_text(channel, "title")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback.to_owned());
    let metadata = channel
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "response");
    let number = |attr| {
        metadata
            .and_then(|n| n.attribute(attr))
            .and_then(|s| s.parse().ok())
    };
    let mut page = Page {
        candidates: vec![],
        count: 0,
        total: number("total"),
        offset: number("offset"),
    };
    for item in channel
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "item")
    {
        page.count += 1;
        if let Some(release) = parse_item_node(item, &name, base, key) {
            page.candidates.push(release);
        }
    }
    Ok(page)
}

fn safe_guid(raw: String) -> Option<String> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    if let Ok(mut url) = Url::parse(&raw) {
        if !matches!(url.scheme(), "https" | "http")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        url.set_query(None);
        url.set_fragment(None);
        return Some(url.into());
    }
    (!raw.contains(['?', '#', '&', '='])).then_some(raw)
}

fn parse_item_node(
    item: Node<'_, '_>,
    indexer_name: &str,
    base: &Url,
    key: &str,
) -> Option<ReleaseCandidate> {
    let title = child_text(item, "title").unwrap_or_default();
    let guid = child_text(item, "guid").and_then(safe_guid);
    let link = child_text(item, "link").filter(|s| !s.is_empty());
    let pub_date = child_text(item, "pubDate").filter(|s| !s.is_empty());
    let size_elem = child_text(item, "size").and_then(|s| s.parse::<u64>().ok());

    let enclosure = item
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "enclosure");
    let enclosure_url = enclosure
        .and_then(|n| n.attribute("url"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let enclosure_len = enclosure
        .and_then(|n| n.attribute("length"))
        .and_then(|s| s.trim().parse::<u64>().ok());

    let mut info_hash: Option<String> = None;
    let mut magnet_url: Option<String> = None;
    let mut seeders: Option<u32> = None;
    let mut explicit_leechers: Option<u32> = None;
    let mut peers: Option<u32> = None;
    let mut grabs: Option<u32> = None;
    let mut attr_size: Option<u64> = None;
    let mut categories: Vec<String> = Vec::new();
    let mut languages: Vec<String> = Vec::new();
    let mut attributes: HashMap<String, String> = HashMap::new();

    for child in item.children().filter(|n| n.is_element()) {
        if child.tag_name().name() != "attr" {
            continue;
        }
        let Some(name) = child.attribute("name").map(str::trim) else {
            continue;
        };
        let Some(val) = child.attribute("value").map(str::trim) else {
            continue;
        };
        if name.is_empty() || val.is_empty() {
            continue;
        }

        match name.to_ascii_lowercase().as_str() {
            "infohash" => {
                info_hash = Some(val.to_ascii_lowercase());
            }
            "seeders" => {
                seeders = val.parse::<u32>().ok();
            }
            "leechers" => {
                explicit_leechers = val.parse::<u32>().ok();
            }
            "peers" => {
                peers = val.parse::<u32>().ok();
                attributes.insert("torznab.peers".to_owned(), val.to_owned());
            }
            "grabs" => {
                grabs = val.parse::<u32>().ok();
            }
            "size" => {
                attr_size = val.parse::<u64>().ok();
            }
            "magneturl" => {
                magnet_url = Some(val.to_owned());
            }
            "category" => {
                if !categories.iter().any(|c| c == val) {
                    categories.push(val.to_owned());
                }
            }
            "language" | "subs" => {
                for lang in val
                    .split([',', '/', ';'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if !languages.iter().any(|l| l.eq_ignore_ascii_case(lang)) {
                        languages.push(lang.to_owned());
                    }
                }
            }
            other @ ("files"
            | "downloadvolumefactor"
            | "uploadvolumefactor"
            | "minimumratio"
            | "minimumseedtime"
            | "imdbid"
            | "tmdbid"
            | "tvdbid"
            | "anidb"
            | "year"
            | "season"
            | "episode"
            | "freeleech"
            | "genre"
            | "resolution"
            | "source"
            | "codec"
            | "group")
                if !val.contains(['?', '&', '=']) =>
            {
                attributes.insert(format!("torznab.{other}"), val.to_owned());
            }
            _ => {}
        }
    }

    let topic = info_hash.as_deref().and_then(Topic::from_hash).or_else(|| {
        [
            magnet_url.as_deref(),
            enclosure_url.as_deref(),
            link.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find_map(Topic::from_uri)
    });
    let final_info_hash = topic
        .as_ref()
        .map(|topic| topic.hash().to_owned())
        .unwrap_or_default();
    let http_payload_uri = [
        enclosure_url.as_deref(),
        link.as_deref(),
        magnet_url.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find_map(|url| payload_url(base, base, url).ok())
    .map(String::from);
    let payload_uri = http_payload_uri.or_else(|| topic.as_ref().map(Topic::uri))?;
    if title.is_empty() && final_info_hash.is_empty() {
        return None;
    }
    if let Some(topic) = topic
        && !payload_uri.starts_with("magnet:")
    {
        attributes.insert("torznab.magneturl".to_owned(), topic.uri());
    }
    if let Some(g) = &guid {
        attributes.insert("torznab.guid".to_owned(), g.clone());
    }
    if !categories.is_empty() {
        attributes.insert("torznab.categories".to_owned(), categories.join(","));
    }

    let leechers = explicit_leechers
        .or_else(|| peers.map(|total| seeders.map_or(total, |s| total.saturating_sub(s))));

    let size_bytes = attr_size.or(size_elem).or(enclosure_len).unwrap_or(0);

    let published_at = pub_date
        .as_deref()
        .and_then(parse_rss_timestamp)
        .map(MessageField::some)
        .unwrap_or_else(MessageField::none);

    let candidate_id = guid
        .or_else(|| (!final_info_hash.is_empty()).then(|| final_info_hash.clone()))
        .unwrap_or_else(|| format!("torznab:{title}"));

    if [&candidate_id, &title, &payload_uri]
        .into_iter()
        .chain(languages.iter())
        .chain(attributes.values())
        .map(String::as_str)
        .chain([indexer_name])
        .any(|s| s.contains(key) || s.to_ascii_lowercase().contains("apikey="))
    {
        return None;
    }
    Some(ReleaseCandidate {
        candidate_id,
        title,
        protocol: EnumValue::from(ReleaseProtocol::RELEASE_PROTOCOL_BITTORRENT),
        indexer_name: indexer_name.to_owned(),
        size_bytes,
        published_at,
        info_hash: final_info_hash,
        payload_uri,
        seeders,
        leechers,
        grabs,
        languages,
        attributes: attributes.into_iter().collect(),
        ..Default::default()
    })
}

fn child_text(node: Node<'_, '_>, tag: &str) -> Option<String> {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name() == tag)
        .and_then(|n| n.text())
        .map(str::trim)
        .map(str::to_owned)
}

/// Parse RSS 2.0 `<pubDate>` (RFC 2822, with RFC 3339 fallback) into a Protobuf `Timestamp`.
pub(crate) fn parse_rss_timestamp(raw: &str) -> Option<Timestamp> {
    let trimmed = raw.trim();
    let normalized = if let Some(prefix) = trimmed.strip_suffix(" UTC") {
        format!("{prefix} +0000")
    } else {
        trimmed.to_owned()
    };
    let dt = OffsetDateTime::parse(&normalized, &Rfc2822)
        .or_else(|_| OffsetDateTime::parse(trimmed, &Rfc3339))
        .ok()?;
    Some(Timestamp {
        seconds: dt.unix_timestamp(),
        nanos: i32::try_from(dt.nanosecond()).unwrap_or(0),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_torznab_rss_items_and_attrs() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <title>Generic Torznab</title>
    <item>
      <title>Example.Anime.01.1080p.WEB-DL-GRP</title>
      <guid>tor-item-1</guid>
      <pubDate>Fri, 14 Feb 2025 18:30:00 +0000</pubDate>
      <enclosure url="http://indexer.example.invalid/download/1.torrent" length="1024" type="application/x-bittorrent" />
      <torznab:attr name="infohash" value="ABCDEF0123456789ABCDEF0123456789ABCDEF01" />
      <torznab:attr name="seeders" value="40" />
      <torznab:attr name="peers" value="52" />
      <torznab:attr name="grabs" value="150" />
      <torznab:attr name="size" value="1450000000" />
      <torznab:attr name="magneturl" value="magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01" />
      <torznab:attr name="category" value="5070" />
    </item>
  </channel>
</rss>"#;

        let base = Url::parse("http://indexer.example.invalid/api").expect("base");
        let items = parse_search_xml(xml, &base, "fallback", "redacted")
            .expect("parse XML")
            .candidates;
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.candidate_id, "tor-item-1");
        assert_eq!(item.indexer_name, "Generic Torznab");
        assert_eq!(item.size_bytes, 1_450_000_000);
        assert_eq!(item.seeders, Some(40));
        assert_eq!(item.leechers, Some(12));
        assert_eq!(item.grabs, Some(150));
        assert_eq!(item.info_hash, "abcdef0123456789abcdef0123456789abcdef01");
        assert!(item.published_at.is_set());
    }

    #[test]
    fn live_release_scrubs_both_link_and_enclosure() {
        let base = Url::parse("http://prowlarr.example.invalid:9696/1/api").expect("base");
        let page = parse_search_xml(
            include_str!("../tests/fixtures/torznab-tvsearch.xml"),
            &base,
            "fallback",
            "REDACTED",
        )
        .expect("live response");
        let release = &page.candidates[0];
        assert_eq!(release.seeders, Some(14));
        assert_eq!(release.leechers, Some(2));
        assert_eq!(release.attributes["torznab.categories"], "5040,105040");
        assert!(
            release
                .payload_uri
                .contains("/1/download?link=opaque&file=")
        );
        assert!(!format!("{release:?}").contains("REDACTED"));
    }
    #[test]
    fn picks_up_topics_in_links_enclosures_and_attributes() {
        let base = Url::parse("https://example.invalid/api").expect("base");
        let uri = "magnet:?xt=urn:btih:AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH&amp;tr=https://example.invalid/REDACTED";
        for element in [
            format!("<link>{uri}</link>"),
            format!(r#"<enclosure url="{uri}"/>"#),
            format!(r#"<attr name="magneturl" value="{uri}"/>"#),
        ] {
            let xml = format!(
                "<rss><channel><item><title>Example</title>{element}</item></channel></rss>"
            );
            let page = parse_search_xml(&xml, &base, "fallback", "REDACTED").expect("magnet");
            let release = &page.candidates[0];
            assert_eq!(
                release.info_hash,
                "0123456789abcdef0123456789abcdef01234567"
            );
            assert_eq!(
                release.payload_uri,
                format!("magnet:?xt=urn:btih:{}", release.info_hash)
            );
        }
    }
}
