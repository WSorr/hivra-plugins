#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PLUGIN_NAME="${1:-}"

if [[ -z "$PLUGIN_NAME" ]]; then
  echo "usage: $0 <plugin_dir_name> [--paper|--first-sweep|--entry-v2|--entry-only]"
  exit 1
fi

PLUGIN_DIR="$ROOT_DIR/plugins/$PLUGIN_NAME"
MANIFEST_PATH="$PLUGIN_DIR/manifest.json"
TARGET_DIR="${CARGO_TARGET_DIR:-"$ROOT_DIR/target"}"
FEATURE_ARGS=()
ARCHIVE_NAME="$PLUGIN_NAME"
if [[ "${2:-}" == "--paper" && "$PLUGIN_NAME" == "jack_ventura_plugin" && $# -eq 2 ]]; then
  MANIFEST_PATH="$PLUGIN_DIR/manifest.paper.json"
  TARGET_DIR="$TARGET_DIR/paper-workspace"
  FEATURE_ARGS=(--features paper-workspace)
  ARCHIVE_NAME="jack_ventura_paper"
elif [[ "${2:-}" == "--first-sweep" && "$PLUGIN_NAME" == "jack_ventura_plugin" && $# -eq 2 ]]; then
  MANIFEST_PATH="$PLUGIN_DIR/manifest.first-sweep-live.json"
  TARGET_DIR="$TARGET_DIR/first-sweep"
  FEATURE_ARGS=(--features live-first-sweep)
elif [[ "${2:-}" == "--entry-v2" && "$PLUGIN_NAME" == "jack_ventura_plugin" && $# -eq 2 ]]; then
  MANIFEST_PATH="$PLUGIN_DIR/manifest.entry-v2-test.json"
  TARGET_DIR="$TARGET_DIR/entry-v2"
  FEATURE_ARGS=(--features live-first-sweep-v2)
elif [[ "${2:-}" == "--entry-only" && "$PLUGIN_NAME" == "jack_ventura_plugin" && $# -eq 2 ]]; then
  MANIFEST_PATH="$PLUGIN_DIR/manifest.entry-only-local.json"
  TARGET_DIR="$TARGET_DIR/entry-only"
  FEATURE_ARGS=(--features live-first-sweep-v2-entry-only)
elif [[ $# -ne 1 ]]; then
  echo "usage: $0 <plugin_dir_name> [--paper|--first-sweep|--entry-v2|--entry-only]"
  exit 1
elif [[ "$PLUGIN_NAME" == "jack_ventura_plugin" ]]; then
  FEATURE_ARGS=(--features live-sweep)
fi

if [[ ! -d "$PLUGIN_DIR" ]]; then
  echo "plugin directory not found: $PLUGIN_DIR"
  exit 1
fi

if [[ ! -f "$MANIFEST_PATH" ]]; then
  echo "manifest not found: $MANIFEST_PATH"
  exit 1
fi

WASM_MODULE="$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["wasm_module"])' "$MANIFEST_PATH")"
PLUGIN_ID="$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["plugin_id"])' "$MANIFEST_PATH")"
PLUGIN_VERSION="$(python3 -c 'import json,sys;d=json.load(open(sys.argv[1]));print(d.get("release_version", d.get("version")))' "$MANIFEST_PATH")"

echo "Building $PLUGIN_NAME ($PLUGIN_ID@$PLUGIN_VERSION)"

CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
CANONICAL_RUSTFLAGS="--remap-path-prefix=$ROOT_DIR=/hivra-plugins --remap-path-prefix=$CARGO_HOME_DIR=/cargo"

CARGO_INCREMENTAL=0 RUSTFLAGS="$CANONICAL_RUSTFLAGS" cargo build \
  --locked \
  --manifest-path "$PLUGIN_DIR/Cargo.toml" \
  --target-dir "$TARGET_DIR" \
  ${FEATURE_ARGS[@]+"${FEATURE_ARGS[@]}"} \
  --target wasm32-unknown-unknown \
  --release

WASM_PATH="$TARGET_DIR/wasm32-unknown-unknown/release/$WASM_MODULE"
if [[ ! -f "$WASM_PATH" ]]; then
  echo "wasm output not found: $WASM_PATH"
  exit 1
fi

OUT_DIR="${PLUGIN_ZIP_OUTPUT_DIR:-"$ROOT_DIR/dist/plugins"}"
ZIP_NAME="${ARCHIVE_NAME}-${PLUGIN_VERSION}.zip"

mkdir -p "$OUT_DIR"
python3 "$ROOT_DIR/scripts/package_plugin.py" \
  "$MANIFEST_PATH" \
  "$WASM_PATH" \
  "$OUT_DIR/$ZIP_NAME"
echo "Built: $OUT_DIR/$ZIP_NAME"
