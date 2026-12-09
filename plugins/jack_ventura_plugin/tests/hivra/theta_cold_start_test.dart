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

class Exchange {
  Exchange(this.process)
    : output = StreamIterator(
        process.stdout.transform(utf8.decoder).transform(const LineSplitter()),
      );
  final Process process;
  final StreamIterator<String> output;

  Future<dynamic> ask(Json request) async {
    process.stdin.writeln(jsonEncode(request));
    if (!await output.moveNext()) throw StateError('Exchange mock ended');
    final response = jsonDecode(output.current) as Json;
    if (response.containsKey('error'))
      throw StateError(response['error'] as String);
    return response['value'];
  }

  Future<void> close() async {
    await process.stdin.close();
    await output.cancel();
    await process.exitCode;
  }
}

void main() {
  test('test16 locally installs the hybrid ZIP and executes its owner-approved workspace against the exchange mock', () async {
    final path = Platform.environment['JACK_HYBRID_ARTIFACTS']!;
    final repo = Platform.environment['JACK_HYBRID_REPO']!;
    final manifest = jsonDecode(
      await File(
        '$repo/plugins/jack_ventura_plugin/manifest.entry-only-local.json',
      ).readAsString(),
    ) as Json;
    final version = manifest['release_version'] as String;
    final archive = File('$path/jack_ventura_plugin-$version.zip');
    final archiveHash = sha256.convert(await archive.readAsBytes()).toString();
    final moduleHash = sha256
        .convert(await File('$path/module.wasm').readAsBytes())
        .toString();
    final process = await Process.start('node', [
      '$repo/plugins/jack_ventura_plugin/tests/hivra/theta-exchange.cjs',
    ]);
    unawaited(stderr.addStream(process.stderr));
    final exchange = Exchange(process);
    addTearDown(exchange.close);
    final original = Directory.current;
    Directory.current =
        path; // Resolve the dylib extracted from the test16 archive.
    addTearDown(() => Directory.current = original);
    final evidence = File('$path/hivra-local-executions.jsonl');
    await evidence.writeAsString('');

    final demo = await exchange.ask({'kind': 'reset'}) as Json;
    final hive = await Directory(path).createTemp('isolated-workspace-');
    addTearDown(() => hive.delete(recursive: true));
    final owner = 'a' * 64;
    final runner = 'b' * 64;
    final settings = demo['settings'] as Json;
    final dirs = UserVisibleDataDirectoryService(
      runtimeRootOverride: hive.path,
    );
    final files = CapsuleFileStore(dirs: dirs);
    final registry = WasmPluginRegistryService(dataDirs: dirs);
    final record = await registry.installPluginFromFile(archive);
    final plugin = record.pluginId!;
    expect(record.pluginVersion, version);
    expect(
      (await registry.resolveRuntimeBinding(plugin)).packageDigestHex,
      archiveHash,
    );
    var now = demo['now'] as int;
    String? actualModuleHash;
    final wasm = WasmPluginRuntimeService(
      invokeJson:
          ({
            required Uint8List moduleBytes,
            required String entryExport,
            required Uint8List inputJsonBytes,
          }) {
            actualModuleHash ??= sha256.convert(moduleBytes).toString();
            expect(actualModuleHash, moduleHash);
            // Keep the mock venue's recorded times while running the unmodified host and package.
            final input = jsonDecode(utf8.decode(inputJsonBytes)) as Json;
            input['observed_at_ms'] = now;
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
    final host = PluginWorkspaceRuntime(
      registry: registry,
      fileStore: files,
      readActiveCapsuleRootHex: () => owner,
      runnerGeneration: runner,
      scheduleTimers: false,
      resolveCredentialReferences: (_, refs) async => {
        for (final field in refs.keys)
          field: 'hivra-synthetic-credential-$field',
      },
      capabilities: PluginCapabilityDispatcher(
        send: (method, uri, headers, body) async {
          try {
            expect(body, isNull);
            final signed = headers.keys.any(
              (h) => h.toLowerCase() == 'x-bx-apikey',
            );
            final reply = await exchange.ask({
              'kind': 'http',
              'method': method,
              'url': uri.toString(),
              'signed': signed,
            }) as Json;
            final t = reply.remove('now') as int;
            if (t > now) now = t;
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
    Future<Json> action(String name, [Json? changes]) =>
        host.runWorkspaceAction(
          record: record,
          action: name,
          settings: changes ?? {},
        );
    Map<String, Map<String, String>> references(Json access) => {
      for (final alias in (access['credentials'] as Map).entries)
        alias.key as String: {
          for (final field in alias.value as List)
            field['id'] as String:
                'fixture-reference-' + field['id'].toString(),
        },
    };

    final open = await action('open');
    final connectAccess = open['access'] as Json;
    await host.setWorkspaceExecution(
      record: record,
      enabled: true,
      expiresAtMs: null,
      approvedScope: {
        'version': 2,
        'description': 'Read synthetic account access',
        'access': connectAccess,
      },
      credentialBindings: references(connectAccess),
    );
    final connected = await action('connect', settings);
    expect(transportFailure, isNull);
    final start = (connected['actions'] as List).singleWhere(
      (a) => a['host'] == 'workspace.start',
    );
    final scope = {
      ...connected['schedule'] as Map<String, dynamic>,
      'start_action': start['id'],
    };
    final prior = await host.readWorkspaceExecution(record);
    final started = await host.setWorkspaceExecution(
      record: record,
      enabled: true,
      expiresAtMs: null,
      expectedRevision: prior!['revision'] as int,
      approvedScope: scope,
      credentialBindings: references(scope['access'] as Json),
      settings: settings,
    );
    expect(started['summary'], contains(settings['entry_mode']));
    final grant = await host.readWorkspaceExecution(record);
    expect(grant?['executor'], 'local');
    expect(grant?['settings'], settings);
    expect(grant?['package_digest'], archiveHash);

    Future<Json> status() async =>
        (await exchange.ask({'kind': 'status'})) as Json;
    Future<Json> tick({bool hit = false}) async {
      now = (await exchange.ask({
        'kind': 'advance',
        'now': now + 100,
        'hit': hit,
      })) as int;
      final view = await action('first_sweep_cycle');
      expect(transportFailure, isNull);
      return view;
    }

    final capsule = await files.capsuleDirForHex(owner, create: true);
    Future<Json> saved() async => jsonDecode(
      (await files.readPluginState(capsule, plugin, 'workspace.v1.json'))!,
    ) as Json;
    final initial = (await saved())['first_sweep']['review']['frames']['5m'];
    expect(initial['calculation']['last_open'], isNull);
    for (var i = 0; i < 200 && (await status())['sent'] == 0; i++) {
      await tick();
    }
    final before = await status();
    expect(before['sent'], 1, reason: jsonEncode(before));
    final row = (before['orders'] as List).single as Json;
    expect(
      [
        row['positionSide'],
        row['side'],
        row['type'],
        row['timeInForce'],
        row['price'],
        row['status'],
      ],
      ['SHORT', 'SELL', 'LIMIT', 'PostOnly', '0.1170', 'NEW'],
    );
    expect(before['stats']['closed'], greaterThanOrEqualTo(5000));
    expect(before['stats']['latency'], greaterThan(15000));
    final zone = (await saved())['first_sweep']['stage_one']['zone'];
    expect(zone['line'], 0.1169);
    await tick(hit: true);
    await tick();
    final after = await status();
    final onReopen = await host.runWorkspaceAction(
      record: record,
      action: 'open',
      readOnly: true,
    );
    expect(after['sent'], 1);
    expect(after['orders'][0]['status'], 'FILLED');
    expect(after['side'], 'SHORT');
    expect(after['openQty'], greaterThan(0));
    expect(onReopen['message'], contains('Entry confirmed'));
    final proof = {
      'case': 'cold_start_theta_5m',
      'source': 'BingX closed candles; simulated quote delay, retest and fills',
      'sha256': archiveHash,
      'settings': settings,
      'before': before,
      'after': after,
      'final_message': onReopen['message'],
    };
    await evidence.writeAsString(
      jsonEncode(proof) + '\n',
      mode: FileMode.append,
    );
    print(
      'PASS Hivra cold Start THETA 5m: ${before['stats']['closed']} bars, ${before['stats']['latency']}ms, ${row['price']} ${after['side']} x ${after['openQty']} FILLED; ${after['sent']} submission',
    );
  }, timeout: const Timeout(Duration(minutes: 4)));
}
