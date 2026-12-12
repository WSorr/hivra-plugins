# Cold Start acceptance

Run this case from the compatible Hivra test16 Flutter checkout on macOS:

```sh
export JACK_HYBRID_REPO=/path/to/hivra-plugins
export JACK_HYBRID_ARTIFACTS=/path/to/isolated-test-artifacts
flutter test --no-pub --reporter expanded \
  "$JACK_HYBRID_REPO/plugins/jack_ventura_plugin/tests/hivra/theta_cold_start_test.dart"
```

Provide the Entry Only ZIP matching the plugin manifest, its extracted `plugin/module.wasm` as `module.wasm`, and the test16 `libhivra_ffi.dylib` in the artifacts directory. The test installs the ZIP into a temporary capsule, confirms normal Start with fixture credentials, and checks the package and module hashes. It does not import a checkpoint or insert zones. All runtime network requests go to a local exchange mock.

The fixture contains public BingX 5m OHLCV for THETA-USDT (the source and time range are inside the compressed JSON). The book, private-request latency and later fill are simulated. The test must reconstruct the narrow and tradable zones, rest one SELL/SHORT at 0.1170, reconcile the simulated fill and reopen with no duplicate. This is not evidence of a live fill.
