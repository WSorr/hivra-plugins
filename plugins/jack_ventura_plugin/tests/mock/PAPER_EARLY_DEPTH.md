# Jack Ventura Paper - Early Depth

This unsigned test Capsule has a separate Paper identity. It only requests
public BingX data and never uses an account, credentials, or an order API.

- Set the contract, zone timeframe, detection length, zone margin and total
  simulated notional. Start Paper and wait for L1 to be posted.
- The package uses the same pivot/ATR zone calculation as Jack. It freezes the
  selected confirmed zone and its five-row OHLCV estimate using closed candles
  from the origin through confirmation. Later or incomplete candles cannot
  move its limits.
- L1 rests at the line. The higher-volume band in each deeper pair sets a
  candidate L2 or L3. A band without volume or a valid price tick does not
  create a leg. Each leg can use at most one third of the total notional.
- Upon full simulated L1 fill, the same quote observation posts the fixed
  add-ons if still passive. This does not read candles or await a reclaim.
  A level already crossed on that observation is skipped, not chased.
- Fills require a later quote strictly beyond the resting price. Displayed
  liquidity caps the simulated fill when provided; neither queue priority nor
  exchange fills are reproduced. P&L is marked to the quote midpoint before
  fees and funding. This test package does not simulate exits.

Build locally with `scripts/build_jack_paper_early_depth.sh`. To replay the
packaged WASM without any network effects:

```sh
node plugins/jack_ventura_plugin/tests/mock/paper-early-depth.cjs \
  <paper-zip> <S-USDT-15m-fixture-directory> <result-json>
```

The fixture directory contains `15m-warmup.json`, `1m.json` and
`contract.json` from the saved market replay. The harness asserts three early
fills on S-USDT, the same ladder with a synthetic downside continuation, and
the recorded upper zone where history supports only one add-on.
