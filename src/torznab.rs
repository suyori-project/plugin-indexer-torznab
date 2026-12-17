use std::collections::HashMap;

use roxmltree::{Document, Node};
use suyori_contracts::buffa::{EnumValue, MessageField};
use suyori_contracts::buffa_types::google::protobuf::Timestamp;
use suyori_contracts::connectrpc::ConnectError;
use suyori_contracts::suyori::common::v1::{CanonicalRef, EpisodeRef, MediaDomain};
use suyori_contracts::suyori::plugin::v1::{ReleaseCandidate, ReleaseProtocol};
use time::OffsetDateTime;
use time::format_description::well_known::{Rfc2822, Rfc3339};
use url::Url;

/// Maximum number of same-origin redirects followed during `.torrent` payload download.
pub(crate) const MAX_REDIRECT_HOPS: usize = 3;

/// Supported ID-first external identifiers for Torznab queries.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct TorznabExternalIds {
    pub anidb: Option<String>,
    pub tvdb: Option<String>,
    pub tmdb: Option<String>,
    pub imdb: Option<String>,
}

impl TorznabExternalIds {
    /// Extract highest-confidence supported IDs from `CanonicalRef.external_ids`.
    pub(crate) fn from_canonical_ref(media: &CanonicalRef) -> Self {
        let mut anidb: Option<(f32, String)> = None;
        let mut tvdb: Option<(f32, String)> = None;
        let mut tmdb: Option<(f32, String)> = None;
        let mut imdb: Option<(f32, String)> = None;

        for ext in &media.external_ids {
            let provider = ext.provider.trim().to_ascii_lowercase();
            let raw = ext.value.trim();
            if raw.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
                continue;
            }
            match provider.as_str() {
                "anidb" | "anidbid" | "anidb_id" => {
                    if let Some(norm) = normalize_numeric_id(raw) {
                        replace_if_higher_confidence(&mut anidb, ext.confidence, norm);
                    }
                }
                "tvdb" | "tvdbid" | "tvdb_id" => {
                    if let Some(norm) = normalize_numeric_id(raw) {
                        replace_if_higher_confidence(&mut tvdb, ext.confidence, norm);
                    }
                }
                "tmdb" | "tmdbid" | "tmdb_id" => {
                    if let Some(norm) = normalize_numeric_id(raw) {
                        replace_if_higher_confidence(&mut tmdb, ext.confidence, norm);
                    }
                }
                "imdb" | "imdbid" | "imdb_id" => {
                    if let Some(norm) = normalize_imdb_digits(raw) {
                        replace_if_higher_confidence(&mut imdb, ext.confidence, norm);
                    }
                }
                _ => {}
            }
        }

        Self {
            anidb: anidb.map(|(_, v)| v),
            tvdb: tvdb.map(|(_, v)| v),
            tmdb: tmdb.map(|(_, v)| v),
            imdb: imdb.map(|(_, v)| v),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.anidb.is_none() && self.tvdb.is_none() && self.tmdb.is_none() && self.imdb.is_none()
    }
}

fn replace_if_higher_confidence(slot: &mut Option<(f32, String)>, confidence: f32, value: String) {
    let replace = match slot {
        None => true,
        Some((existing, _)) => confidence > *existing,
    };
    if replace {
        *slot = Some((confidence, value));
    }
}

fn normalize_numeric_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn normalize_imdb_digits(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let digits = trimmed
        .strip_prefix("tt")
        .or_else(|| trimmed.strip_prefix("TT"))
        .unwrap_or(trimmed);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(digits.to_owned())
}

/// Validate and normalize a Torznab XML endpoint URL.
pub(crate) fn normalize_endpoint_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("endpoint must not be empty".into());
    }
    let mut parsed = Url::parse(trimmed).map_err(|err| format!("invalid endpoint URL: {err}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "endpoint scheme `{}` is not supported (expected http or https)",
            parsed.scheme()
        ));
    }
    if parsed.host_str().is_none() {
        return Err("endpoint URL must include a host".into());
    }
    parsed.set_fragment(None);
    Ok(parsed)
}

/// Format an `egress_hosts_hint` entry (`host` or `host:port`) from a parsed endpoint URL.
pub(crate) fn egress_host_hint(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    match url.port() {
        Some(port) => Some(format!("{host}:{port}")),
        None => Some(host.to_owned()),
    }
}

/// Extract optional `(season, episode)` filters from an `EpisodeRef`.
pub(crate) fn extract_episode_filter(episode: Option<&EpisodeRef>) -> (Option<u32>, Option<u32>) {
    let Some(ep) = episode else {
        return (None, None);
    };
    let ep_num = if ep.episode_number > 0 {
        Some(ep.episode_number)
    } else {
        ep.absolute_number.filter(|&n| n > 0)
    };
    (ep.season_number, ep_num)
}

/// Select the Torznab `t=` query function for a canonical domain and ID set.
pub(crate) fn search_mode_for_domain(
    domain: MediaDomain,
    ids: &TorznabExternalIds,
    has_episode: bool,
) -> &'static str {
    match domain {
        MediaDomain::MEDIA_DOMAIN_MOVIE => "movie",
        MediaDomain::MEDIA_DOMAIN_SHOW => "tvsearch",
        MediaDomain::MEDIA_DOMAIN_ANIME => {
            if has_episode || ids.anidb.is_some() || ids.tvdb.is_some() {
                "tvsearch"
            } else {
                "search"
            }
        }
        MediaDomain::MEDIA_DOMAIN_UNSPECIFIED => "search",
    }
}

/// Build the Torznab `?t=caps&apikey=...` health/capabilities URL.
pub(crate) fn build_caps_url(endpoint: &Url, api_key: &str) -> Url {
    let mut url = endpoint.clone();
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("t", "caps");
        pairs.append_pair("apikey", api_key);
    }
    url
}

/// Build a strictly ID-first Torznab search URL (`?t=tvsearch|movie|search&apikey=...`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_search_url(
    endpoint: &Url,
    api_key: &str,
    mode: &str,
    ids: &TorznabExternalIds,
    season: Option<u32>,
    episode: Option<u32>,
    categories: &[u32],
    limit: u32,
) -> Url {
    let mut url = endpoint.clone();
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("t", mode);
        pairs.append_pair("apikey", api_key);
        pairs.append_pair("extended", "1");
        if let Some(anidb) = &ids.anidb {
            pairs.append_pair("anidb", anidb);
        }
        if let Some(tvdb) = &ids.tvdb {
            pairs.append_pair("tvdbid", tvdb);
        }
        if let Some(tmdb) = &ids.tmdb {
            pairs.append_pair("tmdbid", tmdb);
        }
        if let Some(imdb) = &ids.imdb {
            pairs.append_pair("imdbid", imdb);
        }
        if let Some(s) = season {
            pairs.append_pair("season", &s.to_string());
        }
        if let Some(ep) = episode {
            pairs.append_pair("ep", &ep.to_string());
        }
        if !categories.is_empty() {
            let joined: Vec<String> = categories.iter().map(u32::to_string).collect();
            pairs.append_pair("cat", &joined.join(","));
        }
        if limit > 0 {
            pairs.append_pair("limit", &limit.to_string());
        }
    }
    url
}

/// Structured error returned inside a Torznab XML `<error code="..." description="..."/>` body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TorznabApiError {
    pub code: String,
    pub description: String,
}

impl TorznabApiError {
    pub(crate) fn is_auth_error(&self) -> bool {
        matches!(self.code.trim(), "100" | "101" | "102" | "103" | "104")
    }

    pub(crate) fn to_connect_error(&self) -> ConnectError {
        let code_num: u32 = self.code.trim().parse().unwrap_or(0);
        let msg = format!(
            "Torznab indexer error {}: {}",
            self.code.trim(),
            self.description.trim()
        );
        match code_num {
            100..=199 => ConnectError::unauthenticated(msg),
            200..=299 => ConnectError::invalid_argument(msg),
            300..=399 => ConnectError::not_found(msg),
            400..=499 => ConnectError::resource_exhausted(msg),
            _ => ConnectError::unavailable(msg),
        }
    }
}

/// Errors encountered while parsing Torznab XML responses.
#[derive(Debug)]
pub(crate) enum XmlParseError {
    Api(TorznabApiError),
    Malformed(String),
}

/// Summary parsed from a Torznab `?t=caps` XML response.
#[derive(Debug, Default)]
pub(crate) struct CapsSummary {
    pub server_title: Option<String>,
}

/// Parse a Torznab `?t=caps` XML response.
pub(crate) fn parse_caps_xml(xml: &str) -> Result<CapsSummary, XmlParseError> {
    let doc = Document::parse(xml).map_err(|err| XmlParseError::Malformed(err.to_string()))?;
    let root = doc.root_element();
    if let Some(api_err) = parse_error_element(root) {
        return Err(XmlParseError::Api(api_err));
    }
    if root.tag_name().name() != "caps" {
        return Err(XmlParseError::Malformed(format!(
            "unexpected root XML element `<{}>` (expected `<caps>`)",
            root.tag_name().name()
        )));
    }
    let server_title = root
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "server")
        .and_then(|n| n.attribute("title"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Ok(CapsSummary { server_title })
}

/// Parse a Torznab RSS 2.0 XML response containing `<item>` and `<torznab:attr>` elements.
pub(crate) fn parse_search_xml(
    xml: &str,
    fallback_indexer_name: &str,
) -> Result<Vec<ReleaseCandidate>, XmlParseError> {
    let doc = Document::parse(xml).map_err(|err| XmlParseError::Malformed(err.to_string()))?;
    let root = doc.root_element();
    if let Some(api_err) = parse_error_element(root) {
        return Err(XmlParseError::Api(api_err));
    }

    let channel = root
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "channel")
        .ok_or_else(|| XmlParseError::Malformed("RSS feed missing `<channel>` element".into()))?;

    let channel_title = child_text(channel, "title")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_indexer_name.to_owned());

    let mut candidates = Vec::new();
    for (idx, item) in channel
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "item")
        .enumerate()
    {
        if let Some(cand) = parse_item_node(item, &channel_title, idx) {
            candidates.push(cand);
        }
    }

    Ok(candidates)
}

/// Detect whether raw bytes represent a Torznab `<error .../>` XML document.
pub(crate) fn detect_xml_error_payload(bytes: &[u8]) -> Option<TorznabApiError> {
    let trimmed = trim_ascii_start(bytes);
    if !trimmed.starts_with(b"<?xml") && !trimmed.starts_with(b"<error") {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let doc = Document::parse(text).ok()?;
    parse_error_element(doc.root_element())
}

fn parse_error_element(root: Node<'_, '_>) -> Option<TorznabApiError> {
    if root.tag_name().name() != "error" {
        return None;
    }
    let code = root.attribute("code").unwrap_or("900").trim().to_owned();
    let description = root
        .attribute("description")
        .or_else(|| root.text())
        .unwrap_or("unknown Torznab error")
        .trim()
        .to_owned();
    Some(TorznabApiError { code, description })
}

fn parse_item_node(
    item: Node<'_, '_>,
    indexer_name: &str,
    index: usize,
) -> Option<ReleaseCandidate> {
    let title = child_text(item, "title").unwrap_or_default();
    let guid = child_text(item, "guid").filter(|s| !s.is_empty());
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
            other => {
                attributes.insert(format!("torznab.{other}"), val.to_owned());
            }
        }
    }

    let final_info_hash = info_hash
        .or_else(|| magnet_url.as_deref().and_then(extract_btih_from_magnet))
        .unwrap_or_default();

    let http_payload_uri = enclosure_url.or(link);
    let payload_uri = http_payload_uri.clone().or_else(|| magnet_url.clone())?;

    if title.is_empty() && final_info_hash.is_empty() {
        return None;
    }

    if let Some(magnet) = magnet_url
        && http_payload_uri.is_some()
    {
        attributes.insert("torznab.magneturl".to_owned(), magnet);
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
        .unwrap_or_else(|| format!("torznab:{index}"));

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

/// Extract a BitTorrent infohash (`xt=urn:btih:...`) from a `magnet:` URI.
pub(crate) fn extract_btih_from_magnet(uri: &str) -> Option<String> {
    let parsed = Url::parse(uri).ok()?;
    if parsed.scheme() != "magnet" {
        return None;
    }
    for (k, v) in parsed.query_pairs() {
        if k.eq_ignore_ascii_case("xt") {
            let lower = v.to_ascii_lowercase();
            if let Some(hash) = lower.strip_prefix("urn:btih:") {
                let clean = hash.trim();
                if !clean.is_empty() {
                    return Some(clean.to_owned());
                }
            }
        }
    }
    None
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

/// Validate that a payload URL is HTTP/HTTPS and strictly same-origin with `endpoint`.
pub(crate) fn validate_same_origin_url(endpoint: &Url, raw_uri: &str) -> Result<Url, ConnectError> {
    let trimmed = raw_uri.trim();
    if trimmed.is_empty() {
        return Err(ConnectError::invalid_argument(
            "payload_uri must not be empty",
        ));
    }
    if trimmed.to_ascii_lowercase().starts_with("magnet:") {
        return Err(ConnectError::invalid_argument(
            "magnet URIs cannot be fetched as .torrent payload files",
        ));
    }

    let resolved = if trimmed.starts_with('/') {
        endpoint
            .join(trimmed)
            .map_err(|_| ConnectError::invalid_argument("invalid relative payload_uri"))?
    } else {
        Url::parse(trimmed)
            .map_err(|_| ConnectError::invalid_argument("invalid payload_uri URL"))?
    };

    if !matches!(resolved.scheme(), "http" | "https") {
        return Err(ConnectError::invalid_argument(format!(
            "unsupported payload_uri scheme `{}`",
            resolved.scheme()
        )));
    }
    if !is_same_origin(endpoint, &resolved) {
        return Err(ConnectError::permission_denied(
            "payload_uri origin does not match configured Torznab endpoint",
        ));
    }

    Ok(resolved)
}

/// Check whether two URLs share identical scheme, host, and effective port.
pub(crate) fn is_same_origin(expected: &Url, candidate: &Url) -> bool {
    expected.scheme() == candidate.scheme()
        && expected.host() == candidate.host()
        && expected.port_or_known_default() == candidate.port_or_known_default()
}

/// Append `apikey` query parameter to a download URL if not already present.
pub(crate) fn attach_apikey_query_if_missing(url: &Url, api_key: &str) -> Url {
    let has_apikey = url
        .query_pairs()
        .any(|(k, _)| k.eq_ignore_ascii_case("apikey"));
    if has_apikey {
        return url.clone();
    }
    let mut updated = url.clone();
    updated.query_pairs_mut().append_pair("apikey", api_key);
    updated
}

/// Determine canonical content type and safe filename for a downloaded `.torrent` file.
pub(crate) fn detect_torrent_metadata(
    content_type_header: Option<&str>,
    content_disposition: Option<&str>,
    final_url: &Url,
    candidate_id: &str,
) -> (String, String) {
    let content_type = content_type_header
        .and_then(|raw| raw.split(';').next())
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "application/octet-stream")
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| "application/x-bittorrent".to_owned());

    let filename = content_disposition
        .and_then(parse_content_disposition_filename)
        .or_else(|| {
            final_url
                .path_segments()
                .and_then(|mut segs| segs.next_back())
                .map(sanitize_filename)
                .filter(|s| s.ends_with(".torrent"))
        })
        .unwrap_or_else(|| {
            let base = sanitize_filename(candidate_id);
            let stem = if base.is_empty() { "release" } else { &base };
            if stem.ends_with(".torrent") {
                stem.to_owned()
            } else {
                format!("{stem}.torrent")
            }
        });

    (content_type, filename)
}

fn trim_ascii_start(bytes: &[u8]) -> &[u8] {
    let idx = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    &bytes[idx..]
}

fn parse_content_disposition_filename(header: &str) -> Option<String> {
    for part in header.split(';').skip(1) {
        let trimmed = part.trim();
        if trimmed.to_ascii_lowercase().starts_with("filename=") {
            let value = trimmed
                .get(9..)
                .unwrap_or_default()
                .trim()
                .trim_matches('"');
            let clean = sanitize_filename(value);
            if !clean.is_empty() {
                return Some(clean);
            }
        }
    }
    None
}

fn sanitize_filename(raw: &str) -> String {
    let last_segment = raw.rsplit(['/', '\\']).next().unwrap_or_default().trim();
    last_segment
        .chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\' && *c != '\0')
        .take(180)
        .collect()
}

/// Format a `reqwest::Error` with URL and query parameters stripped to avoid secret leakage.
pub(crate) fn format_http_error(err: reqwest::Error) -> String {
    err.without_url().to_string()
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

        let items = parse_search_xml(xml, "fallback").expect("parse XML");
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
}
