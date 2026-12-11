# hivra-plugins

External WASM plugins repository for Hivra.

This repository is licensed under the MIT License. See
[LICENSE](LICENSE). Individual dependencies retain their own licenses.

This repo contains plugin packages and build/release tooling only.
Core app runtime, ledger, and host execution stay in the main Hivra repository.

## Principles

- Modularity: plugin code is separated from core/runtime code.
- Determinism: plugin contracts are versioned and explicit.
- Downward dependencies only: plugins depend on host API contract, not vice versa.

## Layout

- `contracts/`: versioned host API contracts consumed by plugins.
- `contracts/hivra_contract_profile_v1.md`: shared contract standard (determinism, capabilities, fail-closed validation).
- `checklists/`: release and safety checklists for plugin-side contracts.
- `catalog/`: source catalog consumed by Hivra app (`plugin_catalog.json`).
- `plugins/`: plugin sources and per-plugin manifests.
- `scripts/`: local build/packaging scripts.
- `dist/plugins/`: generated plugin zip artifacts (`plugin/manifest.json` + `plugin/module.wasm`).

## Quick start

1. Install Rust with target `wasm32-unknown-unknown`.
2. Build all plugin zip packages:

```bash
./scripts/build_all_plugins.sh
```

3. Install produced zips into Hivra app from `dist/plugins/`.

## Source Catalog

`catalog/plugin_catalog.json` is the external source index for Hivra app.

It lists plugin ids, versions, and downloadable zip URLs.

Published catalog entries use schema version 2 and must pin a release tag with
an exact `sha256_hex`. Validate the catalog before release:

```bash
python3 scripts/validate_catalog.py
```

Remote catalogs may be signed with Ed25519. Keep the private key outside git:

```bash
openssl genpkey -algorithm Ed25519 -out ~/.hivra/plugin_catalog_ed25519.pem
python3 scripts/sign_catalog.py \
  --key ~/.hivra/plugin_catalog_ed25519.pem \
  --print-public-key
```

The printed raw public key hex is the value to pin in `Hivra-App`. The catalog
signature covers canonical JSON with the top-level `signatures` field removed.

Run the complete repository review:

```bash
./scripts/review_all.sh
```

macOS builds validate plugin semantics and tests but never define catalog
digests. Canonical release bytes are produced only by the pinned
`ubuntu-24.04` / Rust `1.93.0` CI builder. CI builds each candidate twice in
separate clean jobs and requires identical manifest, WASM, and ZIP bytes before
validating the signed catalog. Canonical archives use `ZIP_STORED`, fixed entry
order, timestamps, permissions, and empty extra fields.

Before a release PR can pass, download its canonical candidate artifact and
bind it mechanically while signing the catalog:

```bash
python3 scripts/sign_catalog.py \
  --key ~/.hivra/plugin_catalog_ed25519.pem \
  --dist-dir /path/to/downloaded/plugin-zips-a \
  --release-tag v0.2.8-plugins
```

The release sequence is intentionally staged: pull requests and `main` verify
source, tests, canonical archive shape, and reproducibility without requiring
the previous catalog digest. After the candidate is downloaded, bind and sign
the catalog in the release branch. Create the matching `v*` tag on that verified
commit; tagged CI requires the catalog release tag and every artifact digest to
match before publishing assets. Verify the published downloads and compatible
Capsule availability before merging the catalog into `main`, which Discovery
reads directly. Until those files exist, keep the previous catalog live.

## Included plugins

The `v0.2.17-plugins` Discovery set contains Jack Ventura 0.2.10,
Moltbook Ambassador 0.8.6 and Capsule Chat 0.2.3. Jack 0.2.10 keeps
market previews public and renews market evidence before all-timeframe
trading decisions. Capsule `v1.0.6-test11` can request public read access
from Preview market before Start and marks failed VPS observations as stale.
In a compatible Capsule, open Plugins → Discover plugins → Refresh catalog → Install.
Jack requires its common host capabilities; `v1.0.5-test2` does not provide the
projected HTTP response and execution budget required for its full instrument
catalog. The signed catalog pins the verified canonical release packages.
Local ZIP installation remains a development path.

Hivra test13 also offers a separate **Jack Ventura LIVE test** card for
Jack 0.2.12. Discovery verifies its published ZIP against the signed digest.
Catalog entries with `"channel": "test"` keep their published URL and digest
when the default packages are rebound for a release. Remove the test card
when its version becomes the default.

- `hivra.contract.capsule-chat.v1`
- `hivra.contract.moltbook-ambassador.v1` (bounded observation and deterministic
  assisted post/reply preparation; the package owns its service protocol and
  workflow, and the host executes requests within the owner's grants)
  Its cycle controls distinguish enabling the schedule from running one now
  and stopping/revoking access. Temporary gateway failures retry only bounded
  reads; service/HTTP failures remain visible without replaying publication.
  Version 0.8.6 reads commit files in six-file GitHub pages, passing
  documentation before selecting bounded product evidence. It marks incomplete
  excerpts/file lists and stops visibly at its page budget. This repairs news
  preparation from large commits without increasing host limits or rebuilding
  Capsule. The signed catalog above binds its canonical 0.8.6 package.
- `hivra.contract.jack-ventura.v1`: Jack Ventura for BingX USDT perpetuals.
  Select an instrument, timeframe and total margin in Hivra and confirm Start.
  Jack rests one post-only limit at the confirmed liquidity line. Before
  sending it, Jack fixes up to two deeper prices from the estimated OHLCV
  profile ending at zone confirmation. A fully filled L1 with a matching
  position activates the passive add-ons in the same cycle, without waiting
  for a reclaim or further candles. Missing pre-entry volume leaves L1 on its
  own; a price already crossed is not chased.
  Existing positions and unfilled orders stay manual after Stop or a change
  of instrument. Jack does not place stops, targets or market orders.

### Verify Jack Ventura offline

Build the only supported Jack package with
`./scripts/build_plugin_zip.sh jack_ventura_plugin`. The current development
artifact is not a public release or a recommendation to trade. Importing it
does not authorize Start. Use an isolated Capsule and synthetic exchange for
acceptance, not a working BingX account.

```sh
unzip -p dist/plugins/jack_ventura_plugin-0.3.0-dev.4.zip plugin/module.wasm > /tmp/jack-product.wasm
node plugins/jack_ventura_plugin/tests/mock/product.cjs /tmp/jack-product.wasm
```

The previous Research, Paper, First Sweep and Hybrid packages are historical.
Their signed catalog entries are not updated by this source change.

Run `product-early-depth-replay.cjs <zip> <recording-dir> <result-json>` in
the same mock directory to compare the candidate against the S-USDT 15m
Paper replay. The recording directory contains the archived
`15m-warmup.json`, `1m.json`, and `contract.json`; the replay has no network
transport. Actual fills and delivery require separate exchange acceptance.
