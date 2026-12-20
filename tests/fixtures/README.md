# Torznab responses

These XML files are responses captured from [Prowlarr](https://github.com/Prowlarr/Prowlarr) 3.1.0.5799 on an isolated network. Its Generic Torznab indexer used a controlled local feed with a synthetic release.

- `torznab-caps.xml` came from `/1/api?t=caps`.
- `torznab-tvsearch.xml` came from `/1/api?t=tvsearch&tvdbid=1234&season=1&ep=5&limit=10&offset=0`.

The service host was replaced with a reserved example host, the API key with `REDACTED`, and the encoded download link with `opaque`. The test server substitutes its own loopback origin and temporary credential. Pagination, alternate capabilities, errors and redirects are test cases constructed separately in `wire.py`.
