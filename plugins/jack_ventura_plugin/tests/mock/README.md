# Offline Jack acceptance

Run the current product contract against the exact built ZIP as described in the [package README](../../../../README.md#verify-jack-ventura-offline). The venue never transmits requests. It permits passive entries and the single closing stop only. The earlier mock scripts are historical regressions for their original package revisions; the build no longer offers those packages.

`product-zil-sweep-replay.cjs <zip> <result-json>` verifies the product ZIP with
recorded BingX public ZIL-USDT 15m candles and the 1m sweep tape. Quotes, private
responses, and fills are synthetic. It covers the first full and partial fill,
two fixed passive limits from closed sweep volume, page retry, a slow background
read, a lost stop receipt, and clearing the setup after a confirmed stop fill.
The stop-race cases require zero new limits when the stop executes during
the open-order check, the final quote, or after the final position snapshot.

The [Hivra workspace test](../hivra/product_workspace_test.dart) uses
the same offline venue with Hivra's registry, permission grant, scheduler
and native WASM runtime. Run it from the Hivra Flutter checkout. Point
`JACK_PRODUCT_REPO` at this checkout and `JACK_PRODUCT_ARTIFACTS` at the
directory containing the exact Jack ZIP, its extracted `module.wasm`,
and `libhivra_ffi.dylib` from the Mac candidate. Do not use a live Capsule
or exchange credentials for this test.
