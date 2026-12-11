#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
plugin="$root/plugins/jack_ventura_plugin"
manifest="$plugin/manifest.paper-early-depth.json"
target="${CARGO_TARGET_DIR:-"$root/target"}"
out="${PLUGIN_ZIP_OUTPUT_DIR:-"$root/dist/plugins"}"
version="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["release_version"])' "$manifest")"

CARGO_INCREMENTAL=0 cargo build --locked --release --target wasm32-unknown-unknown \
  --manifest-path "$plugin/Cargo.toml" --target-dir "$target" \
  --no-default-features --features paper-early-depth

zip="$out/jack_ventura_paper_early_depth-$version.zip"
python3 "$root/scripts/package_plugin.py" "$manifest" \
  "$target/wasm32-unknown-unknown/release/hivra_jack_ventura_plugin.wasm" "$zip"
echo "Built unsigned Paper package: $zip"
