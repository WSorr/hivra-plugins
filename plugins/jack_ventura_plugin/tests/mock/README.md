# Offline Jack acceptance

Run the scenario against the exact development ZIP selected for acceptance, following the [package README](../../../../README.md#verify-jack-ventura-offline). The mock records every order request, including rejected writes and requests whose replies are lost. The scenario checks for one position stop and up to one take-profit trigger per setup.

The fixture fixes the candles, the expected entry prices and the trades that fill them. For the closing trigger, it supplies a trade one tick before the expected level and then a trade at that level using the same book. The checks compare the requests and the workspace view with that independent tape.

## One Start through the next entry

| What the owner can do or see | What the mock must prove |
| --- | --- |
| Select the symbol, timeframe, margin and stop loss offset, then confirm Start. See the first accepted limit and its order ID. | Opening Jack sends zero order writes. One Start freezes the chosen settings. The first entry rests at the eligible line as one `PostOnly` limit. The stop uses the saved percentage beyond the far edge and rounds outward to the price tick. Retrying a lost placement receipt recovers the first order ID. |
| See the first partial fill and its protective stop. | A confirmed partial L1 fill arms one closing stop. Both add-ons wait for the full L1 fill. |
| See the first order fill completely and up to two passive add-ons. | With a usable pre-entry profile, add-ons that can rest post at the frozen prices on the cycle that confirms the full fill. A crossed price waits for a passive quote in the same protected position. Its sibling and TP can proceed independently. |
| See the take-profit trigger and order ID after L1 settles. | The trigger is on the closest confirmed untouched opposite liquidity line on the selected timeframe. The long replay targets 0.06480 and the short replay targets 0.06000. A jump past the closer line can leave the farther line eligible even if the book retreats behind the last trade. If the position closes during the quote read or the stop is cancelled after the position snapshot, the scenario requires zero TP attempts. A lost TP reply yields one accepted order and blocks another send. |
| See the stop or take profit close L1 and both add-ons. | The three confirmed fill quantities sum to the open position. The original trigger closes that full quantity, including add-ons filled after submission. A linked fill identifies the original trigger in `triggerOrderId`. A mismatched link leaves the closing order unresolved. |
| See Jack wait while an order or position is still open, then see the next accepted limit. | A remaining order and an open position each block the next entry. Jack cancels only remaining orders it can identify as belonging to this run. A complete inventory and a second flat snapshot precede the next setup. The same assignment and settings produce exactly one limit at a new eligible line. |
| Move the stop on BingX and close the short with a reduce-only limit. | The moved active stop blocks further entries. After a partial close, Jack cancels the add-on remainders and keeps the stop and TP. After a full close, Jack clears its remaining protection and can enter again under the same assignment. |
| See the moved stop close L1 and the first add-on. | The independently timed trigger closes the quantity on BingX. Jack cancels the unfilled farther limit and the remaining TP before looking for the next entry. |
| Check why an add-on was left unsent after a stop. | A stop clears deferred add-ons before a retreat can make them passive. The workspace still shows the outcome for each add-on after the next entry appears. |

`product.cjs` and the [Hivra workspace test](../hivra/README.md) use the same venue fixture for the linked closing scenarios. The Hivra test installs the ZIP through the registry, grants the workspace permission, invokes the native WASM runtime and advances each cycle explicitly. After TP fills, the fixture leaves the SL working until Jack's cancellation reaches the exchange.

The existing Stop and restart cases verify the owner's controls. Stop revokes future dispatches while accepted exchange orders retain their IDs and state. A fresh Start selects the next contract and checks existing exposure before a new order on that contract.

`product-zil-sweep-replay.cjs` uses recorded public ZIL-USDT 15m candles and the 1m sweep tape. Quotes, private replies and fills are synthetic. It covers full and partial entry fills, the closed-sweep-volume fallback, slow or failed history reads and a lost stop receipt. It requires zero new limits when the stop executes during the open-order check, at the final quote, after the initial position snapshot or after the stop snapshot. It also checks a TP fill between the closing-order reads and the add-on submission.
