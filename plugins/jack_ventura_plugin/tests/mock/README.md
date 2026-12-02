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
  /tmp/jack-ventura-first-sweep-mock.1.zip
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
resolves no exchange at that origin by itself. The 5-second host interval
schedules the next tick after the previous invocation completes. It is not a
guarantee under slow network responses. This candidate checks one-way mode and
quantity-scoped reduce-only protection. It deliberately pauses if the exchange
does not identify the result of a protection request. The mock run does not
establish live execution, exchange-specific protections, fee or slippage
bounds, or production API limits.
