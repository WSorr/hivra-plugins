# Ventura Duet

Independent Hivra development plugin for BingX USDT perpetuals in Hedge Mode.
The package has its own contract ID, state, schedule, start action and order identity.
It does not read TradingView alerts or need a browser. It reconstructs both detectors
from the same closed candles. This is not a backtest or an assertion of profitability.

## Workspace

Choose an instrument, timeframe, total entry margin, pivot length, JackV cluster
margin and stop buffer. Start explicitly authorizes live order management on the
selected executor. The total margin setting is split equally across LONG and SHORT.
It is not a loss ceiling. Hedge Mode is required. Do not share the contract with
another strategy or manual trading on the same account.

One side can be waiting while the other manages an entry or a position. A later
opposite setup does not flip the first position or transfer its stop. Stop ends
automation; it does not flatten positions or withdraw accepted orders. Review
outstanding exchange orders when stopping or switching instruments.

## Entry rule

1. JackV uses the existing historical swing cluster engine on the selected
   timeframe (up to 5,000 initial bars, 50 levels per side). The first confirmed
   return across the line after a far-boundary breach is a candidate.
2. JV Visits tracks both pivot directions independently. Both detectors use
   the chosen detection length. A first pivot fixes its band at 0.35 times
   Wilder ATR(14) on either side. Each new visit requires a previous close
   at least one ATR outside the band before the pivot. Three visits confirm
   a solid band. Two visits are not tradable. A full gap across the band is
   not a sweep. A close back beyond the opposite edge must arrive on the
   breach candle or within two more candles.
3. The JackV line must lie inside that band. Both detectors must have started
   the sweep on the same bar and confirmed on the same close. Conflicting
   returns, stale history, a missing detector or a gap block new entries.
4. A lower reclaim allows BUY/LONG; an upper rejection allows SELL/SHORT.
   A fresh executable quote must permit a passive line retest. Never chase the
   confirmation with a market order. Only the latest closed candle can qualify
   a new order. This window is not a cancellation timer for an accepted order.

This is an intersection of price events, not a byte-for-byte clone of either
chart. Feed, history length and settings matter. Volume is not an entry veto.
The shared dual-side executor manages the stop after a reported fill, up to two
volume-based add-ons, and the opposite unswept liquidity target when available.
## Opposing liquidity after a fill

The chart interval controls entry only. Duet reads closed candles on the entry
interval plus 5m, 15m, 30m, 1h, 4h and 1d, once per interval. Context histories use
up to 720 seed bars and can warm independently after the entry feed is current.
This is not a request for multiple entry signals or additional margin.

After the first entry settles and its full stop is working, the executor checks
the actual average fill, current quote and latest trade. It rejects stale,
interrupted, touched, breached, wrong-side or untradeable levels. Closed 5m bars
(and 1m when selected) also veto a higher band already reached in the unfinished
period. This does not reconstruct the path of a still-open 5m candle.

For a long, look above the market; for a short, look below. Pick the nearest
untouched opposing band by its near edge. Within this band prefer the line from
the highest overlapping interval, then the closer tradable price. A distant
daily line cannot outrank a nearer, separate zone simply because it is daily.
The order uses the selected line at contract precision. The workspace reports
its source interval. A working TP stays fixed across runner restarts, not
repriced with each chart change. A missing interval is not a veto on another
fresh target. With no valid target, keep the stop and retry rather than invent
a price. Agreement between plotted TP labels is not required.

## Local verification

From the repository root, build and extract the same package used in CI:

```sh
bash scripts/build_plugin_zip.sh ventura_duet_plugin
set -- dist/plugins/ventura_duet_plugin-*.zip
test "$#" -eq 1
unzip -p "$1" plugin/module.wasm > "$TMPDIR/ventura-duet.wasm"
node plugins/ventura_duet_plugin/tests/mock.cjs "$TMPDIR/ventura-duet.wasm"
```

The test drives the workspace ABI with synthetic candles, simulated positions
and a local exchange double. No credentials, real runner or exchange calls are
needed. The development ZIP is not a signed Discovery release.
