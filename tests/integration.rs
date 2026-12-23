//! Contract and wire conformance tests for the Torznab plugin.
mod support;
use http::Uri;
use std::collections::HashMap;
use support::{MockTorznabServer, TEST_API_KEY};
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
use url::Url;

type MemTransport = ServiceTransport<ConnectRpcService<Router>>;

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
                episode_number: Some(3),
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
    assert_eq!(recorded.len(), 3);
    assert!(
        recorded
            .iter()
            .take(2)
            .all(|req| req.target.contains("t=caps"))
    );
    let parsed_query =
        Url::parse(&format!("http://{}{}", server.addr, recorded[2].target)).expect("url");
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
