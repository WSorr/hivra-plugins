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
- `hivra.contract.jack-ventura.v1`: JackV `3b81753` line formation and a
  package-owned workspace through common API v2. The package owns service
  requests, account binding, entry/exit planning, response parsing and recovery;
  the host supplies scoped HTTP/signing, secret application, scheduling and an
  opaque checkpoint. No host trade controller or effect journal is required.
  Timeframes are `all` (1D/4H/1H/30M/15M/5M), `5m`, or `1m`; a managed order's
  original frame remains observed when the owner changes the selection.
  Instrument selection reads the complete public contract catalog and offers
  active USDT contracts open for API entry through the common choice action.
  The catalog is transient; only the owner-selected symbol is retained.
  First-time selection asks only for public GET access, without exchange keys
  or a scheduled workflow; connection and Start use their own explicit grant.
  Availability/rules are checked again by entry preflight. This requires a host
  advertising `response_json_paths` with a 1 MiB source bound;
  older Capsules show an update requirement instead of fetching oversized input.
  Start permits bounded autonomous cycles and remains available during an
  active assignment. Stop new entries leaves the next Start's settings in the
  form and keeps observation and reducing management available. Full host revocation ends new dispatch,
  without cancelling existing exchange orders or closing positions.
  The public workspace has one trading journey: connect, configure, Start/Stop
  and observe. Preparation, placement and managed cancellation are private
  cycle steps, not a second manual-entry interface. Timeframe selection uses
  the same package choice contract as instrument selection, without a new host
  operation or a stored option list.
  Pending identities survive ordinary restart; unknown delivery is reconciled
  by exact identity and never blindly resubmitted. Manual account orders are
  observed without being adopted or cancelled.
  Current stop coverage is read from the service alongside a unique matching
  managed position: active STOP_MARKET, closing direction, hedge-side or explicit
  one-way reducing/close-position semantics, optional exact position ID, remaining
  quantity and trigger source. Full/partial coverage, multiple matching stops and
  unverified observations are distinct. Coverage is transient action context,
  never an extra provider-history store; reopen, stale data, changed position or
  a failed read require fresh observation. An observed stop does not guarantee
  execution price or a maximum loss. This is observation, not automatic repair
  of missing or incorrectly sized protection.
  Market reconstruction uses at most 600 closed candles per timeframe. If its
  leading page is short, one public contract read must prove that listing began
  inside that window before Jack re-reads from the listing candle. Empty or
  gapped history after listing still fails; no candle or older freshness is
  invented. Listing metadata remains transient, with the same checkpoint/API.
  Candle reads retain two bounded retries per action. A rate rejection increases
  cooldown from five to ten seconds and slows remaining pages through the existing
  wait capability; rejected pages are not consumed or treated as complete. No
  retry is added for trading mutations.
  The current 0.2.7 source reads a last-trade result through the same HTTP workflow:
  exact entry and closing fills, average prices, signed fees/rebates and realized
  PnL after trading fees (funding excluded). Full TP requires the known reducing
  exit's actual fills to cover the entry and fresh absence of its position and
  matching open orders. SL requires matching-position stop fills; other/mixed
  closure stays distinct. Missing, truncated or contradictory history remains
  unconfirmed and does not block current trade management. Only one owned-trade
  locator survives restart; service fills and computed results are transient
  and reacquired. No history archive or host API operation is added.
  BingX linear fills use UTC `filledTm`, base-coin `volume`, signed
  `commission` and settlement `currency`. Trading PnL is calculated from the
  complete matched entry/exit quantities and prices; no missing `realizedPnl`
  field is invented. Indistinguishable duplicate rows, incomplete quantities,
  invalid times and missing/non-USDT fee currency keep the result unconfirmed.
  This replaces the unsupported fill-field assumptions in the prior candidate;
  the checkpoint and common host contract are unchanged.
  Restart before the durable HTTP dispatch marker is proven not sent; once that
  marker exists, missing service evidence remains uncertain and cannot trigger
  a second send. Version 0.2.7 makes explicit Start a new assignment with the
  selected settings, even for the same instrument. It releases earlier active
  and parked plans from automatic management without cancelling, closing or
  waiting for exchange orders/positions. Existing dispatch identities remain
  in the same checkpoint to prevent replay; ordinary restart still recovers
  the current assignment. The workspace and grant explain that earlier orders
  remain at the exchange for the owner to manage. No host change, schema or
  effect-history archive is added. Its permission description covers the workflow without duplicating
  the mutable instrument or limits; selected settings and workspace fields own
  those values, including when Start reuses the preceding workflow declaration.
  The signed catalog above binds the accepted 0.2.7 package. Its exact bytes
  passed native update, reopening and navigation on macOS and Samsung without
  rebuilding Capsule. One live managed entry, full TP fill and flat position
  have also been confirmed. Reentry, restart during an open position and
  long-duration operation remain unqualified. Entry stops stay attached to
  the entry request; fill-based amendment is outside the owner-selected scope.
  Build with
  `./scripts/build_plugin_zip.sh jack_ventura_plugin`; package changes within
  the existing API do not require a Capsule rebuild.

### Jack Ventura local Pine review

The local paper review checks closed BingX contract candles against Saint
Julia Pine v6 rev46 at commit `362e93c`. Choose one signal timeframe
(`5m`, `15m` or `30m`) and optionally display `4h`, `1d` or `1w` context.
Each signal records the far-edge breach and first confirmed reclaim on its
own timeframe. It retains the zone geometry at the breach. Sweep volume
and lower-timeframe reclaim delta are optional diagnostics.

Run from the repository root with Cargo and curl. The output includes the
public read plan and a local checkpoint for the next invocation.

```sh
cargo run --locked -q -p hivra_jack_ventura_plugin --example jack_paper_review -- ICP-USDT 15m 4h,1d,1w > icp-cold.json
cargo run --locked -q -p hivra_jack_ventura_plugin --example jack_paper_review -- ICP-USDT 15m 4h,1d,1w icp-cold.json > icp-warm.json
```

A cold run uses up to 720 candles per frame in pages of at most 240.
Each frame retains its own cursor and calculation under the verified listing
epoch. A verified relisting discards previous-incarnation data. The first
partially listed candle is excluded. Weekly opens align to Monday 00:00 UTC.
Historical signals are for review. The next run asks for closed bars after
each committed cursor. An incomplete frame retains its previous cursor.
The quote age limit is 60 seconds. Touch coverage ends at the last complete
minute. The example uses public GET requests in a separate local process.

Frozen tests compare ICP 15m lengths 5 and 7 and MNT 5m length 7 in
Historical (50 levels) and Present (3 levels) modes against the Saint Julia
research replay. The Pine and BingX source digests accompany the fixtures.
Present mode fixes its formation window at bootstrap. With 900 additional
MNT 5m candles, the November 28 BUY moves from 03:45 to 03:55 UTC. The
November 30 09:50 UTC SELL retains its 0.3999 line and 0.3997 reclaim close.
The corresponding BingX 1m volume yields +99.44% estimated reclaim delta,
opposing that SELL.

For Jack Ventura Paper 0.1.2, build with
`./scripts/build_plugin_zip.sh jack_ventura_plugin --paper`. Install
`dist/plugins/jack_ventura_paper-0.1.2.zip` from **Capsule → Plugins → Add
package** and open the installed workspace. Trading simulation requires a Hivra
build that supplies the workspace process generation. Other hosts can still
read signals.

1. Select **Load recorded ZIL 15m demo**. Wait for 15m to show ready. The
   recording leaves daily context unavailable.
2. Select **Replay next observation** for the confirmed reclaim and plan.
3. Select **Place paper order**. Advance three more observations to see a
   partial fill, full fill, and TP closure. Planned and simulated fill prices
   are displayed separately. The demo uses frozen BingX candles and simulated
   bid/ask quotes. It needs no network access or credentials.
4. To check restart, load the demo again and stop after the partial fill.
   Quit Hivra, reopen it, and open the same workspace. The previous simulation
   is shown under manual management and its order, simulated position and SL/TP
   stay frozen. Changing the selected market also ends the assignment.

For current market data, enter the contract and signal timeframe and select
**Review selected market**. The plugin requests public BingX GET access. A
confirmed reclaim on the next closed bar can prepare a one-unit simulation
with a fixed opposite-zone target. Refresh its paper order to sample public
bid/ask prices independently of candle updates. Quotes have a 60-second
freshness limit. This simulation approximates execution at sampled quotes
and does not model fees, slippage, queue priority, or fills between observations.
It runs on demand. Context reads at most one bounded page per action and
neither delays nor authorizes a paper entry. The workspace shows the latest
unfinished assignment retired to manual management.

### Jack Ventura Paper 0.1.4

Build with `./scripts/build_plugin_zip.sh jack_ventura_plugin --paper` and import
`dist/plugins/jack_ventura_paper-0.1.4.zip` from **Plugins → Add package** in
Hivra test13. In **Entry mode**, choose **First Sweep** or **Confirmed Retest**.
Select **Load recorded BTC 4H/15m scenario**. In First Sweep, the workspace
starts with zero orders. The first **Replay next observation** crosses the
confirmed 4H line before the next 15m close and places three limits. The
second repeats the same quote. The third and fourth simulate a partial fill
and a take-profit exit. Confirmed Retest places its limits on the second
observation, after the 15m reclaim, then uses the last two observations for
execution and exit. Open **Paper calculation and execution** for activation
times and remaining limits.

First Sweep requires an observed outside quote followed by a quote inside
the tracked 4H zone. A first quote inside the zone after startup, a missing
quote, or a gap over 60 seconds cannot activate it. The quote that triggers
placement does not fill the resulting limits.

The recorded paths use synthetic closed candles and quotes through the same
calculation and simulated execution as **Start public paper review** and
**Refresh market and paper orders**. Public review samples top-of-book quotes
on demand. It does not model fees, queue position, or fills between samples.
Order reconciliation can continue on a fresh quote if required history fails.
An earlier assignment's paper limits and protection appear under manual
management after an instrument or process change.

### Jack Ventura 0.2.12 LIVE test

Import the verified Jack Ventura ZIP in **Capsule → Plugins → Add package**.
Use Hivra test13 or a compatible build that passes the executor process
generation through workspace Start. On a VPS, use the matching bundled runtime.
Select a contract and open **Configuration → Timeframe** to choose one signal
timeframe (**5m**, **15m** or **30m**). Version 0.2.12 restores this picker in
Hivra test13.
**Connect BingX LIVE** reads the account. **Start LIVE** delegates real
order placement to this assignment. Stop or revoke through the existing
workspace controls. Previous assignments' orders, positions and exchange-side
SL/TP remain under manual management.

The LIVE cycle waits for a new closed-bar sweep and reclaim and requires
a same-timeframe target. Warm-up, gaps, stale quotes, conflicting exposure
and incompatible sizing block a new entry. The entry is a price-limited
IOC with fixed attached SL and TP. The workspace reports exchange-confirmed
fills and protection separately from requested prices. A lost response is
reconciled by exact client order ID. Stop and take-profit triggers can fill
at different prices. Existing assignments are never adopted on restart.

The offline fixture covers the same package workflow with recorded market
data and mocked exchange responses. This prerelease is for controlled LIVE
acceptance on the tester's designated account. Use **Observation mode**
for public market reads.
