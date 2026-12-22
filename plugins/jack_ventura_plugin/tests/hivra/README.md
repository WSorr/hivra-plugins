# Jack Ventura acceptance in Hivra

The current [offline acceptance scenario](../mock/README.md) runs against an
installed package in a temporary Capsule. Provide the exact Jack ZIP, its
extracted `plugin/module.wasm` as `module.wasm`, and `libhivra_ffi.dylib` from
the matching macOS Hivra build in one isolated artifacts directory. The
transport supplies synthetic exchange replies and uses fixture credentials.

From an isolated copy of the matching Hivra Flutter checkout with resolved
dependencies, run the existing workspace test.

```sh
export JACK_PRODUCT_REPO=/path/to/hivra-plugins
export JACK_PRODUCT_ARTIFACTS=/path/to/isolated-test-artifacts
cp "$JACK_PRODUCT_REPO/plugins/jack_ventura_plugin/tests/hivra/product_workspace_test.dart" \
  test/jack_product_workspace_test.dart
flutter test --no-pub --reporter expanded test/jack_product_workspace_test.dart
```

The test checks the registered ZIP and WASM digests, the confirmed fill
quantities, the take profit at the opposite zone and the closing receipt for
each exit. In the stop case, one add-on waits at its frozen price while the
sibling rests. The waiting add-on posts when its price is passive again.
After TP, Jack checks that the account is flat and cancels its own outstanding stop.
Following clearance,
the next accepted order must appear with the same grant revision and settings
and the previous add-on outcomes must remain visible.

## Historical test16 cold Start

Run this case from the compatible Hivra test16 Flutter checkout on macOS:

```sh
export JACK_HYBRID_REPO=/path/to/hivra-plugins
export JACK_HYBRID_ARTIFACTS=/path/to/isolated-test-artifacts
flutter test --no-pub --reporter expanded \
  "$JACK_HYBRID_REPO/plugins/jack_ventura_plugin/tests/hivra/theta_cold_start_test.dart"
```

Provide the Entry Only ZIP matching the plugin manifest, its extracted `plugin/module.wasm` as `module.wasm`, and the test16 `libhivra_ffi.dylib` in the artifacts directory. The test installs the ZIP into a temporary capsule, confirms normal Start with fixture credentials, and checks the package and module hashes. It does not import a checkpoint or insert zones. All runtime network requests go to a local exchange mock.

The fixture contains public BingX 5m OHLCV for THETA-USDT (the source and time range are inside the compressed JSON). The book, private-request latency and later fill are simulated. The test must reconstruct the narrow and tradable zones, rest one SELL/SHORT at 0.1170, reconcile the simulated fill and reopen with no duplicate. This is not evidence of a live fill.
