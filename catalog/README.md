# Bundled model catalog snapshot

`models.bundled.json` is the snapshot Weave ships beside the executable: the
no-cold-start catalog layer the runtime reads from its package directory. It is
repo data, not a build-time download, so a Nix build, a release tarball, and an
offline machine all carry identical rows.

Provenance: the file is a verbatim copy of the upstream catalog repository
`PrimeIntellect-ai/prime-agent-catalog` at revision
`b90e08807c37ccdfab04eb31b23de6a86dd6e7fe`.

- `models/catalog.v1.json` -> `models.bundled.json`

To update, copy the file from a newer revision, then run
`python3 scripts/release/bundle_catalog.py verify --out catalog`. The verifier
runs the same gate the release packer runs. `crates/pa-models/tests/parity.rs`
parses the model snapshot against the strict schema and transport pinning, so a
row that no compiled transport can carry fails the test suite.

The retired MCP service catalog snapshot is not shipped. `docs/provider-mcp-discovery.md`
records the product decision; do not restore a service directory from that
retired data.
