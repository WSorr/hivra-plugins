import 'dart:convert';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hivra_app/screens/plugin_workspace_screen.dart';

void main() {
  testWidgets('The Hivra workspace renders the mock First Sweep states', (
    tester,
  ) async {
    tester.view.physicalSize = const Size(1440, 1000);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    final file = File(Platform.environment['JACK_FIRST_SWEEP_VIEW_FIXTURE']!);
    final views = jsonDecode(file.readAsStringSync()) as Map<String, dynamic>;
    for (final (label, text) in [
      ('blocked', 'Blocked · confirmed 4H history is not ready.'),
      (
        'waiting',
        'Waiting for the first fresh crossing from outside the 4H line.',
      ),
      (
        'protected',
        'Confirmed protection · stop quantity 30 · take-profit quantity 30.',
      ),
    ]) {
      final view = Map<String, dynamic>.from(views[label] as Map);
      await tester.pumpWidget(
        MaterialApp(
          home: PluginWorkspaceScreen(
            key: ValueKey(label),
            runWorkspaceAction: (action, settings) async => view,
          ),
        ),
      );
      await tester.pumpAndSettle();
      expect(tester.takeException(), isNull);
      expect(find.textContaining(text), findsOneWidget);
      if (label == 'protected') {
        final details = find.byKey(
          const ValueKey('plugin-calculation-details'),
        );
        await tester.ensureVisible(details);
        await tester.tap(details);
        await tester.pumpAndSettle();
        expect(find.text('Partial'), findsOneWidget);
        expect(find.text('Open'), findsNWidgets(2));
        expect(find.text('Client order ID'), findsOneWidget);
        expect(
          find.textContaining('Confirmed stop coverage 30 and TP coverage 30'),
          findsOneWidget,
        );
      }
    }
  });

  testWidgets('Saved Start confirms and submits the selected values', (
    tester,
  ) async {
    tester.view.physicalSize = const Size(1440, 1000);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    final file = File(Platform.environment['JACK_FIRST_SWEEP_VIEW_FIXTURE']!);
    final views = jsonDecode(file.readAsStringSync()) as Map;
    final saved = views['savedStart'] as Map?;
    if (saved == null) return; // The non-live fixture has no VPS Start.
    const selection = {
      'symbol': 'ETH-USDT',
      'entry_mode': 'One limit',
      'zone_timeframe': '1d',
    };
    const credentials = {
      'default': {'api_key': 'fixture-api', 'secret_key': 'fixture-secret'},
    };
    var confirmed = 0;
    await tester.pumpWidget(
      MaterialApp(
        home: PluginWorkspaceScreen(
          capabilities: const ['workspace.schedule'],
          runWorkspaceAction: (_, _) async => {
            ...Map<String, dynamic>.from(saved),
            'host_connection': {'target': 'local', 'saved': true},
            'execution': {
              'revoked': true,
              'enabled': false,
              'running': false,
              'credentials': credentials,
            },
          },
          listSecrets: () async => [
            {
              'id': 'fixture-api',
              'label': 'Fixture key',
              'secret_name': 'default:api_key',
            },
            {
              'id': 'fixture-secret',
              'label': 'Fixture secret',
              'secret_name': 'default:secret_key',
            },
          ],
          loadLocalChoices: (action, access, approved) async => {
            'options': switch (action) {
              'entry_modes' => ['One limit', 'First Sweep (3 limits)'],
              'zone_timeframes' => ['4h', '1d'],
              _ => ['ETH-USDT', 'DOGE-USDT'],
            },
          },
          configureExecution:
              ({
                required enabled,
                required expiresAtMs,
                expectedRevision,
                revoke = false,
                approvedScope,
                credentialBindings,
                settings = const {},
              }) async {
                expect(approvedScope?['start_action'], 'start_first_sweep');
                expect(settings, selection);
                confirmed++;
                return Map<String, dynamic>.from(
                  views['savedStartCycle'] as Map,
                );
              },
        ),
      ),
    );
    await tester.pumpAndSettle();
    Future<void> tap(Finder finder) async {
      await tester.ensureVisible(finder);
      await tester.tap(finder);
      await tester.pumpAndSettle();
    }

    await tap(find.byKey(const ValueKey('plugin-field-entry_mode')));
    await tap(find.text('One limit').last);
    await tap(find.byKey(const ValueKey('plugin-field-zone_timeframe')));
    await tap(find.text('1d').last);
    await tap(find.text('Start Jack LIVE on this device'));
    expect(confirmed, 0);
    expect(find.text('Draft instrument ETH-USDT'), findsOneWidget);
    expect(find.text('Draft entry mode One limit'), findsOneWidget);
    expect(find.text('Draft zone timeframe 1d'), findsOneWidget);
    await tap(find.text('Allow'));
    expect(confirmed, 1);
    expect(find.textContaining('ETH-USDT · 1D One limit'), findsOneWidget);
    await tester.pumpWidget(const SizedBox.shrink());
  });

  testWidgets(
    'An instrument choice leaves the VPS assignment intact until Start',
    (tester) async {
      tester.view.physicalSize = const Size(1440, 1000);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);
      final file = File(Platform.environment['JACK_FIRST_SWEEP_VIEW_FIXTURE']!);
      final views = jsonDecode(file.readAsStringSync()) as Map<String, dynamic>;
      final prepared = views['reviewInstrument'] as Map;
      final switchAction = (prepared['actions'] as List)
          .cast<Map>()
          .singleWhere((action) => action['host'] == 'workspace.start')['id'];
      final actions = <String>[];
      const host = '192.0.2.1';
      String visibleView = 'runningInstrument';
      Map<String, dynamic> view() {
        final result = Map<String, dynamic>.from(views[visibleView] as Map);
        final scope = result['schedule'] as Map;
        return {
          ...result,
          'host_connection': {'target': 'vps', 'host': host, 'saved': true},
          'execution': {
            'active': true,
            'enabled': true,
            'running': true,
            'revision': 7,
            'access': scope['access'],
            'credentials': {
              'default': {
                'api_key': 'fixture-api',
                'secret_key': 'fixture-secret',
              },
            },
          },
        };
      }

      await tester.pumpWidget(
        MaterialApp(
          home: PluginWorkspaceScreen(
            capabilities: const ['workspace.schedule'],
            runWorkspaceAction: (action, settings) async {
              actions.add(action);
              if (action == 'prepare_first_sweep_instrument') {
                expect(settings['symbol'], 'ETH-USDT');
                visibleView = 'reviewInstrument';
              } else if (action == 'cancel_first_sweep_instrument') {
                visibleView = 'runningInstrument';
              }
              return view();
            },
            loadLocalChoices: (action, access, approved) async {
              expect(action, 'instruments');
              return {
                'options': ['DOGE-USDT', 'ETH-USDT'],
              };
            },
            configureExecution:
                ({
                  required enabled,
                  required expiresAtMs,
                  expectedRevision,
                  revoke = false,
                  approvedScope,
                  credentialBindings,
                  settings = const {},
                }) async {
                  final action = approvedScope?['start_action'];
                  expect(action, switchAction);
                  expect(settings, isEmpty);
                  actions.add(action as String);
                  visibleView = 'switchedInstrument';
                  return view();
                },
          ),
        ),
      );
      await tester.pumpAndSettle();

      Future<void> tap(Finder finder) async {
        await tester.ensureVisible(finder);
        await tester.tap(finder);
        await tester.pumpAndSettle();
      }

      final symbol = find.byKey(const ValueKey('plugin-field-symbol'));
      final review = find.text('Restart…');
      final start = find.text('Confirm Restart: ETH-USDT on VPS $host');
      await tap(symbol);
      await tap(find.text('ETH-USDT'));
      expect(actions, ['open']);
      expect(start, findsNothing);
      await tap(review);
      expect(find.textContaining('Next assignment: ETH-USDT'), findsOneWidget);
      expect(
        find.textContaining('remain under manual management'),
        findsOneWidget,
      );
      await tap(find.text('Cancel Restart'));
      expect(start, findsNothing);
      expect(actions, [
        'open',
        'prepare_first_sweep_instrument',
        'cancel_first_sweep_instrument',
      ]);

      await tap(symbol);
      await tap(find.text('ETH-USDT'));
      await tap(review);
      await tap(start);
      expect(actions.last, switchAction);
      expect(find.textContaining('ETH-USDT · 4H First Sweep'), findsOneWidget);
      expect(
        find.textContaining(
          'Earlier assignments remain under manual management',
        ),
        findsOneWidget,
      );
      expect(tester.takeException(), isNull);
      await tester.pumpWidget(const SizedBox.shrink());
    },
  );
}
