# Suyori Torznab Indexer Plugin

> **Status:** Pre-alpha plugin — paused pending Milestone 1. Verified against loopback mocks only; `?t=caps` parameter enforcement, API key scrubbing from `payload_uri`, enclosure magnet extraction, and HTTP 429 handling are tracked for post-Milestone 1. See [issue #1](https://github.com/suyori-project/plugin-indexer-torznab/issues/1) and the [Suyori Roadmap](https://github.com/orgs/suyori-project/projects/1).

Generic Torznab XML indexer plugin for [Suyori](https://github.com/suyori-project), licensed under `AGPL-3.0-or-later`.

`suyori-plugin-indexer-torznab` translates Suyori's `PluginService` and `IndexerPluginService` ConnectRPC contracts into standard ID-first Torznab XML queries (`t=caps`, `t=tvsearch`, `t=movie`, `t=search`), parses RSS 2.0 items with `<torznab:attr>` metadata, and downloads same-origin `.torrent` release payloads.

## Configuration

| Environment variable | Required | Default | Description |
| --- | --- | --- | --- |
| `SUYORI_LISTEN_ADDR` | No | `0.0.0.0:8081` | TCP listen address for ConnectRPC/gRPC traffic |
| `TORZNAB_ENDPOINT` | Yes | — | Torznab XML API endpoint URL (for example `https://indexer.example/api`) |
| `TORZNAB_API_KEY_FILE` | Yes | — | `file://` URI or local path containing the Torznab API key |
| `TORZNAB_INDEXER_NAME` | No | `torznab` | Fallback indexer display name when RSS `<channel><title>` is absent |
| `TORZNAB_TIMEOUT_MS` | No | `15000` | Upstream HTTP request timeout in milliseconds |
| `TORZNAB_CATEGORIES` | No | — | Optional comma-separated Torznab category IDs (`cat=...`) |
| `TORZNAB_MAX_PAYLOAD_BYTES` | No | `16777216` | Maximum downloadable `.torrent` payload size in bytes |

## Links

- Operator setup and configuration guides: [`suyori-project/docs`](https://github.com/suyori-project/docs)
- Protobuf and ConnectRPC v1 contracts: [`suyori-project/contracts`](https://github.com/suyori-project/contracts)

## Building and Testing

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```
