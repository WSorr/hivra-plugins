# Jack Ventura staged trading contract

Status: agreed product behavior; implementation and isolated acceptance pending. This document does not authorize deployment or changes to a running assignment.

## Stage 1: entry

- Observe the selected instrument and zone timeframe. A signal is the first newly observed crossing of the selected zone line from outside to inside. A quote already inside at startup or after an observation gap is not a crossing.
- In the three-order mode, one confirmed crossing creates exactly one entry group: the first leg is a market order; the remaining legs are passive limit orders at 1% and 2% of the line price farther in the sweep direction. BUY limits are below the line; SELL limits are above it. The percentages are measured from the line price, not from zone width.
- An absent opposite zone does not prevent entry. The aggregate size of the three legs must remain within the configured entry budget and exchange constraints. Reconcile each accepted order, fill, and total position size against the exchange. Repeated cycles must not create another group for the same crossing.
- The separate one-order mode retains its existing behavior until explicitly changed and accepted.

## Stage 2: stop loss

Specify, implement, and verify protection of the actually filled quantity. Stage 1 alone makes no claim that an entry is protected.

## Stage 3: take profit

Determine and place take profit only after an actual entry, using the confirmed filled quantity. An opposite zone is not a prerequisite for Stage 1.

## Release boundary

Accept Stage 1 only through an isolated test account or exchange mock. Do not publish it as ready for live trading before stages 2 and 3, including partial fills and reconciliation, pass end-to-end acceptance.

The currently deployed First Sweep behavior uses three passive limits at 20%, 50%, and 80% of zone depth and requires a target before entry. It does not implement this contract. Do not silently switch a running assignment to the new behavior.
