#!/usr/bin/env python3
import json
import sys
import zipfile
from pathlib import Path


if len(sys.argv) != 4:
    raise SystemExit("usage: package_plugin.py <manifest> <wasm> <output.zip>")

manifest_path = Path(sys.argv[1])
wasm_path = Path(sys.argv[2])
output_path = Path(sys.argv[3])
output_path.parent.mkdir(parents=True, exist_ok=True)

manifest_bytes = manifest_path.read_bytes()
manifest = json.loads(manifest_bytes)
entries = [
    ("plugin/manifest.json", manifest_bytes),
    ("plugin/module.wasm", wasm_path.read_bytes()),
]
if "icon_path" in manifest:
    icon_path = manifest_path.with_name("icon.png")
    if manifest["icon_path"] != "plugin/icon.png" or icon_path.is_symlink() or not icon_path.is_file():
        raise SystemExit("icon_path must refer to the plugin's own icon.png")
    icon = icon_path.read_bytes()
    if not 0 < len(icon) <= 512 * 1024 or not icon.startswith(b"\x89PNG\r\n\x1a\n"):
        raise SystemExit("icon.png must be a PNG no larger than 512 KiB")
    entries.append(("plugin/icon.png", icon))

with zipfile.ZipFile(
    output_path,
    mode="w",
    compression=zipfile.ZIP_STORED,
) as archive:
    archive.comment = b""
    for name, payload in entries:
        info = zipfile.ZipInfo(name, date_time=(1980, 1, 1, 0, 0, 0))
        info.compress_type = zipfile.ZIP_STORED
        info.create_system = 3
        info.external_attr = 0o100644 << 16
        info.extra = b""
        info.comment = b""
        archive.writestr(info, payload)
