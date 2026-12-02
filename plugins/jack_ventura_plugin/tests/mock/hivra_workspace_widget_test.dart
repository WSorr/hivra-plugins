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
}
