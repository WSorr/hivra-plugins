# Jack Ventura staged trading contract

Historical reference for the retired experimental packages. The current supported Jack has one passive entry workflow; see the Jack Ventura section of [README.md](README.md). Nothing in this document authorizes deployment or trading.

## Stage 1: entry

- Observe both sides of the retained zones for the selected instrument and timeframe. A fresh outside quote or observed contact on the line can arm Entry Only First Sweep. Send only on the next strictly inside quote. Successive touches can keep the approach fresh for as long as adjacent observations are at most 15 seconds apart.
- After an inside visit, an interruption, or a revision of a tracked line, require a fresh strictly outside quote to rearm. The entry journal records line contact separately from outside quotes.
- In the three-order mode, one confirmed crossing creates exactly one entry group: the first leg is a market order; the remaining legs are passive limit orders at 1% and 2% of the line price farther in the sweep direction. BUY limits are below the line; SELL limits are above it. The percentages are measured from the line price, not from zone width.
- An absent opposite zone does not prevent entry. The aggregate size of the three legs must remain within the configured entry budget and exchange constraints. Reconcile each accepted order, fill, and total position size against the exchange. Repeated cycles must not create another group for the same crossing.
- A MARKET requires both an exact positive fill and a matching position before the two limits. A terminal zero fill releases the attempt after reconciliation and requires a fresh crossing to rearm.
- One limit places one passive GTC order at the midpoint between the line and outer boundary while price remains outside. It requires no target. Entry Only leaves exits under manual management.

### Hybrid entry candidate

For Entry Only resting orders, rank zones after checking that the contract's price grid can express the intended entry inside each zone. Never widen a zone or submit across the line just to get a fill. A slow preflight can still place the passive order if the flat-position check is recent, the confirmed zone snapshot is usable, and a fresh final book still allows the intended resting price. First Sweep MARKET keeps its crossing deadline.

- Place one post-only order at the first valid price tick inside the nearest eligible zone on the selected timeframe while the quote is outside or on its line. Use up to one third of the original notional cap unless the exchange minimum requires more. Freeze the zone when the order is submitted.
- Measure the deepest fresh bid (SELL) or ask (BUY) after the first observed crossing. Freeze on the first observed return outside the line and clip the profiled price range to the far boundary. Wait for the contiguous selected-timeframe candles from the crossing through the return to close.
- Divide the frozen line-to-far range into five equal bands, numbered from the line on both sides. Estimate each band's OHLCV volume from candle overlap within the observed depth. Order 2 uses the higher-volume band of 2–3 and order 3 uses the higher-volume band of 4–5. Break numerical ties nearer the line. Use the eligible tick closest to the fixed band midpoint within the band and observed range. Skip a pair with zero volume or no eligible tick. A flat or empty profile, missing volume, or an interrupted observation leaves the first limit on its own.
- After exact positive fill and matching position, allow up to three reads of the same closed window if the venue returns HTTP 429 or a short page. Leave at least ten seconds between reads. Recheck account limits and book prices before dispatch. Each slot can use half of the remaining cap after actual fills and working orders, bounded by available margin. A skipped slot contributes nothing to the other slot. Use the original order identity plus the slot number to reserve each client order ID. Skip marketable prices. All hybrid orders are post-only limits.

## Stage 2: stop loss

Specify, implement, and verify protection of the actually filled quantity. Stage 1 alone makes no claim that an entry is protected.

## Stage 3: take profit

Determine and place take profit only after an actual entry, using the confirmed filled quantity. An opposite zone is not a prerequisite for Stage 1.

## Release boundary

Accept Stage 1 only through an isolated test account or exchange mock. Do not publish it as ready for live trading before stages 2 and 3, including partial fills and reconciliation, pass end-to-end acceptance.

Use the Entry Only package for this distinct acceptance stage. Installing a package does not change a running assignment.

The recorded LINK/5m First Sweep regression uses three bids on 7.184 followed by 7.186. The contact observations send nothing. The fourth quote sends one SELL MARKET, whose mock fill permits the standalone mode's limits at 7.256 and 7.328.
