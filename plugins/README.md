# Plugins

Each plugin directory is a self-contained unit:

- `Cargo.toml` + `src/` for wasm module build
- `manifest.json` for Hivra installer metadata

Packaging output format is always:

- `plugin/manifest.json`
- `plugin/module.wasm`
- `plugin/icon.png` only when the manifest declares `"icon_path": "plugin/icon.png"`.
  Keep the original static PNG beside its manifest as `icon.png` (up to 512 × 512
  pixels and 512 KiB).

inside a single zip file.

