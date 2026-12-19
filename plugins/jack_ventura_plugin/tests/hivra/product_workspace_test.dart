import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:crypto/crypto.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hivra_app/ffi/hivra_bindings.dart';
import 'package:hivra_app/services/capsule_file_store.dart';
import 'package:hivra_app/services/plugin_capability_dispatcher.dart';
import 'package:hivra_app/services/plugin_host_api_service.dart';
import 'package:hivra_app/services/plugin_workspace_runtime.dart';
import 'package:hivra_app/services/user_visible_data_directory_service.dart';
import 'package:hivra_app/services/wasm_plugin_registry_service.dart';
import 'package:hivra_app/services/wasm_plugin_runtime_service.dart';

typedef Json = Map<String, dynamic>;

void main() {
  testProduct(linkedStop: false);
  testProduct(linkedStop: true);
}

void testProduct({required bool linkedStop}) {
  test(
    linkedStop
        ? 'the installed workspace places the next limit after a linked stop without restarting'
        : 'the packaged workspace starts, trades and changes instrument after Stop',
    () async {
      final path = Platform.environment['JACK_PRODUCT_ARTIFACTS']!;
      final repo = Platform.environment['JACK_PRODUCT_REPO']!;
      final manifest = jsonDecode(
        await File('$repo/plugins/jack_ventura_plugin/manifest.json')
            .readAsString(),
      ) as Json;
      final archive = File(
        '$path/jack_ventura_plugin-${manifest['release_version']}.zip',
      );
      final digest = sha256.convert(await archive.readAsBytes()).toString();
      final expectedModule = sha256
          .convert(await File('$path/module.wasm').readAsBytes())
          .toString();
      final process = await Process.start('node', [
        '$repo/plugins/jack_ventura_plugin/tests/mock/product-transport.cjs',
        if (linkedStop) '--linked-stop',
      ]);
      unawaited(stderr.addStream(process.stderr));
      final output = StreamIterator(
        process.stdout.transform(utf8.decoder).transform(const LineSplitter()),
      );
      addTearDown(() async {
        await process.stdin.close();
        await output.cancel();
        await process.exitCode;
      });
      Future<dynamic> exchange(Json request) async {
        process.stdin.writeln(jsonEncode(request));
        expect(await output.moveNext(), isTrue);
        final reply = jsonDecode(output.current) as Json;
        expect(reply['error'], isNull);
        return reply['value'];
      }

      Future<Json> status() async => await exchange({'op': 'status'}) as Json;

      final original = Directory.current;
      Directory.current =
          path; // FFI extracted from the tested Hivra Mac build.
      addTearDown(() => Directory.current = original);
      final folder = await Directory(path).createTemp('isolated-capsule-');
      addTearDown(() => folder.delete(recursive: true));
      final dirs = UserVisibleDataDirectoryService(
        runtimeRootOverride: folder.path,
      );
      final files = CapsuleFileStore(dirs: dirs);
      final registry = WasmPluginRegistryService(dataDirs: dirs);
      final record = await registry.installPluginFromFile(archive);
      expect(
        (await registry.resolveRuntimeBinding(record.pluginId!))
            .packageDigestHex,
        digest,
      );
      var now = (await status())['now'] as int;
      var ffiChecked = false;
      final wasm = WasmPluginRuntimeService(
        invokeJson:
            ({
              required Uint8List moduleBytes,
              required String entryExport,
              required Uint8List inputJsonBytes,
            }) {
              if (!ffiChecked) {
                expect(sha256.convert(moduleBytes).toString(), expectedModule);
                ffiChecked = true;
              }
              final input = jsonDecode(utf8.decode(inputJsonBytes)) as Json;
              input['observed_at_ms'] = now;
              final execution = input['execution'] as Json;
              if (execution['preparing_start'] == true) {
                // In the real VPS workflow setup and scheduled cycles have
                // different process generations.
                final worker = execution['runner_generation'] as String;
                execution['runner_generation'] = sha256
                    .convert(utf8.encode('setup:$worker'))
                    .toString();
              }
              return HivraBindings.invokeInstalledWasmJson(
                moduleBytes: moduleBytes,
                entryExport: entryExport,
                inputJsonBytes: Uint8List.fromList(
                  utf8.encode(jsonEncode(input)),
                ),
              );
            },
      );
      Object? transportFailure;
      final runtime = PluginWorkspaceRuntime(
        registry: registry,
        fileStore: files,
        readActiveCapsuleRootHex: () => 'a' * 64,
        runnerGeneration: 'b' * 64,
        scheduleTimers: false,
        resolveCredentialReferences: (_, refs) async => {
          for (final field in refs.keys) field: 'synthetic-$field',
        },
        capabilities: PluginCapabilityDispatcher(
          send: (method, uri, headers, body) async {
            try {
              expect(body, isNull);
              final reply = await exchange({
                'op': 'request',
                'method': method,
                'url': uri.toString(),
                'signed': headers.keys.any(
                  (h) => h.toLowerCase() == 'x-bx-apikey',
                ),
              }) as Json;
              now = reply.remove('now') as int;
              return reply;
            } catch (error) {
              transportFailure = error;
              rethrow;
            }
          },
        ),
        pluginHostApi: PluginHostApiService(
          handlers: [],
          resolveRuntimeBinding: registry.resolveRuntimeBinding,
          resolveRuntimeInvoke: (request, binding) =>
              wasm.invoke(request: request, binding: binding),
        ),
      );
      Future<Json> open() =>
          runtime.runWorkspaceAction(record: record, action: 'open');
      Future<Json> approve(String symbol, String timeframe) async {
        final draft = await open();
        final start = (draft['actions'] as List).singleWhere(
          (a) => a['host'] == 'workspace.start',
        );
        final settings = <String, dynamic>{
          for (final f in draft['fields'] as List)
            f['id'] as String: f['value'],
          'symbol': symbol,
          'zone_timeframe': timeframe,
          'entry_margin': 1.0,
        };
        expect(settings, isNot(contains('entry_mode')));
        final previous = await runtime.readWorkspaceExecution(record);
        final view = await runtime.setWorkspaceExecution(
          record: record,
          enabled: true,
          expiresAtMs: null,
          expectedRevision: previous?['revision'] as int?,
          approvedScope: {
            ...draft['schedule'] as Map,
            'start_action': start['id'],
          },
          credentialBindings: const {
            'default': {'api_key': 'test-key', 'secret_key': 'test-secret'},
          },
          settings: settings,
        );
        expect(
          (await runtime.readWorkspaceExecution(record))?['settings'],
          settings,
        );
        expect(view['summary'], contains(symbol));
        expect(view['summary'], contains(timeframe));
        return view;
      }

      Future<Json> tick() async {
        now = await exchange({'op': 'advance'}) as int;
        final view = await runtime.runScheduledWorkspaceCycle(record);
        expect(transportFailure, isNull);
        return view;
      }

      Future<Json> untilOrders(int count, int cycles) async {
        var view = await open();
        for (var i = 0; i < cycles; i++) {
          if ((await status())['sent'].length == count) return view;
          view = await tick();
        }
        expect(
          (await status())['sent'],
          hasLength(count),
          reason: '${view['message']} ${view['details']}',
        );
        return view;
      }

      expect((await status())['sent'], isEmpty);
      final started = await approve('DOGE-USDT', '5m');
      final instrument = (started['fields'] as List).singleWhere(
        (field) => field['id'] == 'symbol',
      );
      expect(instrument['change_notice'], contains('DOGE-USDT'));
      await untilOrders(1, 180);
      final first = (await status())['orders'].single as Json;
      expect(first['price'], '0.06000');
      expect(first['status'], 'NEW');
      expect(first['orderID'], isNotEmpty);
      final initialHistoryReads = (await status())['historyReads'];
      now = await exchange({'op': 'fill-first'}) as int;
      final activation = await tick();
      final activated = await status();
      if (linkedStop) {
        expect(activated['sent'], hasLength(2), reason: activation['details']);
        final orders = (activated['orders'] as List).cast<Json>();
        final stop = orders.last;
        expect(orders.first['status'], 'FILLED');
        expect(stop['type'], 'STOP_MARKET');
        expect(stop['status'], 'NEW');
        final assignment = (await runtime.readWorkspaceExecution(record))!;

        final filledStop = await exchange({'op': 'fill-stop'}) as Json;
        expect(filledStop['orderID'], stop['orderID']);
        expect(filledStop['status'], 'FILLED');
        expect(filledStop['executedQty'], orders.first['executedQty']);
        await tick();
        final unlinked = await status();
        expect(unlinked['quantity'], 0);
        expect(unlinked['sent'], hasLength(2));

        final residualId = await exchange({'op': 'link-stop-with-residual'});
        await tick();
        final outstanding = await status();
        expect(outstanding['quantity'], 0);
        expect(outstanding['sent'], hasLength(2));
        expect(
          (outstanding['orders'] as List).singleWhere(
            (o) => o['orderID'] == residualId,
          )['status'],
          'NEW',
        );

        expect(await exchange({'op': 'replace-residual-with-position'}), 12);
        for (var i = 0; i < 3; i++) {
          await tick();
        }
        expect((await status())['sent'], hasLength(2));
        expect(await exchange({'op': 'clear-position'}), 0);
        final cleared = await tick();
        expect(cleared['details'], contains('Stop loss filled'));
        expect((await status())['sent'], hasLength(2));
        await untilOrders(3, 12);
        for (var i = 0; i < 4; i++) {
          await tick();
        }
        final resumed = await status();
        expect(resumed['sent'], hasLength(3));
        final next = (resumed['orders'] as List).last as Json;
        expect(next['symbol'], 'DOGE-USDT');
        expect(next['status'], 'NEW');
        expect(next['price'], '0.05700');
        expect(next['timeInForce'], 'PostOnly');
        expect(next['orderID'], isNot(first['orderID']));
        final view = await open();
        expect(view['details'], contains(next['orderID']));
        final continued = (await runtime.readWorkspaceExecution(record))!;
        expect(continued['revision'], assignment['revision']);
        expect(continued['settings'], assignment['settings']);
        expect(ffiChecked, isTrue);
        await File('$path/isolated-hivra-post-stop.json').writeAsString(
          jsonEncode({
            'zip_sha256': digest,
            'wasm_sha256': expectedModule,
            'assignment_revision': continued['revision'],
            'settings': continued['settings'],
            'original_stop': filledStop['orderID'],
            'first_entry': first['orderID'],
            'next_entry': next,
            'cleared_view': cleared['details'],
            'owner_view': view['details'],
          }),
        );
        print(
          'PASS isolated Hivra ZIP: linked SL followed by one new limit '
          'without a new Start; order ID ${next['orderID']}',
        );
        return;
      }
      expect(
        activated['sent'],
        hasLength(4),
        reason: activation['details'].toString(),
      );
      expect(activated['historyReads'], initialHistoryReads);
      final beforeStop = activated['orders'] as List;
      expect(beforeStop.map((o) => o['status']), [
        'FILLED',
        'NEW',
        'NEW',
        'NEW',
      ]);
      expect(beforeStop.map((o) => o['type']), [
        'LIMIT',
        'STOP_MARKET',
        'LIMIT',
        'LIMIT',
      ]);
      expect(beforeStop[1]['closePosition'], isTrue);
      expect(beforeStop[1]['origQty'], beforeStop.first['executedQty']);
      final stopped = await runtime.setWorkspaceExecution(
        record: record,
        enabled: false,
        expiresAtMs: null,
        revoke: true,
      );
      expect(stopped['execution']['running'], isFalse);
      await expectLater(
        runtime.runScheduledWorkspaceCycle(record),
        throwsStateError,
      );
      expect((await status())['orders'], beforeStop);
      final reopened = await open();
      expect(
        (reopened['fields'] as List).firstWhere(
          (f) => f['id'] == 'symbol',
        )['value'],
        'DOGE-USDT',
      );
      expect(reopened['message'], contains('remain manual'));
      final switched = await approve('ETH-USDT', '15m');
      expect(switched['message'], isNot(contains('DOGE-USDT')));
      await untilOrders(5, 180);
      final after = (await status())['orders'] as List;
      expect(after.take(4), beforeStop);
      expect(after[4]['symbol'], 'ETH-USDT');
      expect(after[4]['status'], 'NEW');
      expect(ffiChecked, isTrue);
      final proof = {
        'zip_sha256': digest,
        'wasm_sha256': expectedModule,
        'earlier_limits_untouched': true,
        'both_add_ons_in_l1_fill_cycle': true,
        'stop_confirmed_in_l1_fill_cycle': true,
        'candle_reads_on_activation': 0,
        'doge_orders': beforeStop,
        'eth_order': after[4],
      };
      await File('$path/isolated-hivra-orders.json')
          .writeAsString(jsonEncode(proof));
      print(
        'PASS isolated Hivra ZIP: SL and both add-ons on L1 fill; Stop and a new ETH 15m order',
      );
    },
    timeout: const Timeout(Duration(minutes: 4)),
  );
}
