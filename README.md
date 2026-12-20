# Suyori Torznab Indexer Plugin

Pre-alpha. The container tests cover all six ConnectRPC methods with captured XML and a controlled HTTP server. See [issue #1](https://github.com/suyori-project/plugin-indexer-torznab/issues/1) for integration status.

Generic Torznab XML indexer plugin for [Suyori](https://github.com/suyori-project), licensed under `AGPL-3.0-or-later`.

The plugin reads [Torznab capabilities](https://torznab.github.io/spec-1.3-draft/torznab/index.html) before each search and uses only advertised query methods and ID parameters. If the indexer accepts no matching ID, a resolved canonical reference and title can enable a text query. The plugin checks the returned titles and requested episode or season locally.

Downloads stay on the configured origin. The plugin sends the mounted key only to the API and its adjacent download proxy. Static `.torrent` requests carry no key or query parameters and cannot redirect back to a credentialed endpoint. A candidate can carry a scrubbed HTTP link for a torrent or a magnet with only a validated exact topic. Fetching a magnet returns one URI in `text/uri-list`. HTTP 429 and XML allowance errors 500 and 501 pause upstream requests for the retry interval, defaulting to 60 seconds.

## Configuration

| Environment variable | Required | Default | Description |
| --- | --- | --- | --- |
| `SUYORI_LISTEN_ADDR` | No | `0.0.0.0:8081` | TCP listen address for ConnectRPC/gRPC traffic |
| `TORZNAB_ENDPOINT` | Yes | — | Torznab XML API endpoint URL (for example `https://indexer.example/api`) |
| `TORZNAB_API_KEY_FILE` | Yes | — | Mounted key file, for example `file:///run/secrets/indexer` |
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
cargo deny check
./tests/container.sh
```

The container test needs Docker or `CONTAINER_RUNTIME=podman` and OpenSSL. It runs the production image on an isolated network, tests failure and recovery, and repeats the startup and search checks after a restart. See the [fixture provenance](tests/fixtures/README.md).
