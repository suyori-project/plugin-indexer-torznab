use crate::{TorznabPlugin, destination::file_or_proxy, magnet::Topic, request::same_origin};
use crate::{destination::is_file, request::Access};
use reqwest::header::{CONTENT_DISPOSITION, LOCATION};
use suyori_contracts::connectrpc::ConnectError;
use suyori_contracts::suyori::plugin::v1::{
    FetchReleasePayloadRequest, FetchReleasePayloadResponse,
};
use url::Url;

const MAX_REDIRECTS: usize = 3;

/// Resolve against the last hop, while retaining the original endpoint's
/// origin and path when deciding whether this request may use its key.
pub(super) fn payload_url(endpoint: &Url, base: &Url, raw: &str) -> Result<Url, ConnectError> {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(ConnectError::invalid_argument("invalid payload URI"));
    }
    let url = base
        .join(raw)
        .map_err(|_| ConnectError::invalid_argument("invalid payload URI"))?;
    same_origin(endpoint, &url)?;
    if url.path() != endpoint.path() {
        return file_or_proxy(endpoint, url);
    }
    let mut methods = url
        .query_pairs()
        .filter(|(k, _)| k.eq_ignore_ascii_case("t"));
    let mut ids = url
        .query_pairs()
        .filter(|(k, _)| k.eq_ignore_ascii_case("id"));
    if !methods
        .next()
        .is_some_and(|(_, v)| v.eq_ignore_ascii_case("get"))
        || methods.next().is_some()
    {
        return Err(ConnectError::permission_denied("invalid download method"));
    }
    let id = ids
        .next()
        .map(|(_, v)| v)
        .filter(|v| {
            !v.is_empty()
                && v.len() <= 256
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
        .filter(|_| ids.next().is_none())
        .ok_or_else(|| ConnectError::invalid_argument("invalid release ID"))?;
    let mut target = endpoint.clone();
    target
        .query_pairs_mut()
        .append_pair("t", "get")
        .append_pair("id", &id);
    Ok(target)
}

fn magnet(topic: Topic, limit: usize) -> Result<FetchReleasePayloadResponse, ConnectError> {
    let payload = format!("{}\r\n", topic.uri()).into_bytes();
    if payload.len() > limit {
        return Err(ConnectError::resource_exhausted(
            "magnet exceeds payload size limit",
        ));
    }
    Ok(FetchReleasePayloadResponse {
        content_type: "text/uri-list".into(),
        filename: "release.magnet".into(),
        payload,
        ..Default::default()
    })
}

impl TorznabPlugin {
    pub(super) async fn download(
        &self,
        req: FetchReleasePayloadRequest,
    ) -> Result<FetchReleasePayloadResponse, ConnectError> {
        let (base, _) = self.ready_client()?;
        let max = self.inner.max_payload_bytes;
        if let Some(topic) = Topic::from_uri(&req.payload_uri) {
            return magnet(topic, max);
        }
        let mut current = payload_url(base, base, &req.payload_uri)?;
        for hop in 0..=MAX_REDIRECTS {
            let access = if is_file(&current) {
                Access::File
            } else {
                Access::Api
            };
            let response = self.get(current.clone(), access).await?;
            if response.status().is_redirection() {
                if hop == MAX_REDIRECTS {
                    break;
                }
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|s| s.to_str().ok())
                    .ok_or_else(|| ConnectError::unavailable("missing redirect location"))?;
                if let Some(topic) = Topic::from_uri(location) {
                    return magnet(topic, max);
                }
                let next = payload_url(base, &current, location)?;
                if is_file(&current) && !is_file(&next) {
                    return Err(ConnectError::permission_denied(
                        "static files cannot return to the indexer API",
                    ));
                }
                current = next;
                continue;
            }
            let disposition = response
                .headers()
                .get(CONTENT_DISPOSITION)
                .and_then(|s| s.to_str().ok())
                .map(str::to_owned);
            let payload = self.body(response, max).await?;
            if !payload.starts_with(b"d")
                || !payload.ends_with(b"e")
                || !payload.windows(6).any(|w| w == b"4:info")
            {
                return Err(ConnectError::unavailable("unrecognized torrent payload"));
            }
            let filename = filename(
                disposition.as_deref(),
                &current,
                &req.candidate_id,
                self.inner.api_key.expose(),
            );
            return Ok(FetchReleasePayloadResponse {
                content_type: "application/x-bittorrent".into(),
                payload,
                filename,
                ..Default::default()
            });
        }
        Err(ConnectError::failed_precondition(
            "too many indexer redirects",
        ))
    }
}

fn filename(disposition: Option<&str>, url: &Url, candidate: &str, key: &str) -> String {
    let header = disposition.and_then(|s| {
        s.split(';').skip(1).find_map(|part| {
            let (k, v) = part.split_once('=')?;
            k.trim()
                .eq_ignore_ascii_case("filename")
                .then_some(v.trim().trim_matches('"'))
        })
    });
    let path = url
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| s.ends_with(".torrent"));
    let name = header
        .or(path)
        .unwrap_or(candidate)
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    let name = if name.is_empty()
        || name.contains(['?', '#', '&', ':'])
        || name.contains(key)
        || name.chars().any(char::is_control)
    {
        "release"
    } else {
        name
    };
    let name: String = name.chars().take(180).collect();
    if name.to_ascii_lowercase().ends_with(".torrent") {
        name
    } else {
        format!("{name}.torrent")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strip_encoded_case_insensitive_and_duplicate_credentials() {
        let base = Url::parse("https://example.invalid/api").expect("base");
        let url = payload_url(
            &base,
            &base,
            "?t=get&id=9&APIKEy=first&%61pi_key=second&token=third#extra",
        )
        .expect("link");
        assert_eq!(url.as_str(), "https://example.invalid/api?t=get&id=9");
        for forbidden in [
            "https://outside.invalid/download",
            "//user@example.invalid/path",
            "?t=search",
            "?t=get&id=1&t=delete",
            "?t=get&id=1&id=2",
            "?t=get&id=https://example.invalid/path",
        ] {
            assert!(payload_url(&base, &base, forbidden).is_err());
        }
    }
}
