# Jack Ventura staged trading contract

Status: agreed product behavior; implementation and isolated acceptance pending. This document does not authorize deployment or changes to a running assignment.

## Stage 1: entry

- Observe both sides of the retained zones for the selected instrument and timeframe. A signal is the first fresh crossing from outside to inside. Startup, a stale quote, and an exact touch do not create a crossing.
- In the three-order mode, one confirmed crossing creates exactly one entry group: the first leg is a market order; the remaining legs are passive limit orders at 1% and 2% of the line price farther in the sweep direction. BUY limits are below the line; SELL limits are above it. The percentages are measured from the line price, not from zone width.
- An absent opposite zone does not prevent entry. The aggregate size of the three legs must remain within the configured entry budget and exchange constraints. Reconcile each accepted order, fill, and total position size against the exchange. Repeated cycles must not create another group for the same crossing.
- A MARKET requires both an exact positive fill and a matching position before the two limits. A terminal zero fill releases the attempt after reconciliation and requires a fresh crossing to rearm.
- One limit places one passive GTC order at the midpoint between the line and outer boundary while price remains outside. It requires no target. Entry Only leaves exits under manual management.

### Hybrid entry candidate

- Place one post-only order at the first valid price tick inside the nearest eligible zone on the selected timeframe while the quote is outside or on its line. Use up to one third of the original notional cap unless the exchange minimum requires more. Freeze the zone when the order is submitted.
- Measure the deepest fresh bid (SELL) or ask (BUY) after the first observed crossing. Freeze on the first observed return outside the line and clip the profiled price range to the far boundary. Wait for the contiguous selected-timeframe candles from the crossing through the return to close.
- Allocate each candle's reported OHLCV volume uniformly across its high-low range and sum the overlaps in five equal price rows. Choose the two highest-volume rows with distinct tradable prices deeper than the first limit, breaking ties nearer the line. A broken quote sequence, an event over 100 candles, missing volume, or fewer than two usable rows leaves the first limit on its own.
- Submit add-ons only after a positive exact fill and matching position. Recheck account limits and book prices before dispatch. Size from the portion of the original cap left after actual fills and working orders, bounded by available margin. Persist each client order ID before sending and reconcile uncertain delivery by that ID. A price that has become marketable is skipped. All hybrid orders are post-only limits.

## Stage 2: stop loss

Specify, implement, and verify protection of the actually filled quantity. Stage 1 alone makes no claim that an entry is protected.

## Stage 3: take profit

Determine and place take profit only after an actual entry, using the confirmed filled quantity. An opposite zone is not a prerequisite for Stage 1.

## Release boundary

Accept Stage 1 only through an isolated test account or exchange mock. Do not publish it as ready for live trading before stages 2 and 3, including partial fills and reconciliation, pass end-to-end acceptance.

Use the Entry Only package for this distinct acceptance stage. Installing a package does not change a running assignment.
