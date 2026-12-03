# Jack Ventura First Sweep offline acceptance

Build the mock-only workspace and run the synthetic DOGE-USDT scenario from
the repository root.

```sh
cargo build --locked -p hivra_jack_ventura_plugin --release \
  --target wasm32-unknown-unknown --features live-first-sweep-mock
module=target/wasm32-unknown-unknown/release/hivra_jack_ventura_plugin.wasm
node plugins/jack_ventura_plugin/tests/mock/doge-first-sweep.cjs "$module" /tmp/jack-mock-invocations.jsonl
python3 scripts/package_plugin.py \
  plugins/jack_ventura_plugin/manifest.first-sweep-mock.json "$module" \
  /tmp/jack-ventura-first-sweep-mock.5.zip
```

The mock runs normal workspace ABI actions on the compiled module, including
account preflight and order reconciliation. It supplies explicit public quotes
and closed candle pages and acknowledges only exchange commands addressed to
`https://bingx-mock.invalid`. The two ladders run with one Start and one
runner generation. The mock feeds a 15m availability error, selective batch
rejection, lost acknowledgement, a fill during cancellation, a generation
change, and an instrument switch.

Replay the trace in the ordinary Mac package runtime using the Hivra test13
distribution's `Contents/Frameworks/libhivra_ffi.dylib`:

```sh
python3 plugins/jack_ventura_plugin/tests/mock/check-hivra-wasmi.py \
  /path/to/hivra_app.app/Contents/Frameworks/libhivra_ffi.dylib \
  "$module" /tmp/jack-mock-invocations.jsonl
```

The mock also emits `/tmp/jack-mock-invocations.jsonl.views.json`. To render
these runner views with the Hivra workspace widget, run from Hivra's
`flutter/` directory, with its dependencies already available:

```sh
JACK_FIRST_SWEEP_VIEW_FIXTURE=/tmp/jack-mock-invocations.jsonl.views.json   flutter test --no-pub /path/to/plugins/jack_ventura_plugin/tests/mock/hivra_workspace_widget_test.dart
```

The sizing regression is separate. The old 5m DOGE sell signal, at 0.05946
with a structural stop of 0.05965, would use 5,045 DOGE at 1 USDT margin
and 300x. Under a 0.20 USDT loss cap, the resized position is 1,052 DOGE.
The 4H mock scenario uses synthetic candles and independently specified quotes.

The ZIP has a separate plugin identity and a reserved mock origin. The Node
fixture supplies the exchange transport. An ordinary Hivra installation
resolves no exchange at that origin by itself. The local host schedules 5-second ticks on a fixed cadence.
One public history read can run in the background. Each completed page is
followed by the next eligible page in the same tick. The runner completes
4H before trying target frames in priority order, skips failed optional
frames for 60 seconds, and continues the remaining history after order
reconciliation. Every entry uses the first eligible target already current.
Foreground requests can still make a cycle overrun its interval. This candidate checks one-way mode and
quantity-scoped reduce-only protection. It deliberately pauses if the exchange
does not identify the result of a protection request. The mock run does not
establish live execution, exchange-specific protections, fee or slippage
bounds, or production API limits.

For desktop acceptance, start `desktop-mock.cjs` with an isolated Hivra
profile path, a fresh JSONL audit file, and a loopback port. The companion
desktop fixture installs the package, prepares an isolated Proto capsule and
uses a transport restricted to that loopback venue. Open Plugins, open Jack
Ventura First Sweep Mock, click **Start First Sweep mock on this device**,
and confirm the fixture permission. The mock delays the first 4H, 15m, and 1H history replies by 12 seconds.
It records quote arrivals, ready targets and whether entry dispatch overlaps
the delayed 1H read. Once the 4H
zone and 30m target are ready, it drives the BUY ladder through a partial
fill and SL, then the SELL ladder through a fill and TP. Both run under the
same generation. Append `early-4h` after the port to trigger BUY as soon as
the 4H target is ready. This scenario keeps the first take-profit order open
until a current 30m target is available, then checks the original plan,
exchange order ID, price and protected quantity. It runs the second ladder
with the 30m target. The mock order book has a separate account and uses
synthetic fills.

Append `restart-buy` to hold the partially filled BUY and both protections
while the Hivra process is closed and reopened. Use the restart-capable
desktop fixture, which restores only synthetic secure-storage entries.
Open Jack again and verify the manual-management notice on the first view,
then let the existing local cycle resume. The mock records
the generation handoff and repeats the BUY crossing. Compare the old
orders and position before and after the restart and audit all requests
for any order mutation.

Append `manual-close` to run the same restart and hold the position open.
Select **Check manual close** in Hivra and confirm that Start remains blocked.
At the `await-manual-close` stage, send a local POST to `/owner/close` on
the mock server to simulate the owner's manual close and cancellations.
Select **Check manual close** again. The package checks account identity,
exact IDs for unresolved deliveries, complete open-order coverage including
conditionals, and position size. Once Start appears, approve it and let the
mock feed a fresh crossing. The audit must show one new batch with three
different client IDs and the original orders still in their manual terminal
statuses. The mock supplies freshness and completeness evidence. A previously
blocked checkpoint that lacks the required delivery evidence stays blocked.

## Verify the LIVE candidate with synthetic exchange responses

Build the production-origin WASM and run the same workflow against the
in-memory venue. The fixture never opens a network connection. It rejects
unexpected endpoints and uses the LIVE wire format, including unfiltered
open-order reads, conditional receipts without client IDs and exchange IDs
larger than a JavaScript safe integer.

```sh
cargo build --locked -p hivra_jack_ventura_plugin --release \
  --target wasm32-unknown-unknown --features live-first-sweep
module=target/wasm32-unknown-unknown/release/hivra_jack_ventura_plugin.wasm
JACK_LIVE_WIRE=1 node plugins/jack_ventura_plugin/tests/mock/doge-first-sweep.cjs "$module" /tmp/jack-live-wire-invocations.jsonl
python3 scripts/package_plugin.py \
  plugins/jack_ventura_plugin/manifest.first-sweep-live.json "$module" \
  /tmp/Jack-Ventura-0.2.13-first-sweep.rc.1.zip
```

The same ZIP can be exercised through the Hivra Linux runner in a disposable
guest with outbound traffic blocked at the VM boundary. Resolve the production
origin to the guest's loopback mock and trust its test CA on that guest only.
Use synthetic credentials in an isolated Hivra profile. The standalone LIVE
ZIP has the production origin and must be treated as a trading package.

A confirmed conditional order is bound by the exchange ID returned to its
placement request and checked by an exact order read. If that first response
is lost, the runner displays unconfirmed protection and does not send a
replacement or adopt a matching open order. An empty order list cannot resolve
that missing receipt.
