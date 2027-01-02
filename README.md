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
- `dist/plugins/`: generated plugin zip artifacts with a manifest, WASM module and optional local PNG icon.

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

The default Discovery cards are Moltbook Ambassador 0.8.10 and Capsule Chat
0.2.3 from `v0.2.25-plugins`. Jack Ventura 0.2.10 is no longer listed in
Discovery; its published package remains available.
In a compatible Capsule, open Plugins → Discover plugins → Refresh catalog → Install.
Local ZIP installation remains a development path.

[Ventura Duet 0.1.0-dev.2 (Test)](https://github.com/WSorr/hivra-plugins/releases/tag/ventura-duet-0.1.0-dev.2) is a separate
Hedge Mode strategy. [How entries and multi-timeframe exits work](plugins/ventura_duet_plugin/README.md).
The Test channel is not a simulated exchange. Start can submit real orders.

For strategy testing, refresh Discovery and choose
[Jack Ventura 0.3.0-dev.22 (Test)](https://github.com/WSorr/hivra-plugins/releases/tag/jack-ventura-0.3.0-dev.22)
or [Saint Julia 0.1.0-dev.10 (Test)](https://github.com/WSorr/hivra-plugins/releases/tag/saint-julia-0.1.0-dev.10).
Jack and Saint Julia check account-wide orders before entry. An incomplete list blocks entry.
Review active settings separately from the next Start. Installing a ZIP does
not change a running VPS assignment or transfer management of earlier orders.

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
  Version 0.8.7 reads commit files in six-file GitHub pages, passing
  documentation before selecting bounded product evidence. It marks incomplete
  excerpts/file lists and stops visibly at its page budget. This repairs news
  preparation from large commits without increasing host limits or rebuilding
  Capsule. Version 0.8.8 discards a news proposal made
  while reviewing a comment and requests a fresh draft after loading public
  changes. Replies-only mode never takes this path.
  Version 0.8.9 skips common donation and sales pitches before drafting.
  Only complete comments within the context budget are eligible. The Analyst
  checks the selected comment against the post topic and can decline to reply.
- `hivra.contract.jack-ventura.v1` (Jack Ventura) lets you select a
  symbol, timeframe, margin and stop loss offset before Start. Jack places one
  passive limit at the confirmed liquidity line. After a confirmed first fill,
  Jack submits the stop at the chosen percentage beyond the far edge of the
  zone. The default is 0.1%. Pre-entry volume fixes up to two passive add-on
  prices. A slot without pre-entry volume can use closed 1m sweep volume.
  A crossed add-on waits at its frozen price while the same position is open and protected.
  The workspace retains the outcome for each add-on after a close. Once L1 settles,
  Jack checks the position and stop again before placing a take-profit trigger
  at the nearest untouched opposite zone. A working stop with changed terms
  blocks further entries. Starting with 0.3.0-dev.14, Jack can cancel unfilled
  entry orders from that run after a partial exit and keeps protection for the
  remaining position. After a full manual, SL or TP exit, Jack can also cancel
  its remaining protection.
  The same run looks for the next eligible zone once BingX confirms no position
  or open orders for the symbol. Start grants cancellation for that run.
  Earlier orders and positions remain under manual management after
  replacement or Stop. The [offline acceptance scenario](plugins/jack_ventura_plugin/tests/mock/README.md)
  follows the first limit, both add-ons, triggered and manual exits, and the
  next entry in one assignment.
- `hivra.contract.saint-julia.v1` (Saint Julia development candidate): choose
  one BingX USDT perpetual, one timeframe and a total entry margin. Start on
  an account already in Hedge Mode. The lower sellside line supplies the
  long entry and the upper buyside line supplies the short entry. Each side
  gets half the budget, with its own limit, volume add-ons, stop and whole-position
  take profit at the nearest eligible opposite line. The workspace shows the
  exchange order IDs for both sides. A side can start another setup once its
  position and remaining orders have cleared. On a partial exit, Saint Julia
  cancels the remaining entries on that side and keeps its protection. A new
  Start grants cancellation of verified orders from the run.

### Verify Jack Ventura offline

The Jack dev.22 Test pin identifies the original Mac acceptance ZIP.
The CI candidates verify the source separately. Check the published archive
against the signed Discovery digest before running the replay.

The historical candidate uses JackV's `Historical` mode and keeps up to 50
levels per side. A new Start replays up to 5,000 closed candles on the selected
timeframe. Compare the same BingX perpetual, timeframe, Detection Length and
Margin on both sides. A swept level may remain drawn but cannot trigger a new
order. Existing assignments are not silently migrated to the new snapshot.

Run the current mock against the development ZIP and use the same archive
for Hivra acceptance. The existing `./scripts/build_plugin_zip.sh jack_ventura_plugin`
command produces the candidate.

```sh
jack_zip=/path/to/the/isolated/candidate/jack_ventura_plugin-0.3.0-dev.22.zip
evidence_dir=/path/to/the/isolated/acceptance-directory
unzip -p "$jack_zip" plugin/module.wasm |
  node plugins/jack_ventura_plugin/tests/mock/product.cjs /dev/stdin
node plugins/jack_ventura_plugin/tests/mock/product-zil-sweep-replay.cjs \
  "$jack_zip" "$evidence_dir/jack-zil-15m.json"
```

The first passive entry is unchanged. For new attempts,
the first confirmed fill arms a position stop at the configured offset beyond
the zone, rounded outward to the exchange tick. If the confirmed pre-entry
profile has no usable volume, Jack estimates add-on prices from closed 1m
candles inside the zone.
It posts those fixed prices only when the limits can rest passively and a
fresh position check and exact closing-order lookups confirm the entry is protected.

The development candidate adds take profit after L1 settles with a confirmed
position and a working stop. It fixes a whole-position trigger at the liquidity
line of the nearest untouched opposite zone on the selected timeframe. Jack
checks the latest trade and book against the confirmed average entry. It then
rechecks the position and original stop before submitting the trigger. The next
setup waits for the position and all working orders to clear.

The mock uses synthetic quotes and order responses. Do not run these checks
with a working Capsule or exchange credentials.
