{ runCommand, python3 }:

# The shipped model and MCP-service snapshots are committed repo data under
# catalog/. This derivation only copies them into the package payload and runs
# the same validation gate the packer uses.
runCommand "weave-catalog" {
    nativeBuildInputs = [ python3 ];
} ''
    mkdir -p "$out"
    cp ${../catalog/models.bundled.json} "$out/models.bundled.json"
    cp ${../catalog/mcp-services.bundled.json} "$out/mcp-services.bundled.json"
    python3 ${../scripts/release/bundle_catalog.py} verify --out "$out"
''
