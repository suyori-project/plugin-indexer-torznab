//! Integration and contract conformance tests for `suyori-plugin-indexer-torznab`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use http::Uri;
use suyori_contracts::buffa::{EnumValue, MessageField};
use suyori_contracts::connectrpc::client::{ClientConfig, ServiceTransport};
use suyori_contracts::connectrpc::{ConnectRpcService, ErrorCode, Protocol, Router};
use suyori_contracts::suyori::common::v1::{
    CanonicalRef, EpisodeRef, ExternalId, HealthState, MediaDomain,
};
use suyori_contracts::suyori::plugin::v1::{
    FetchReleasePayloadRequest, GetIndexerCapabilitiesRequest, GetManifestRequest,
    HealthCheckRequest, IndexerPluginServiceClient, PluginCategory, PluginServiceClient,
    ReleaseProtocol, SearchByIdsRequest,
};
use suyori_plugin_indexer_torznab::{TorznabConfig, build_router};
use suyori_plugin_sdk::SecretString;
use suyori_plugin_sdk::conformance::assert_plugin_conformance;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use url::Url;

const TEST_API_KEY: &str = "test-torznab-key";

type MemTransport = ServiceTransport<ConnectRpcService<Router>>;

#[derive(Debug, Clone)]
struct RecordedRequest {
    target: String,
    headers: HashMap<String, String>,
}

struct MockResponse {
    status: u16,
    reason: &'static str,
    content_type: &'static str,
    extra_headers: Vec<(String, String)>,
    body: Vec<u8>,
}

struct MockTorznabServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl MockTorznabServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock Torznab listener");
        let addr = listener.local_addr().expect("mock local_addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_clone = Arc::clone(&requests);
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        let Ok((mut stream, _)) = accepted else { break };
                        let reqs = Arc::clone(&reqs_clone);
                        let addr_str = addr.to_string();
                        tokio::spawn(async move {
                            let Some(req) = read_http_request(&mut stream).await else {
                                return;
                            };
                            reqs.lock().expect("lock requests").push(req.clone());
                            let resp = handle_mock_request(&addr_str, &req);
                            let mut raw = format!(
                                "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                                resp.status,
                                resp.reason,
                                resp.content_type,
                                resp.body.len()
                            )
                            .into_bytes();
                            for (k, v) in resp.extra_headers {
                                raw.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
                            }
                            raw.extend_from_slice(b"\r\n");
                            raw.extend_from_slice(&resp.body);
                            let _ = stream.write_all(&raw).await;
                            let _ = stream.shutdown().await;
                        });
                    }
                }
            }
        });

        Self {
            addr,
            requests,
            shutdown_tx: Some(shutdown_tx),
        }
    }

    fn endpoint(&self) -> String {
        format!("http://{}/api", self.addr)
    }

    fn recorded_requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().expect("lock requests").clone()
    }
}

impl Drop for MockTorznabServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<RecordedRequest> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 32 * 1024 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.split("\r\n");
    let first_line = lines.next()?;
    let mut parts = first_line.split_whitespace();
    let _method = parts.next()?;
    let target = parts.next()?.to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    Some(RecordedRequest { target, headers })
}

fn handle_mock_request(addr: &str, req: &RecordedRequest) -> MockResponse {
    let parsed = Url::parse(&format!("http://{addr}{}", req.target)).expect("parse target URL");
    let params: HashMap<String, String> = parsed.query_pairs().into_owned().collect();

    let key_valid = params.get("apikey").is_some_and(|v| v == TEST_API_KEY)
        || req
            .headers
            .get("x-api-key")
            .is_some_and(|v| v == TEST_API_KEY);

    if !key_valid {
        return MockResponse {
            status: 200,
            reason: "OK",
            content_type: "application/xml",
            extra_headers: Vec::new(),
            body: br#"<?xml version="1.0" encoding="UTF-8"?><error code="100" description="Incorrect user credentials" />"#
                .to_vec(),
        };
    }

    if parsed.path() == "/download/item-1.torrent" {
        return MockResponse {
            status: 200,
            reason: "OK",
            content_type: "application/x-bittorrent",
            extra_headers: vec![(
                "Content-Disposition".into(),
                "attachment; filename=\"Example.Anime.01.torrent\"".into(),
            )],
            body: b"d8:announce26:http://tracker.example/ann4:infod4:name11:example.mkvee".to_vec(),
        };
    }

    match params.get("t").map(String::as_str) {
        Some("caps") => MockResponse {
            status: 200,
            reason: "OK",
            content_type: "application/xml",
            extra_headers: Vec::new(),
            body: br#"<?xml version="1.0" encoding="UTF-8"?><caps><server title="Mock Torznab" /></caps>"#
                .to_vec(),
        },
        Some("tvsearch" | "movie" | "search") => {
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <title>Mock Torznab Feed</title>
    <item>
      <title>Example.Anime.01.1080p.WEB-DL-GRP</title>
      <guid>tz-cand-1</guid>
      <link>http://{addr}/download/item-1.torrent</link>
      <pubDate>Fri, 14 Feb 2025 18:30:00 +0000</pubDate>
      <enclosure url="http://{addr}/download/item-1.torrent" length="1500000000" type="application/x-bittorrent" />
      <torznab:attr name="infohash" value="0123456789ABCDEF0123456789ABCDEF01234567" />
      <torznab:attr name="seeders" value="95" />
      <torznab:attr name="peers" value="110" />
      <torznab:attr name="grabs" value="420" />
      <torznab:attr name="size" value="1520000000" />
      <torznab:attr name="magneturl" value="magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567" />
      <torznab:attr name="category" value="5070" />
    </item>
  </channel>
</rss>"#
            );
            MockResponse {
                status: 200,
                reason: "OK",
                content_type: "application/rss+xml",
                extra_headers: Vec::new(),
                body: xml.into_bytes(),
            }
        }
        _ => MockResponse {
            status: 404,
            reason: "Not Found",
            content_type: "text/plain",
            extra_headers: Vec::new(),
            body: b"not found".to_vec(),
        },
    }
}

fn in_memory_clients(
    config: TorznabConfig,
) -> (
    PluginServiceClient<MemTransport>,
    IndexerPluginServiceClient<MemTransport>,
) {
    let router = build_router(config);
    let transport = ServiceTransport::new(ConnectRpcService::new(router));
    let base_uri: Uri = "http://localhost".parse().expect("valid synthetic URI");
    let client_cfg = ClientConfig::new(base_uri).with_protocol(Protocol::Connect);
    (
        PluginServiceClient::new(transport.clone(), client_cfg.clone()),
        IndexerPluginServiceClient::new(transport, client_cfg),
    )
}

#[tokio::test]
async fn plugin_conformance_and_health_checks_pass() {
    let server = MockTorznabServer::start().await;
    let dir = std::env::temp_dir().join(format!("suyori-torznab-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let secret_path = dir.join("api-key");
    std::fs::write(&secret_path, format!("{TEST_API_KEY}\n")).expect("write key");

    let cfg = TorznabConfig::from_secret_file(
        server.endpoint(),
        &format!("file://{}", secret_path.display()),
    )
    .expect("load config from secret file");

    assert_plugin_conformance(build_router(cfg.clone()))
        .await
        .expect("conformance should pass");

    let (plugin_client, _) = in_memory_clients(cfg);
    let manifest = plugin_client
        .get_manifest(GetManifestRequest::default())
        .await
        .expect("GetManifest")
        .into_view()
        .to_owned_message()
        .manifest
        .into_option()
        .expect("manifest");
    assert_eq!(manifest.id, "indexer_torznab");
    assert_eq!(manifest.license_spdx, "AGPL-3.0-or-later");
    assert_eq!(
        manifest.categories,
        vec![EnumValue::from(PluginCategory::PLUGIN_CATEGORY_INDEXER)]
    );
    assert_eq!(
        manifest.supported_domains,
        vec![
            EnumValue::from(MediaDomain::MEDIA_DOMAIN_ANIME),
            EnumValue::from(MediaDomain::MEDIA_DOMAIN_SHOW),
            EnumValue::from(MediaDomain::MEDIA_DOMAIN_MOVIE),
        ]
    );

    let health = plugin_client
        .health_check(HealthCheckRequest::default())
        .await
        .expect("HealthCheck")
        .into_view()
        .to_owned_message();
    assert_eq!(
        health.state,
        EnumValue::from(HealthState::HEALTH_STATE_HEALTHY)
    );

    // Invalid key returns unhealthy via XML <error code="100"/>
    let (bad_client, _) = in_memory_clients(TorznabConfig::new(
        server.endpoint(),
        SecretString::new("wrong-key"),
    ));
    let bad_health = bad_client
        .health_check(HealthCheckRequest::default())
        .await
        .expect("HealthCheck bad key")
        .into_view()
        .to_owned_message();
    assert_eq!(
        bad_health.state,
        EnumValue::from(HealthState::HEALTH_STATE_UNHEALTHY)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn search_by_ids_and_fetch_release_payload_work_end_to_end() {
    let server = MockTorznabServer::start().await;
    let (_, indexer_client) = in_memory_clients(
        TorznabConfig::new(server.endpoint(), SecretString::new(TEST_API_KEY))
            .with_categories(vec![5070]),
    );

    let caps = indexer_client
        .get_indexer_capabilities(GetIndexerCapabilitiesRequest::default())
        .await
        .expect("GetIndexerCapabilities")
        .into_view()
        .to_owned_message()
        .capabilities
        .into_option()
        .expect("capabilities");
    assert_eq!(
        caps.supported_protocols,
        vec![EnumValue::from(
            ReleaseProtocol::RELEASE_PROTOCOL_BITTORRENT
        )]
    );
    assert_eq!(
        caps.supported_id_providers,
        vec!["anidb", "tvdb", "tmdb", "imdb"]
    );

    let search = indexer_client
        .search_by_ids(SearchByIdsRequest {
            media: MessageField::some(CanonicalRef {
                canonical_id: "0194f000-0000-7000-8000-000000000010".into(),
                domain: EnumValue::from(MediaDomain::MEDIA_DOMAIN_ANIME),
                external_ids: vec![
                    ExternalId {
                        provider: "anidb".into(),
                        value: "12345".into(),
                        confidence: 1.0,
                        ..Default::default()
                    },
                    ExternalId {
                        provider: "tvdb".into(),
                        value: "81189".into(),
                        confidence: 0.9,
                        ..Default::default()
                    },
                    ExternalId {
                        provider: "tmdb".into(),
                        value: "1396".into(),
                        confidence: 0.9,
                        ..Default::default()
                    },
                    ExternalId {
                        provider: "imdb".into(),
                        value: "tt0903747".into(),
                        confidence: 0.9,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            episode: MessageField::some(EpisodeRef {
                canonical_episode_id: "0194f000-0000-7000-8000-000000000011".into(),
                canonical_media_id: "0194f000-0000-7000-8000-000000000010".into(),
                season_number: Some(1),
                episode_number: 3,
                ..Default::default()
            }),
            include_season_packs: false,
            max_results: 20,
            ..Default::default()
        })
        .await
        .expect("SearchByIds")
        .into_view()
        .to_owned_message();

    assert_eq!(search.candidates.len(), 1);
    let cand = &search.candidates[0];
    assert_eq!(cand.candidate_id, "tz-cand-1");
    assert_eq!(cand.indexer_name, "Mock Torznab Feed");
    assert_eq!(
        cand.protocol,
        EnumValue::from(ReleaseProtocol::RELEASE_PROTOCOL_BITTORRENT)
    );
    assert_eq!(cand.size_bytes, 1_520_000_000);
    assert_eq!(cand.seeders, Some(95));
    assert_eq!(cand.leechers, Some(15));
    assert_eq!(cand.grabs, Some(420));
    assert_eq!(cand.info_hash, "0123456789abcdef0123456789abcdef01234567");
    assert!(cand.published_at.is_set());

    // Verify exact ID-first query parameters sent to Torznab server
    let recorded = server.recorded_requests();
    assert_eq!(recorded.len(), 1);
    let parsed_query =
        Url::parse(&format!("http://{}{}", server.addr, recorded[0].target)).expect("url");
    let qp: HashMap<String, String> = parsed_query.query_pairs().into_owned().collect();
    assert_eq!(qp.get("t").map(String::as_str), Some("tvsearch"));
    assert_eq!(qp.get("apikey").map(String::as_str), Some(TEST_API_KEY));
    assert_eq!(qp.get("anidb").map(String::as_str), Some("12345"));
    assert_eq!(qp.get("tvdbid").map(String::as_str), Some("81189"));
    assert_eq!(qp.get("tmdbid").map(String::as_str), Some("1396"));
    assert_eq!(qp.get("imdbid").map(String::as_str), Some("0903747"));
    assert_eq!(qp.get("season").map(String::as_str), Some("1"));
    assert_eq!(qp.get("ep").map(String::as_str), Some("3"));
    assert_eq!(qp.get("cat").map(String::as_str), Some("5070"));

    // Fetch .torrent payload bytes
    let fetched = indexer_client
        .fetch_release_payload(FetchReleasePayloadRequest {
            candidate_id: cand.candidate_id.clone(),
            payload_uri: cand.payload_uri.clone(),
            ..Default::default()
        })
        .await
        .expect("FetchReleasePayload")
        .into_view()
        .to_owned_message();
    assert_eq!(fetched.content_type, "application/x-bittorrent");
    assert_eq!(fetched.filename, "Example.Anime.01.torrent");
    assert!(fetched.payload.starts_with(b"d8:announce"));

    // Reject cross-origin payload download
    let cross_err = indexer_client
        .fetch_release_payload(FetchReleasePayloadRequest {
            candidate_id: "evil".into(),
            payload_uri: "http://evil.example.invalid/item.torrent".into(),
            ..Default::default()
        })
        .await
        .expect_err("cross-origin URI must be rejected");
    assert_eq!(cross_err.code, ErrorCode::PermissionDenied);

    // Reject search with no supported IDs
    let no_ids_err = indexer_client
        .search_by_ids(SearchByIdsRequest {
            media: MessageField::some(CanonicalRef {
                canonical_id: "0194f000-0000-7000-8000-000000000099".into(),
                domain: EnumValue::from(MediaDomain::MEDIA_DOMAIN_MOVIE),
                external_ids: vec![],
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .expect_err("search without IDs must fail");
    assert_eq!(no_ids_err.code, ErrorCode::InvalidArgument);
}
