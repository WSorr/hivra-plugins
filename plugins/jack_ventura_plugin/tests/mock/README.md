# Offline Jack acceptance

Run the current product contract against the exact built ZIP as described in the [package README](../../../../README.md#verify-jack-ventura-offline). The venue has no network access and asserts that every production mutation is a passive limit. The earlier mock scripts are historical regressions for their original package revisions; the build no longer offers those packages.

The [Hivra workspace test](../hivra/product_workspace_test.dart) uses
the same offline venue with Hivra's registry, permission grant, scheduler
and native WASM runtime. Run it from the Hivra Flutter checkout. Point
`JACK_PRODUCT_REPO` at this checkout and `JACK_PRODUCT_ARTIFACTS` at the
directory containing the exact Jack ZIP, its extracted `module.wasm`,
and `libhivra_ffi.dylib` from the Mac candidate. Do not use a live Capsule
or exchange credentials for this test.
