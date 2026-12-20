//! Canonical BEP 9/52 topics. Do not forward trackers, web seeds or opaque query data.

use data_encoding::{BASE32_NOPAD_NOCASE, HEXLOWER};
use url::Url;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Topic {
    Btih(String),
    Btmh(String),
}

impl Topic {
    pub(super) fn from_hash(value: &str) -> Option<Self> {
        let hash = value.trim();
        match hash.len() {
            40 if hash.bytes().all(|b| b.is_ascii_hexdigit()) => {
                Some(Self::Btih(hash.to_ascii_lowercase()))
            }
            32 => BASE32_NOPAD_NOCASE
                .decode(hash.as_bytes())
                .ok()
                .map(|bytes| Self::Btih(HEXLOWER.encode(&bytes))),
            68 if hash.starts_with("1220") && hash.bytes().all(|b| b.is_ascii_hexdigit()) => {
                Some(Self::Btmh(hash.to_ascii_lowercase()))
            }
            _ => None,
        }
    }

    pub(super) fn from_urn(raw: &str) -> Option<Self> {
        let value = raw.to_ascii_lowercase();
        if let Some(h) = value.strip_prefix("urn:btih:") {
            Self::from_hash(h).filter(|v| matches!(v, Self::Btih(_)))
        } else {
            Self::from_hash(value.strip_prefix("urn:btmh:")?).filter(|v| matches!(v, Self::Btmh(_)))
        }
    }

    pub(super) fn from_uri(raw: &str) -> Option<Self> {
        let uri = Url::parse(raw).ok()?;
        if uri.scheme() != "magnet" || uri.host().is_some() || !uri.path().is_empty() {
            return None;
        }
        // Hybrid torrents expose both exact topics. Prefer v1 for legacy clients.
        uri.query_pairs()
            .filter(|(k, _)| k.eq_ignore_ascii_case("xt"))
            .filter_map(|(_, v)| Self::from_urn(&v))
            .min_by_key(|v| matches!(v, Self::Btmh(_)))
    }

    pub(super) fn hash(&self) -> &str {
        match self {
            Self::Btih(h) | Self::Btmh(h) => h,
        }
    }

    pub(super) fn urn(&self) -> String {
        match self {
            Self::Btih(h) => format!("urn:btih:{h}"),
            Self::Btmh(h) => format!("urn:btmh:{h}"),
        }
    }

    pub(super) fn uri(&self) -> String {
        format!("magnet:?xt={}", self.urn())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_topics_prefer_v1_and_drop_unrelated_parameters() {
        let base32 = "AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH";
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let multihash = format!("1220{}", "AF".repeat(32));
        let magnet = format!(
            "magnet:?xt=urn:btmh:{multihash}&xt=urn%3Abtih%3A{base32}&tr=https%3A%2F%2Fexample.invalid"
        );
        let topic = Topic::from_uri(&magnet).expect("hybrid topic");
        assert_eq!(topic.hash(), hash);
        assert_eq!(topic.uri(), format!("magnet:?xt=urn:btih:{hash}"));
        assert_eq!(
            Topic::from_uri(&format!("magnet:?xt=urn:btmh:{multihash}")),
            Some(Topic::Btmh(multihash.to_ascii_lowercase()))
        );
        for bad in [
            "urn:btih:ff",
            "urn:btmh:1220",
            "urn:btih:0123456789abcdef0123456789abcdef0123456z",
        ] {
            assert!(Topic::from_urn(bad).is_none());
        }
    }
}
