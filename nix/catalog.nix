{ runCommand, python3 }:

# The shipped model snapshot is committed repo data under catalog/. This
# derivation only copies it into the package payload and runs the same
# validation gate the packer uses.
runCommand "weave-catalog" {
    nativeBuildInputs = [ python3 ];
} ''
    mkdir -p "$out"
    cp ${../catalog/models.bundled.json} "$out/models.bundled.json"
    python3 ${../scripts/release/bundle_catalog.py} verify --out "$out"
''
