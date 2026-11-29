# Bundled catalog snapshots

`models.bundled.json` and `mcp-services.bundled.json` are the snapshots Weave
ships beside the executable: the no-cold-start catalog layer the runtime reads
from its package directory. They are repo data, not build-time downloads, so a
Nix build, a release tarball, and an offline machine all carry identical rows.

Provenance: both files are verbatim copies of the upstream catalog repository
`PrimeIntellect-ai/prime-agent-catalog` at revision
`b90e08807c37ccdfab04eb31b23de6a86dd6e7fe`.

- `models/catalog.v1.json` -> `models.bundled.json`
- `plugins/catalog.v2.json` -> `mcp-services.bundled.json`

To update, copy both files from a newer revision, then run
`python3 scripts/release/bundle_catalog.py verify --out catalog`. The verifier
runs the same gates the release packer runs. `crates/pa-models/tests/parity.rs`
parses the model snapshot against the strict schema and transport pinning, so a
row that no compiled transport can carry fails the test suite.
