//! Generic Torznab XML indexer plugin for Suyori.
//!
//! Exposes both a library router constructor ([`build_router`]) for in-process mounting
//! and a standalone ConnectRPC binary (`suyori-plugin-indexer-torznab`).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod torznab;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{CONTENT_DISPOSITION, CONTENT_TYPE, LOCATION};
use suyori_contracts::buffa::{EnumValue, MessageField};
use suyori_contracts::buffa_types::google::protobuf::{Struct, value};
use suyori_contracts::connectrpc::{
    ConnectError, Encodable, RequestContext, Response, Router, ServiceRequest, ServiceResult,
};
use suyori_contracts::suyori::common::v1::MediaDomain;
use suyori_contracts::suyori::plugin::v1::{
    FetchReleasePayloadRequest, FetchReleasePayloadResponse, GetIndexerCapabilitiesRequest,
    GetIndexerCapabilitiesResponse, IndexerCapabilities, IndexerPluginService,
    IndexerPluginServiceExt, PluginCategory, PluginManifest, ReleaseCandidate, ReleaseProtocol,
    SearchByIdsRequest, SearchByIdsResponse,
};
use suyori_plugin_sdk::{
    ConfigValidation, HealthReport, ManifestBuilder, PluginLifecycle, PluginServer, SdkError,
    SecretString, read_secret_file,
};
use thiserror::Error;
use url::Url;

use crate::torznab::{
    MAX_REDIRECT_HOPS, TorznabExternalIds, XmlParseError, attach_apikey_query_if_missing,
    build_caps_url, build_search_url, detect_torrent_metadata, detect_xml_error_payload,
    egress_host_hint, extract_episode_filter, format_http_error, is_same_origin,
    normalize_endpoint_url, parse_caps_xml, parse_search_xml, search_mode_for_domain,
    validate_same_origin_url,
};

/// Default upstream HTTP timeout in milliseconds.
pub const DEFAULT_TIMEOUT_MS: u64 = 15_000;

/// Default maximum downloadable `.torrent` payload size (16 MiB).
pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Configuration errors produced while loading [`TorznabConfig`].
#[derive(Debug, Error)]
pub enum TorznabConfigError {
    /// Required environment variable is missing or blank.
    #[error("missing required environment variable `{0}`")]
    MissingEnv(&'static str),

    /// Environment variable value failed validation.
    #[error("invalid value for `{name}`: {reason}")]
    InvalidEnv {
        /// Environment variable name.
        name: &'static str,
        /// Validation error detail.
        reason: String,
    },

    /// Secret file could not be read via `suyori-plugin-sdk`.
    #[error("failed to read API key secret: {0}")]
    Secret(#[from] SdkError),
}

/// Runtime configuration for the generic Torznab XML indexer plugin.
#[derive(Debug, Clone)]
pub struct TorznabConfig {
    /// Torznab XML API endpoint URL (e.g., `https://indexer.example/api`).
    pub endpoint: String,
    /// Torznab API key loaded from a mounted secret file.
    pub api_key: SecretString,
    /// Fallback indexer display name used when RSS `<channel><title>` is empty.
    pub indexer_name: String,
    /// Upstream HTTP request timeout.
    pub timeout: Duration,
    /// Optional Torznab category IDs passed as `cat=...`.
    pub categories: Vec<u32>,
    /// Maximum allowed `.torrent` payload download size in bytes.
    pub max_payload_bytes: usize,
}

impl TorznabConfig {
    /// Construct a configuration from an endpoint URL and preloaded [`SecretString`].
    pub fn new(endpoint: impl Into<String>, api_key: SecretString) -> Self {
        Self {
            endpoint: endpoint.into(),
            api_key,
            indexer_name: "torznab".to_owned(),
            timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
            categories: Vec::new(),
            max_payload_bytes: DEFAULT_MAX_PAYLOAD_BYTES,
        }
    }

    /// Construct a configuration by reading the API key from a `file://` URI or local path.
    pub fn from_secret_file(
        endpoint: impl Into<String>,
        api_key_file: &str,
    ) -> Result<Self, TorznabConfigError> {
        let api_key = read_secret_file(api_key_file)?;
        Ok(Self::new(endpoint, api_key))
    }

    /// Load configuration from standard plugin environment variables.
    ///
    /// Required variables: `TORZNAB_ENDPOINT` and `TORZNAB_API_KEY_FILE`.
    pub fn from_env() -> Result<Self, TorznabConfigError> {
        let endpoint = std::env::var("TORZNAB_ENDPOINT")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .ok_or(TorznabConfigError::MissingEnv("TORZNAB_ENDPOINT"))?;
        normalize_endpoint_url(&endpoint).map_err(|reason| TorznabConfigError::InvalidEnv {
            name: "TORZNAB_ENDPOINT",
            reason,
        })?;

        let api_key_file = std::env::var("TORZNAB_API_KEY_FILE")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .ok_or(TorznabConfigError::MissingEnv("TORZNAB_API_KEY_FILE"))?;
        let api_key = read_secret_file(&api_key_file)?;

        let indexer_name = std::env::var("TORZNAB_INDEXER_NAME")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "torznab".to_owned());

        let timeout_ms = match std::env::var("TORZNAB_TIMEOUT_MS") {
            Ok(raw) if !raw.trim().is_empty() => {
                let parsed: u64 =
                    raw.trim()
                        .parse()
                        .map_err(|err| TorznabConfigError::InvalidEnv {
                            name: "TORZNAB_TIMEOUT_MS",
                            reason: format!("must be a positive integer: {err}"),
                        })?;
                if parsed == 0 {
                    return Err(TorznabConfigError::InvalidEnv {
                        name: "TORZNAB_TIMEOUT_MS",
                        reason: "must be greater than 0".into(),
                    });
                }
                parsed
            }
            _ => DEFAULT_TIMEOUT_MS,
        };

        let categories = match std::env::var("TORZNAB_CATEGORIES") {
            Ok(raw) if !raw.trim().is_empty() => raw
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(|part| {
                    part.parse::<u32>()
                        .map_err(|err| TorznabConfigError::InvalidEnv {
                            name: "TORZNAB_CATEGORIES",
                            reason: format!("invalid category ID `{part}`: {err}"),
                        })
                })
                .collect::<Result<Vec<_>, _>>()?,
            _ => Vec::new(),
        };

        let max_payload_bytes = match std::env::var("TORZNAB_MAX_PAYLOAD_BYTES") {
            Ok(raw) if !raw.trim().is_empty() => {
                let parsed: usize =
                    raw.trim()
                        .parse()
                        .map_err(|err| TorznabConfigError::InvalidEnv {
                            name: "TORZNAB_MAX_PAYLOAD_BYTES",
                            reason: format!("must be a positive integer: {err}"),
                        })?;
                if parsed == 0 {
                    return Err(TorznabConfigError::InvalidEnv {
                        name: "TORZNAB_MAX_PAYLOAD_BYTES",
                        reason: "must be greater than 0".into(),
                    });
                }
                parsed
            }
            _ => DEFAULT_MAX_PAYLOAD_BYTES,
        };

        Ok(Self {
            endpoint,
            api_key,
            indexer_name,
            timeout: Duration::from_millis(timeout_ms),
            categories,
            max_payload_bytes,
        })
    }

    /// Set the fallback display name for this indexer.
    pub fn with_indexer_name(mut self, name: impl Into<String>) -> Self {
        self.indexer_name = name.into();
        self
    }

    /// Override upstream HTTP request timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Restrict searches to specific Torznab category IDs.
    pub fn with_categories(mut self, categories: Vec<u32>) -> Self {
        self.categories = categories;
        self
    }

    /// Override the maximum payload download size in bytes.
    pub fn with_max_payload_bytes(mut self, max_payload_bytes: usize) -> Self {
        self.max_payload_bytes = max_payload_bytes;
        self
    }
}

struct TorznabInner {
    manifest: PluginManifest,
    endpoint: Result<Url, String>,
    api_key: SecretString,
    indexer_name: String,
    categories: Vec<u32>,
    max_payload_bytes: usize,
    http: Result<reqwest::Client, String>,
}

/// ConnectRPC handler implementing `PluginLifecycle` and `IndexerPluginService` for Torznab.
#[derive(Clone)]
pub struct TorznabPlugin {
    inner: Arc<TorznabInner>,
}

impl TorznabPlugin {
    /// Construct a new Torznab plugin handler from [`TorznabConfig`].
    pub fn new(config: TorznabConfig) -> Self {
        let parsed_url = normalize_endpoint_url(&config.endpoint);
        let mut builder = ManifestBuilder::new(
            "indexer_torznab",
            "Torznab Indexer",
            env!("CARGO_PKG_VERSION"),
            "AGPL-3.0-or-later",
        )
        .category(PluginCategory::PLUGIN_CATEGORY_INDEXER)
        .domain(MediaDomain::MEDIA_DOMAIN_ANIME)
        .domain(MediaDomain::MEDIA_DOMAIN_SHOW)
        .domain(MediaDomain::MEDIA_DOMAIN_MOVIE)
        .supports_batching(false);

        if let Ok(url) = &parsed_url
            && let Some(host) = egress_host_hint(url)
        {
            builder = builder.egress_host(host);
        }

        let manifest = builder.build().unwrap_or_else(|_| PluginManifest {
            id: "indexer_torznab".into(),
            name: "Torznab Indexer".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            contract_version: suyori_contracts::CONTRACT_VERSION.into(),
            license_spdx: "AGPL-3.0-or-later".into(),
            categories: vec![EnumValue::from(PluginCategory::PLUGIN_CATEGORY_INDEXER)],
            supported_domains: vec![
                EnumValue::from(MediaDomain::MEDIA_DOMAIN_ANIME),
                EnumValue::from(MediaDomain::MEDIA_DOMAIN_SHOW),
                EnumValue::from(MediaDomain::MEDIA_DOMAIN_MOVIE),
            ],
            ..Default::default()
        });

        let timeout = if config.timeout.is_zero() {
            Duration::from_millis(DEFAULT_TIMEOUT_MS)
        } else {
            config.timeout
        };
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!(
                "suyori-plugin-indexer-torznab/",
                env!("CARGO_PKG_VERSION")
            ))
            .build()
            .map_err(|err| format!("failed to initialize HTTP client: {err}"));

        let max_payload_bytes = if config.max_payload_bytes == 0 {
            DEFAULT_MAX_PAYLOAD_BYTES
        } else {
            config.max_payload_bytes
        };

        Self {
            inner: Arc::new(TorznabInner {
                manifest,
                endpoint: parsed_url,
                api_key: config.api_key,
                indexer_name: config.indexer_name,
                categories: config.categories,
                max_payload_bytes,
                http,
            }),
        }
    }

    fn ready_client(&self) -> Result<(&Url, &reqwest::Client), ConnectError> {
        let endpoint = self
            .inner
            .endpoint
            .as_ref()
            .map_err(|err| ConnectError::failed_precondition(err.clone()))?;
        let http = self
            .inner
            .http
            .as_ref()
            .map_err(|err| ConnectError::internal(err.clone()))?;
        Ok((endpoint, http))
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_search(
        &self,
        endpoint: &Url,
        http: &reqwest::Client,
        mode: &str,
        ids: &TorznabExternalIds,
        season: Option<u32>,
        episode: Option<u32>,
        limit: u32,
    ) -> Result<Vec<ReleaseCandidate>, ConnectError> {
        let url = build_search_url(
            endpoint,
            self.inner.api_key.expose(),
            mode,
            ids,
            season,
            episode,
            &self.inner.categories,
            limit,
        );

        let resp = http
            .get(url)
            .header("X-Api-Key", self.inner.api_key.expose())
            .send()
            .await
            .map_err(|err| {
                ConnectError::unavailable(format!(
                    "Torznab search request failed: {}",
                    format_http_error(err)
                ))
            })?;

        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(ConnectError::unauthenticated(
                "Torznab indexer rejected configured API key",
            ));
        }
        if !status.is_success() {
            return Err(ConnectError::unavailable(format!(
                "Torznab search returned HTTP {}",
                status.as_u16()
            )));
        }

        let body = resp.text().await.map_err(|err| {
            ConnectError::unavailable(format!(
                "failed reading Torznab XML body: {}",
                format_http_error(err)
            ))
        })?;

        parse_search_xml(&body, &self.inner.indexer_name).map_err(|err| match err {
            XmlParseError::Api(api_err) => api_err.to_connect_error(),
            XmlParseError::Malformed(msg) => {
                ConnectError::internal(format!("failed to parse Torznab XML response: {msg}"))
            }
        })
    }
}

impl PluginLifecycle for TorznabPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.inner.manifest
    }

    async fn health_check(&self) -> HealthReport {
        let endpoint = match &self.inner.endpoint {
            Ok(url) => url,
            Err(err) => return HealthReport::unhealthy(err.clone()),
        };
        let http = match &self.inner.http {
            Ok(client) => client,
            Err(err) => return HealthReport::unhealthy(err.clone()),
        };

        let caps_url = build_caps_url(endpoint, self.inner.api_key.expose());
        let response = match http
            .get(caps_url)
            .header("X-Api-Key", self.inner.api_key.expose())
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                return HealthReport::unhealthy(format!(
                    "Torznab health check failed: {}",
                    format_http_error(err)
                ));
            }
        };

        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return HealthReport::unhealthy("Torznab indexer rejected API key")
                .with_detail("http_status", status.as_u16().to_string());
        }
        if !status.is_success() {
            return HealthReport::unhealthy(format!(
                "Torznab caps endpoint returned HTTP {}",
                status.as_u16()
            ))
            .with_detail("http_status", status.as_u16().to_string());
        }

        let xml = match response.text().await {
            Ok(text) => text,
            Err(err) => {
                return HealthReport::unhealthy(format!(
                    "failed reading Torznab caps response: {}",
                    format_http_error(err)
                ));
            }
        };

        match parse_caps_xml(&xml) {
            Ok(summary) => {
                let mut report = HealthReport::healthy("Torznab endpoint reachable");
                if let Some(title) = summary.server_title {
                    report = report.with_detail("server_title", title);
                }
                report
            }
            Err(XmlParseError::Api(api_err)) => {
                let msg = if api_err.is_auth_error() {
                    "Torznab indexer rejected API key".to_owned()
                } else {
                    format!("Torznab endpoint returned error: {}", api_err.description)
                };
                HealthReport::unhealthy(msg).with_detail("torznab_error_code", api_err.code)
            }
            Err(XmlParseError::Malformed(reason)) => {
                HealthReport::degraded(format!("Torznab caps XML malformed: {reason}"))
            }
        }
    }

    async fn validate_config(&self, config: Option<&Struct>) -> ConfigValidation {
        let mut validation = ConfigValidation::ok();

        if let Err(err) = &self.inner.endpoint {
            validation = validation.with_error(format!("runtime endpoint invalid: {err}"));
        }

        let Some(cfg) = config else {
            return validation;
        };

        if let Some(val) = cfg.fields.get("endpoint") {
            match &val.kind {
                Some(value::Kind::StringValue(raw)) => {
                    if let Err(err) = normalize_endpoint_url(raw) {
                        validation = validation.with_error(err);
                    }
                }
                _ => {
                    validation = validation.with_error("endpoint must be a string");
                }
            }
        }

        if let Some(val) = cfg.fields.get("timeout_ms") {
            match &val.kind {
                Some(value::Kind::NumberValue(ms)) if *ms > 0.0 && *ms <= 120_000.0 => {}
                _ => {
                    validation =
                        validation.with_error("timeout_ms must be a number between 1 and 120000");
                }
            }
        }

        if cfg.fields.contains_key("api_key") {
            validation = validation.with_warning(
                "api_key should be supplied via secret_files instead of inline YAML config",
            );
        }

        validation
    }
}

impl IndexerPluginService for TorznabPlugin {
    async fn get_indexer_capabilities<'a>(
        &'a self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, GetIndexerCapabilitiesRequest>,
    ) -> ServiceResult<impl Encodable<GetIndexerCapabilitiesResponse> + Send + use<'a>> {
        Ok(Response::new(GetIndexerCapabilitiesResponse {
            capabilities: MessageField::some(IndexerCapabilities {
                supported_domains: vec![
                    EnumValue::from(MediaDomain::MEDIA_DOMAIN_ANIME),
                    EnumValue::from(MediaDomain::MEDIA_DOMAIN_SHOW),
                    EnumValue::from(MediaDomain::MEDIA_DOMAIN_MOVIE),
                ],
                supported_protocols: vec![EnumValue::from(
                    ReleaseProtocol::RELEASE_PROTOCOL_BITTORRENT,
                )],
                supported_id_providers: vec![
                    "anidb".into(),
                    "tvdb".into(),
                    "tmdb".into(),
                    "imdb".into(),
                ],
                supports_episode_filter: true,
                supports_season_packs: true,
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    async fn search_by_ids<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, SearchByIdsRequest>,
    ) -> ServiceResult<impl Encodable<SearchByIdsResponse> + Send + use<'a>> {
        let req = request.to_owned_message();
        let (endpoint, http) = self.ready_client()?;

        let media = req
            .media
            .as_option()
            .ok_or_else(|| ConnectError::invalid_argument("media reference is required"))?;
        let ids = TorznabExternalIds::from_canonical_ref(media);
        if ids.is_empty() {
            return Err(ConnectError::invalid_argument(
                "at least one supported external ID (anidb, tvdb, tmdb, imdb) is required",
            ));
        }

        let domain = media
            .domain
            .as_known()
            .unwrap_or(MediaDomain::MEDIA_DOMAIN_UNSPECIFIED);
        let (season, episode) = extract_episode_filter(req.episode.as_option());
        let mode = search_mode_for_domain(domain, &ids, req.episode.is_set());

        let primary = self
            .execute_search(endpoint, http, mode, &ids, season, episode, req.max_results)
            .await?;

        let mut candidates = Vec::new();
        let mut seen_ids = HashSet::new();
        for cand in primary {
            if seen_ids.insert(cand.candidate_id.clone()) {
                candidates.push(cand);
            }
        }

        let limit = usize::try_from(req.max_results).unwrap_or(usize::MAX);
        if req.include_season_packs
            && season.is_some()
            && episode.is_some()
            && (limit == 0 || candidates.len() < limit)
        {
            match self
                .execute_search(endpoint, http, mode, &ids, season, None, req.max_results)
                .await
            {
                Ok(pack_items) => {
                    for cand in pack_items {
                        if seen_ids.insert(cand.candidate_id.clone()) {
                            candidates.push(cand);
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "Torznab season-pack supplemental search failed; returning episode results"
                    );
                }
            }
        }

        if limit > 0 && candidates.len() > limit {
            candidates.truncate(limit);
        }

        Ok(Response::new(SearchByIdsResponse {
            candidates,
            ..Default::default()
        }))
    }

    async fn fetch_release_payload<'a>(
        &'a self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, FetchReleasePayloadRequest>,
    ) -> ServiceResult<impl Encodable<FetchReleasePayloadResponse> + Send + use<'a>> {
        let req = request.to_owned_message();
        let (endpoint, http) = self.ready_client()?;

        let validated = validate_same_origin_url(endpoint, &req.payload_uri)?;
        let mut current_url =
            attach_apikey_query_if_missing(&validated, self.inner.api_key.expose());

        let mut final_response = None;
        for hop in 0..=MAX_REDIRECT_HOPS {
            let resp = http
                .get(current_url.clone())
                .header("X-Api-Key", self.inner.api_key.expose())
                .send()
                .await
                .map_err(|err| {
                    ConnectError::unavailable(format!(
                        "Torznab payload fetch failed: {}",
                        format_http_error(err)
                    ))
                })?;

            let status = resp.status();
            if status.is_redirection() {
                if hop == MAX_REDIRECT_HOPS {
                    return Err(ConnectError::failed_precondition(
                        "too many redirects while fetching .torrent payload",
                    ));
                }
                let location = resp
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        ConnectError::unavailable("upstream redirect missing Location header")
                    })?;
                if location.trim().to_ascii_lowercase().starts_with("magnet:") {
                    return Err(ConnectError::failed_precondition(
                        "upstream redirected to a magnet URI instead of a .torrent file",
                    ));
                }
                let next_url = current_url.join(location.trim()).map_err(|_| {
                    ConnectError::unavailable("upstream returned invalid redirect URL")
                })?;
                if !is_same_origin(endpoint, &next_url) {
                    return Err(ConnectError::permission_denied(
                        "refusing cross-origin redirect while fetching .torrent payload",
                    ));
                }
                current_url =
                    attach_apikey_query_if_missing(&next_url, self.inner.api_key.expose());
                continue;
            }

            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                return Err(ConnectError::unauthenticated(
                    "Torznab indexer rejected API key during payload fetch",
                ));
            }
            if status == reqwest::StatusCode::NOT_FOUND {
                return Err(ConnectError::not_found(
                    "release payload not found on Torznab indexer",
                ));
            }
            if !status.is_success() {
                return Err(ConnectError::unavailable(format!(
                    "Torznab payload download returned HTTP {}",
                    status.as_u16()
                )));
            }

            final_response = Some(resp);
            break;
        }

        let mut resp = final_response.ok_or_else(|| {
            ConnectError::internal("payload fetch loop terminated without response")
        })?;

        let content_type_header = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let content_disposition = resp
            .headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);

        if let Some(declared_len) = resp.content_length()
            && usize::try_from(declared_len).map_or(true, |n| n > self.inner.max_payload_bytes)
        {
            return Err(ConnectError::resource_exhausted(format!(
                "release payload exceeds maximum allowed size of {} bytes",
                self.inner.max_payload_bytes
            )));
        }

        let mut payload = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|err| {
            ConnectError::unavailable(format!(
                "failed reading Torznab payload body: {}",
                format_http_error(err)
            ))
        })? {
            if payload.len().saturating_add(chunk.len()) > self.inner.max_payload_bytes {
                return Err(ConnectError::resource_exhausted(format!(
                    "release payload exceeds maximum allowed size of {} bytes",
                    self.inner.max_payload_bytes
                )));
            }
            payload.extend_from_slice(&chunk);
        }

        if payload.is_empty() {
            return Err(ConnectError::unavailable(
                "Torznab indexer returned an empty payload",
            ));
        }
        if let Some(api_err) = detect_xml_error_payload(&payload) {
            return Err(api_err.to_connect_error());
        }

        let (content_type, filename) = detect_torrent_metadata(
            content_type_header.as_deref(),
            content_disposition.as_deref(),
            &current_url,
            &req.candidate_id,
        );

        Ok(Response::new(FetchReleasePayloadResponse {
            content_type,
            payload,
            filename,
            ..Default::default()
        }))
    }
}

/// Assemble a ConnectRPC [`Router`] registering both `PluginService` and `IndexerPluginService`.
pub fn build_router(config: TorznabConfig) -> Router {
    let plugin = TorznabPlugin::new(config);
    PluginServer::with_lifecycle(plugin.clone())
        .register(|router| Arc::new(plugin).register(router))
        .into_router()
}
