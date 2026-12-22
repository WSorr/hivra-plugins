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
  testProduct();
  testProduct(linkedExit: 'stop');
  testProduct(linkedExit: 'take');
}

void testProduct({String? linkedExit}) {
  final linkedClose = linkedExit != null;
  final linkedTake = linkedExit == 'take';
  final closeLabel = linkedTake ? 'Take profit filled' : 'Stop loss filled';
  test(
    linkedClose
        ? 'the installed workspace continues after its linked $linkedExit fills'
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
        if (linkedClose) '--linked-$linkedExit',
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
      String? firstStopId;
      if (linkedClose) {
        now = await exchange({'op': 'fill-first-partially'}) as int;
        await tick();
        final snapshot = await status();
        expect(snapshot['writeCount'], 2);
        final partial = snapshot['orders'] as List;
        expect(partial.map((order) => order['status']), [
          'PARTIALLYFILLED',
          'NEW',
        ]);
        final protection = partial.last as Json;
        expect(protection['type'], 'STOP_MARKET');
        expect(protection['closePosition'], isTrue);
        expect(protection['origQty'], partial.first['executedQty']);
        firstStopId = protection['orderID'] as String;
      }
      if (linkedExit == 'stop') {
        now = await exchange({
          'op': 'move-book',
          'bid': 0.05950,
          'ask': 0.05952,
        }) as int;
        final waiting = await tick();
        final atCrossing = ((await status())['orders'] as List)
            .cast<Json>()
            .where((order) => order['type'] == 'LIMIT');
        expect(atCrossing.map((order) => order['price']), [
          '0.06000',
          '0.05888',
        ]);
        expect(waiting['details'], contains('Waiting for a passive quote'));
      }
      now = await exchange({'op': 'fill-first'}) as int;
      final activation = await tick();
      final activated = await status();
      if (linkedClose) {
        final armedCount = linkedTake ? 5 : 4;
        expect(
          activated['writeCount'],
          armedCount,
          reason: activation['details'],
        );
        expect(
          activated['sent'],
          hasLength(armedCount),
          reason: activation['details'],
        );
        final orders = (activated['orders'] as List).cast<Json>();
        if (linkedExit == 'stop') {
          expect(
            orders
                .where((order) => order['type'] == 'LIMIT')
                .map((order) => order['price']),
            ['0.06000', '0.05888', '0.05952'],
          );
        }
        expect(orders.map((order) => order['type']), [
          'LIMIT',
          'STOP_MARKET',
          'LIMIT',
          'LIMIT',
          if (linkedTake) 'TAKE_PROFIT_MARKET',
        ]);
        expect(orders.map((order) => order['status']), [
          'FILLED',
          'NEW',
          'NEW',
          if (linkedTake) 'NEW',
          'NEW',
        ]);
        final stop = orders[1];
        expect(stop['orderID'], firstStopId);
        final closing = linkedTake ? orders.last : stop;
        if (linkedTake) {
          expect(closing['closePosition'], isTrue);
          expect(closing['side'], 'SELL');
          expect(closing['positionSide'], 'LONG');
          expect(closing['stopPrice'], '0.06480');
          expect(closing['origQty'], first['origQty']);
          expect(activation['details'], contains('5m opposite zone'));
          expect(activation['details'], contains(closing['orderID']));
        }
        final assignment = (await runtime.readWorkspaceExecution(record))!;

        final position = await exchange({'op': 'fill-add-ons'}) as int;
        final filledEntries = ((await status())['orders'] as List)
            .cast<Json>()
            .where((order) => order['type'] == 'LIMIT')
            .toList();
        expect(filledEntries, hasLength(3));
        expect(
          filledEntries.every((order) => order['status'] == 'FILLED'),
          isTrue,
        );
        final filledQuantity = filledEntries.fold<num>(
          0,
          (total, order) => total + num.parse(order['executedQty'] as String),
        );
        expect(position, filledQuantity);
        expect(position, greaterThan(num.parse(first['origQty'] as String)));
        for (var i = 0; i < 3; i++) {
          await tick();
        }
        final protected = await open();
        final details = (protected['details'] as String).split('\n');
        for (final entry in filledEntries) {
          final fill = details.singleWhere(
            (line) => line.contains(entry['orderID'] as String),
          );
          expect(fill, contains("${entry['executedQty']} filled"));
        }
        expect((await status())['sent'], hasLength(armedCount));

        final filledClose = await exchange({'op': 'fill-close'}) as Json;
        expect(filledClose['orderID'], closing['orderID']);
        expect(filledClose['status'], 'FILLED');
        expect(num.parse(filledClose['executedQty'] as String), position);
        final rejected = await tick();
        expect(
          rejected['message'],
          contains('closing order receipt does not match'),
        );
        final unlinked = await status();
        expect(unlinked['quantity'], 0);
        expect(unlinked['sent'], hasLength(armedCount));
        expect(unlinked['writeCount'], armedCount);

        final residualId = await exchange({'op': 'link-close-with-residual'});
        await tick();
        final outstanding = await status();
        expect(outstanding['quantity'], 0);
        expect(outstanding['sent'], hasLength(armedCount));
        expect(outstanding['writeCount'], armedCount);
        expect(outstanding['cancelled'], isEmpty);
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
        expect((await status())['writeCount'], armedCount);
        expect(await exchange({'op': 'clear-position'}), 0);
        if (linkedTake) {
          await tick();
          final cleaned = await status();
          expect(cleaned['sent'], hasLength(armedCount));
          expect(cleaned['writeCount'], armedCount);
          expect(cleaned['cancelled'], [firstStopId]);
          expect(
            (cleaned['orders'] as List).singleWhere(
              (order) => order['orderID'] == firstStopId,
            )['status'],
            'CANCELLED',
          );
          now = await exchange({'op': 'approach-next-setup'}) as int;
        }
        final cleared = await tick();
        expect(cleared['details'], contains(closeLabel));
        expect((await status())['sent'], hasLength(armedCount));
        await untilOrders(armedCount + 1, 12);
        for (var i = 0; i < 4; i++) {
          await tick();
        }
        final resumed = await status();
        expect(resumed['sent'], hasLength(armedCount + 1));
        expect(resumed['writeCount'], armedCount + 1);
        final next = (resumed['orders'] as List).last as Json;
        expect(next['symbol'], 'DOGE-USDT');
        expect(next['status'], 'NEW');
        expect(next['price'], '0.05700');
        expect(next['timeInForce'], 'PostOnly');
        expect(next['orderID'], isNot(first['orderID']));
        final view = await open();
        expect(view['details'], contains(next['orderID']));
        expect(view['details'], contains('Previous add-on 2 at 0.05952000'));
        expect(view['details'], contains('Previous add-on 3 at 0.05888000'));
        final continued = (await runtime.readWorkspaceExecution(record))!;
        expect(continued['revision'], assignment['revision']);
        expect(continued['settings'], assignment['settings']);
        expect(ffiChecked, isTrue);
        await File('$path/isolated-hivra-post-$linkedExit.json').writeAsString(
          jsonEncode({
            'zip_sha256': digest,
            'wasm_sha256': expectedModule,
            'assignment_revision': continued['revision'],
            'settings': continued['settings'],
            'closing_order': filledClose,
            'first_entry': first['orderID'],
            'confirmed_position_before_exit': position,
            'filled_entries': filledEntries,
            'next_entry': next,
            'cleared_view': cleared['details'],
            'owner_view': view['details'],
          }),
        );
        print(
          'PASS isolated Hivra ZIP: linked $linkedExit closed L1 and both add-ons, then one new limit '
          'without a new Start; order ID ${next['orderID']}',
        );
        return;
      }
      expect(
        activated['sent'],
        hasLength(5),
        reason: activation['details'].toString(),
      );
      expect(activated['writeCount'], 5);
      expect(activated['historyReads'], initialHistoryReads);
      final beforeStop = activated['orders'] as List;
      expect(beforeStop.map((o) => o['status']), [
        'FILLED',
        'NEW',
        'NEW',
        'NEW',
        'NEW',
      ]);
      expect(beforeStop.map((o) => o['type']), [
        'LIMIT',
        'STOP_MARKET',
        'LIMIT',
        'LIMIT',
        'TAKE_PROFIT_MARKET',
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
      final afterStop = await status();
      expect(afterStop['orders'], beforeStop);
      expect(afterStop['writeCount'], 5);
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
      await untilOrders(6, 180);
      final after = (await status())['orders'] as List;
      expect(after.take(5), beforeStop);
      expect(after.last['symbol'], 'ETH-USDT');
      expect(after.last['status'], 'NEW');
      expect(ffiChecked, isTrue);
      final proof = {
        'zip_sha256': digest,
        'wasm_sha256': expectedModule,
        'earlier_limits_untouched': true,
        'both_add_ons_in_l1_fill_cycle': true,
        'stop_confirmed_in_l1_fill_cycle': true,
        'candle_reads_on_activation': 0,
        'doge_orders': beforeStop,
        'eth_order': after.last,
      };
      await File('$path/isolated-hivra-orders.json')
          .writeAsString(jsonEncode(proof));
      print(
        'PASS isolated Hivra ZIP: SL, TP and both add-ons on L1 fill; Stop and a new ETH 15m order',
      );
    },
    timeout: const Timeout(Duration(minutes: 4)),
  );
}
