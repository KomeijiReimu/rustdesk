import 'dart:async';
import 'dart:convert';

import 'package:back_button_interceptor/back_button_interceptor.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/shared_state.dart';
import 'package:flutter_hbb/common/widgets/privacy_status.dart';
import 'package:flutter_hbb/common/widgets/session_control.dart';
import 'package:flutter_hbb/common/widgets/toolbar.dart'
    show toolbarPrivacyAction, toolbarPrivacyMode;
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/generated_bridge.dart' show RustdeskImpl;
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _Binding extends Fake implements RustdeskImpl {
  _Binding(this.send);
  final Future<void> Function(String, String) send;
  bool privacyOn = true;
  final privacyRequests = <(String, bool)>[];

  @override
  Future<void> sessionControlAction(
          {required SessionID sessionId,
          required String action,
          required String ticket,
          dynamic hint}) =>
      send(action, ticket);

  @override
  bool sessionGetToggleOptionSync(
          {required SessionID sessionId, required String arg, dynamic hint}) =>
      arg == 'privacy-mode' && privacyOn;

  @override
  bool sessionIsMultiUiSession({required SessionID sessionId, dynamic hint}) =>
      false;

  @override
  Future<void> sessionTogglePrivacyMode({
    required SessionID sessionId,
    required String implKey,
    required bool on,
    dynamic hint,
  }) async => privacyRequests.add((implKey, on));

  @override
  String translate(
          {required String name, required String locale, dynamic hint}) =>
      name.replaceAll(RegExp('[{}]'), '');
}

class _Peer extends FfiModel {
  _Peer(super.parent);

  // Skip unrelated display geometry, audit and input setup on cache replay.
  @override
  Future<void> handlePeerInfo(
      Map<String, dynamic> evt, String peerId, bool isCache) async {}
}

class _Window extends Fake implements FFI {
  _Window(this.id) {
    // Use separate GetX tags for the two windows in this single test isolate.
    PrivacyModeState.init(id);
    addTearDown(() => PrivacyModeState.delete(id));
  }

  @override
  final String id;
  @override
  final sessionId = SessionID('00000000-0000-0000-0000-000000000000');
  @override
  final dialogManager = OverlayDialogManager();
  @override
  bool get closed => false;
  @override
  late final ffiModel = _Peer(WeakReference(this))
    ..waitForFirstImage.value = false
    ..pi.features.privacyMode = true
    ..pi.platformAdditions[kPlatformAdditionsSupportedPrivacyModeImpl] = const [
      [kPrivacyModeImplMag, 'Magnifier'],
      [kPrivacyModeImplExcludeFromCapture, 'Exclude from capture'],
    ];
  late final event = ffiModel.startEventListener(sessionId, id);
  CachedPeerData get snapshot =>
      CachedPeerData.fromString(ffiModel.cachedPeerData.toString())!;

  Iterable<String?> checkedModes(WidgetTester tester) {
    final context = tester.element(find.byType(Scaffold));
    return toolbarPrivacyMode(PrivacyModeState.find(id), context, id, this)
        .where((item) => item.value)
        .map((item) => (item.child as Text).data);
  }
}

void main() {
  const covered = 'Remote screens covered. Keyboard and mouse blocked.';
  late _Binding binding;
  late _Window window;
  late OverlayDialogManager manager;
  late SessionControl control;
  late Completer<void> decline;
  final actions = <(String, String)>[];
  var closed = 0;

  setUp(() {
    actions.clear();
    closed = 0;
    decline = Completer<void>();
    binding = _Binding((action, ticket) async {
      actions.add((action, ticket));
      if (action == 'decline') await decline.future;
    });
    platformFFI.setBindingForTesting(binding);
    window = _Window('source');
    manager = window.dialogManager;
    control = window.ffiModel.sessionControl;
  });

  tearDown(() {
    manager.dismissAll();
    control.dispose();
  });

  void status(String ticket,
      {bool pending = false,
      int others = 1,
      bool allowed = true,
      Object? members}) {
    control.update({
      'others': '$others',
      'privacy': '$pending',
      'pending': '$pending',
      'allowed': '$allowed',
      'ticket': ticket,
      if (members != null) 'members': members,
    }, manager, onDecline: () => closed++);
  }

  String roster(int count) => jsonEncode([
        for (var slot = 1; slot <= count; slot++)
          {'slot': slot, 'peer_id': 'id-$slot', 'name': 'Device $slot'},
      ]);

  Future<void> mount(WidgetTester tester) => tester.pumpWidget(MaterialApp(
        navigatorKey: globalKey,
        home: Scaffold(body: control.menuLabel),
      ));

  testWidgets('privacy takeover requires confirmation of the current ticket',
      (tester) async {
    tester.view.physicalSize = const Size(360, 640);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    await mount(tester);
    manager.showLoading('Logging in...');
    await tester.pump();
    expect(find.text('Logging in...'), findsOneWidget);
    expect(control.menuLabel, isNull);
    await window.event({
      'name': 'session_control',
      'ticket': '1',
      'others': '2',
      'pending': 'true',
      'privacy': 'true',
      'allowed': 'true',
      'members': roster(2),
    });
    await tester.pumpAndSettle();
    expect(find.text('Logging in...'), findsNothing);
    expect(find.text('Other remote sessions: 2'), findsOneWidget);
    expect(find.textContaining('keeps privacy mode on'), findsOneWidget);
    expect(find.text('Device 1'), findsNothing);
    expect(find.byIcon(Icons.link_off_rounded), findsNothing);
    await BackButtonInterceptor.popRoute();
    await tester.sendKeyEvent(LogicalKeyboardKey.escape);
    await tester.pump(const Duration(minutes: 1));

    final oldButton = tester.widget<ElevatedButton>(find.byType(ElevatedButton));
    const current = '18446744073709551615';
    status(current, pending: true);
    oldButton.onPressed!();
    await tester.pumpAndSettle();
    expect(actions, isEmpty);
    expect(find.text('Other remote sessions: 1'), findsOneWidget);
    await tester.tap(find.text('Take over'));
    await tester.pumpAndSettle();
    expect(actions, [('takeover', current)]);
    expect(closed, 0);
    expect(control.menuLabel, isNull);
    expect(window.checkedModes(tester), isEmpty);

    await window.event({
      'name': 'update_privacy_mode',
      'inherited': kPrivacyModeImplExcludeFromCapture,
    });
    await window.event({
      'name': 'session_control',
      'ticket': '3',
      'others': '0',
      'pending': 'false',
      'privacy': 'false',
      'allowed': 'true',
    });
    await mount(tester);
    expect(find.text('Other remote sessions: 0'), findsOneWidget);
    expect(window.checkedModes(tester), ['Exclude from capture']);
    final display = _Window('second');
    await display.ffiModel.handleCachedPeerData(window.snapshot, display.id);
    expect(display.checkedModes(tester), ['Exclude from capture']);
  });

  testWidgets('a saved request does not check a mode or prevent retry or cancel',
      (tester) async {
    await mount(tester);
    final model = window.ffiModel;
    model.pi.currentDisplay = 0;
    model.pi.platformAdditions.remove(kPlatformAdditionsSupportedPrivacyModeImpl);
    await window.event({'name': 'update_privacy_mode'});
    expect(window.checkedModes(tester), isEmpty);
    await window.event({'name': 'privacy_status', 'state': 'failed', 'on': 'false'});
    final retry = toolbarPrivacyMode(PrivacyModeState.find(window.id),
        tester.element(find.byType(Scaffold)), window.id, window).single;
    expect(retry.value, isFalse);
    retry.onChanged!(true);
    toolbarPrivacyAction(window)!.onPressed!();
    expect(binding.privacyRequests, [('', true), ('', false)]);

    binding.privacyOn = false;
    for (final state in ['starting', 'deferred', 'login', 'retrying']) {
      binding.privacyRequests.clear();
      await window.event({'name': 'privacy_status', 'state': state, 'on': 'false'});
      expect(window.checkedModes(tester), isEmpty);
      toolbarPrivacyAction(window)!.onPressed!();
      expect(binding.privacyRequests, [('', false)]);
    }
  });

  testWidgets('a late display snapshot cannot undo a newer live privacy event',
      (tester) async {
    await mount(tester);
    await window.event({
      'name': 'update_privacy_mode',
      'inherited': kPrivacyModeImplExcludeFromCapture,
    });
    final oldSnapshot = window.snapshot;
    final display = _Window('second');
    await display.event({'name': 'update_privacy_mode', 'inherited': ''});
    await display.ffiModel.handleCachedPeerData(oldSnapshot, display.id);
    expect(display.checkedModes(tester), isEmpty);
  });

  testWidgets('confirmed privacy off beats a stale inherited-on snapshot',
      (tester) async {
    await mount(tester);
    await window.event({
      'name': 'update_privacy_mode',
      'inherited': kPrivacyModeImplExcludeFromCapture,
    });
    final oldSnapshot = window.snapshot;
    final display = _Window('second');
    await display.event({'name': 'privacy_status', 'state': 'off', 'on': 'false'});
    await display.event({'name': 'update_privacy_mode'});
    expect(display.checkedModes(tester), isEmpty);
    await display.ffiModel.handleCachedPeerData(oldSnapshot, display.id);
    expect(display.checkedModes(tester), isEmpty);
  });

  testWidgets('a monitor inherits the live checks only for its current round',
      (tester) async {
    await mount(tester);
    binding.privacyOn = false;
    await window.event({
      'name': 'privacy_status', 'state': 'active', 'on': 'true',
      'impl_key': kPrivacyModeImplMag, 'screen': 'true', 'input': 'true',
    });
    await window.event({'name': 'update_privacy_mode'});
    final display = _Window('second');
    await display.ffiModel.handleCachedPeerData(window.snapshot, display.id);
    expect(display.checkedModes(tester), ['Magnifier']);
    expect(display.ffiModel.privacyStatus.protected, isTrue);
    await display.event({
      'name': 'recovery', 'round': '2', 'phase': 'ready',
      'attempt': '0', 'delay': '0', 'reason': '',
    });
    await display.ffiModel.handleCachedPeerData(window.snapshot, display.id);
    expect(display.checkedModes(tester), isEmpty);
    expect(display.ffiModel.privacyStatus.protected, isFalse);
  });

  testWidgets('terminal legacy clears privacy and rejects late reports until the next round',
      (tester) async {
    final model = window.ffiModel;
    model.pi.platformAdditions['privacy_input_guard'] = true;
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      theme: MyTheme.lightTheme,
      home: Scaffold(body: PrivacyStatusBadge(model)),
    ));
    Future<void> phase(String name, String round) => window.event({
          'name': 'recovery', 'phase': name, 'round': round,
          'attempt': '0', 'delay': '0', 'reason': '',
        });
    const active = {
      'name': 'privacy_status', 'state': 'active', 'on': 'true',
      'impl_key': kPrivacyModeImplExcludeFromCapture,
      'screen': 'true', 'input': 'true',
    };

    await phase('ready', '1');
    status('7');
    await window.event(active);
    final snapshot = window.snapshot;
    await tester.pump();
    expect(find.text(covered), findsOneWidget);
    expect(model.privacyInputGuarded, isTrue);

    await phase('legacy', '1');
    await tester.pump();
    expect(find.text(covered), findsNothing);
    expect(model.privacyInputGuarded, isFalse);
    expect(window.checkedModes(tester), isEmpty);
    expect(control.menuLabel, isNotNull);

    await model.handleCachedPeerData(snapshot, window.id);
    await window.event(active);
    await window.event({
      'name': 'update_privacy_mode',
      'inherited': kPrivacyModeImplExcludeFromCapture,
      'restore_image_session': window.sessionId.toString(),
    });
    await tester.pump();
    expect(model.cachedPeerData.updatePrivacyMode, isEmpty);
    expect(find.text(covered), findsNothing);
    expect(window.checkedModes(tester), isEmpty);
    expect(binding.privacyRequests, isEmpty);

    await phase('image', '2');
    await window.event({...active, 'round': '1'});
    expect(model.privacyStatus.protected, isFalse);
    await window.event(active);
    await phase('ready', '2');
    await tester.pump();
    expect(find.text(covered), findsOneWidget);
    expect(window.checkedModes(tester), ['Exclude from capture']);
    await tester.pump(const Duration(seconds: 3));
    expect(find.text(covered), findsNothing);
    expect(model.privacyStatus.message, covered);
  });

  testWidgets('round-zero legacy still accepts unconfirmed inherited modes',
      (tester) async {
    await mount(tester);
    await window.event({
      'name': 'recovery', 'phase': 'legacy', 'round': '0',
      'attempt': '0', 'delay': '0', 'reason': '',
    });
    await window.event({
      'name': 'update_privacy_mode', 'inherited': kPrivacyModeImplMag,
    });
    expect(window.checkedModes(tester), ['Magnifier']);
    expect(window.ffiModel.privacyStatus.protected, isFalse);
  });

  testWidgets('privacy warnings collapse once and let remote input through',
      (tester) async {
    tester.view.physicalSize = const Size(320, 568);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    var taps = 0;
    final model = window.ffiModel;
    model.pi.platformAdditions['privacy_input_guard'] = true;
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      theme: MyTheme.lightTheme,
      home: Scaffold(body: Stack(fit: StackFit.expand, children: [
        GestureDetector(behavior: HitTestBehavior.opaque, onTap: () => taps++),
        PrivacyStatusBadge(model),
      ])),
    ));
    Future<void> report(String state,
        {bool screen = true,
        bool input = true,
        String impl = kPrivacyModeImplMag}) async {
      await window.event({
        'name': 'privacy_status', 'state': state, 'on': 'true',
        'impl_key': impl, 'screen': '$screen', 'input': '$input',
      });
      await tester.pump();
    }

    await report('legacy');
    expect(find.textContaining('Privacy mode is on.'), findsOneWidget);
    expect(find.textContaining('may be visible'), findsNothing);
    expect(model.privacyStatus.protected, isFalse);
    expect(model.privacyInputGuarded, isFalse);
    await tester.pump(const Duration(seconds: 5));
    expect(find.byIcon(Icons.info_outline), findsNothing);
    await report('unknown');
    expect(window.checkedModes(tester), ['Magnifier']);
    expect(find.text('Unable to verify screen and input protection.'),
        findsOneWidget);
    expect(find.textContaining('older version'), findsNothing);
    expect(model.privacyInputGuarded, isFalse);
    await report('active', input: false);
    const warning = 'Remote screens covered. Keyboard and mouse may still work.';
    await tester.tapAt(tester.getCenter(find.text(warning)));
    expect(taps, 1);
    await window.event({
      'name': 'msgbox', 'type': 'custom-error', 'title': 'Privacy mode',
      'text': 'Failed', 'link': '',
    });
    await tester.pump(const Duration(seconds: 4));
    await report('partial', input: false);
    expect(find.text(warning), findsOneWidget);
    await tester.pump(const Duration(seconds: 1));
    expect(find.byType(AlertDialog), findsNothing);
    await report('partial', input: false);
    expect(find.text(warning), findsNothing);
    expect(find.bySemanticsLabel(warning), findsOneWidget);
    final indicator = find.byIcon(Icons.warning_amber_rounded);
    await tester.tapAt(tester.getCenter(indicator));
    expect(taps, 2);

    await report('partial', screen: false);
    expect(find.textContaining('Input blocked on the remote device.'),
        findsOneWidget);
    expect(model.privacyInputGuarded, isTrue);
    await report('image_failed', input: false);
    expect(model.privacyStatus.protected, isFalse);
    expect(find.textContaining(covered), findsNothing);
    await report('image_failed');
    expect(model.privacyStatus.protected, isTrue);
    expect(find.text('$covered\nCustom image unavailable'), findsOneWidget);
    expect(find.byIcon(Icons.warning_amber_rounded), findsNothing);
    await tester.pump(const Duration(seconds: 3));
    expect(find.byIcon(Icons.verified_user_outlined), findsNothing);
    await report('active');
    expect(model.privacyInputGuarded, isTrue);
    expect(find.text(covered), findsOneWidget);
    await tester.pump(const Duration(seconds: 2));
    await report('active');
    await tester.pump(const Duration(seconds: 1));
    expect(find.text(covered), findsNothing);
    await report('active', impl: 'privacy_mode_impl_virtual_display');
    expect(find.text('Physical displays off. Keyboard and mouse blocked.'),
        findsOneWidget);
    await tester.pump(const Duration(seconds: 3));
  });

  testWidgets('only a live host exit announces its reason, once per transition',
      (tester) async {
    Future<void> showBadge(_Window view) => tester.pumpWidget(MaterialApp(
          navigatorKey: globalKey,
          home: Scaffold(
              body: PrivacyStatusBadge(view.ffiModel, key: UniqueKey())),
        ));
    const off = {'name': 'privacy_status', 'state': 'off', 'on': 'false'};
    await showBadge(window);
    await window.event(off);
    await tester.pump();
    expect(find.byIcon(Icons.warning_amber_rounded), findsNothing);
    for (final (reason, message) in [
      ('revoked', 'Privacy mode ended because permission was revoked.'),
      ('lost', 'Privacy protection ended.'),
      ('local', 'Privacy mode was turned off on the remote device.'),
    ]) {
      await window.event({
        'name': 'privacy_status', 'state': 'active', 'on': 'true',
        'screen': 'true', 'input': 'true',
      });
      await tester.pump();
      await window.event({...off, 'reason': reason});
      await window.event({'name': 'update_privacy_mode'});
      await tester.pump();
      expect(find.text(message), findsOneWidget);
      expect(window.ffiModel.privacyStatus.message, isNull);
      expect(window.checkedModes(tester), isEmpty);
      await tester.pump(const Duration(seconds: 4));
      await window.event({...off, 'reason': reason});
      await tester.pump(const Duration(seconds: 1));
      expect(find.text(message), findsNothing);
      await showBadge(window);
      expect(find.text(message), findsNothing);
    }

    final display = _Window('second');
    await showBadge(display);
    await display.ffiModel.handleCachedPeerData(window.snapshot, display.id);
    await tester.pump();
    expect(find.byIcon(Icons.warning_amber_rounded), findsNothing);
    await display.event({
      'name': 'recovery', 'round': '2', 'phase': 'ready',
      'attempt': '0', 'delay': '0', 'reason': '',
    });
    await display.event({...off, 'reason': 'local', 'round': '1'});
    await tester.pump();
    expect(find.byIcon(Icons.warning_amber_rounded), findsNothing);
  });

  testWidgets('declining without permission ends this session immediately',
      (tester) async {
    await mount(tester);
    status('7', pending: true, allowed: false);
    await tester.pumpAndSettle();
    expect(find.textContaining('do not have permission'), findsOneWidget);
    expect(find.text('Take over'), findsNothing);
    await tester.tap(find.text('End session'));
    expect(actions, [('decline', '7')]);
    expect(closed, 1);
    decline.complete();
    await tester.pumpAndSettle();
    expect(find.byType(AlertDialog), findsNothing);
  });

  testWidgets('ordinary sessions only show a count until the menu is opened',
      (tester) async {
    expect(control.menuLabel, isNull);
    status('10');
    await mount(tester);
    expect(find.text('Other remote sessions: 1'), findsOneWidget);
    expect(find.byType(AlertDialog), findsNothing);
    expect(actions, isEmpty);

    control.show();
    await tester.pumpAndSettle();
    expect(actions, [('query', '')]);
    await tester.tap(find.text('Cancel'));
    status('11', others: 2);
    await tester.pumpAndSettle();
    expect(find.text('Other remote sessions: 2'), findsOneWidget);
    expect(find.byType(AlertDialog), findsNothing);
    control.show();
    status('12', others: 2);
    await tester.pumpAndSettle();
    await tester.tap(find.text('Disconnect others'));
    status('13', others: 0);
    await tester.pumpAndSettle();
    expect(actions, [('query', ''), ('query', ''), ('takeover', '12')]);
    expect(closed, 0);
    expect(find.text('Other remote sessions: 0'), findsOneWidget);
    control.reset();
    await tester.pumpAndSettle();
    expect(find.textContaining('Other remote sessions:'), findsNothing);
  });

  testWidgets('only the selected slot in the current list is disconnected',
      (tester) async {
    tester.view.physicalSize = const Size(320, 568);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    status('20', others: 2, members: roster(2));
    await mount(tester);
    expect(find.text('Device 1'), findsNothing);
    control.show();
    await tester.pumpAndSettle();
    expect(find.text('id-2'), findsOneWidget);
    expect(find.text('Device 2'), findsOneWidget);
    final stale = tester.widget<IconButton>(find.byType(IconButton).at(1));
    const ticket = '18446744073709551615';
    status(ticket, others: 12, members: roster(12));
    stale.onPressed!();
    await tester.pumpAndSettle();
    expect(actions, [('query', '')]);
    await tester.drag(find.byType(ListView), const Offset(0, -900));
    await tester.pumpAndSettle();
    await tester.tap(find.byTooltip('Disconnect #12: id-12'));
    await tester.pumpAndSettle();
    expect(actions, [('query', ''), ('disconnect:12', ticket)]);
    expect(find.byType(AlertDialog), findsNothing);
    expect(closed, 0);
  });

  testWidgets('disconnecting everyone requires a separate current confirmation',
      (tester) async {
    status('30', others: 2, members: roster(2));
    await mount(tester);
    control.show();
    await tester.pumpAndSettle();
    await tester.tap(find.text('Disconnect others'));
    await tester.pumpAndSettle();
    expect(find.text('Disconnect all other remote control sessions?'),
        findsOneWidget);
    final stale = tester.widget<ElevatedButton>(find.byType(ElevatedButton));
    status('31', others: 3, members: roster(3));
    stale.onPressed!();
    await tester.pumpAndSettle();
    expect(find.text('Device 3'), findsOneWidget);
    await tester.tap(find.text('Disconnect others'));
    await tester.pumpAndSettle();
    expect(actions, [('query', '')]);
    await tester.tap(find.text('Disconnect others'));
    await tester.pumpAndSettle();
    expect(actions, [('query', ''), ('takeover', '31')]);
  });

  testWidgets('redacted IDs keep their slots across dialog reopenings',
      (tester) async {
    status('39', others: 3, members: jsonEncode([
      {'slot': 1, 'peer_id': 'id-1', 'name': 'Office'},
      {'slot': 2, 'peer_id': '', 'name': 'Laptop'},
      {'slot': 3, 'peer_id': '', 'name': ''},
    ]));
    await mount(tester);
    control.show();
    await tester.pumpAndSettle();
    expect(find.text('id-1'), findsOneWidget);
    expect(find.text('Laptop'), findsOneWidget);
    expect(find.text('#3'), findsOneWidget);
    final stale = tester.widget<IconButton>(find.byType(IconButton).first);
    await tester.tap(find.text('Close'));
    await tester.pumpAndSettle();
    control.show();
    stale.onPressed!();
    await tester.pumpAndSettle();
    await tester.tap(find.byTooltip('Disconnect #2: Laptop'));
    await tester.pumpAndSettle();
    expect(actions, [('query', ''), ('query', ''), ('disconnect:2', '39')]);
  });

  testWidgets('unapproved or invalid rosters never expose partial details',
      (tester) async {
    status('40', others: 2, members: roster(2), allowed: false);
    await mount(tester);
    control.show();
    await tester.pumpAndSettle();
    expect(find.text('Device 1'), findsNothing);
    expect(find.text('Disconnect others'), findsNothing);

    final first = {'slot': 1, 'peer_id': 'id-1', 'name': 'Device 1'};
    for (final invalid in [
      '[',
      [first],
      roster(1),
      jsonEncode([first, first]),
      jsonEncode([first, {...first, 'slot': 2, 'peer_id': '192.0.2.1'}]),
      jsonEncode([first, {...first, 'slot': 2, 'name': '界' * 171}]),
      jsonEncode([first, {...first, 'slot': 2, 'peer_id': '\u202eid'}]),
    ]) {
      status('41', others: 2, members: invalid);
      await tester.pumpAndSettle();
      expect(find.text('Other remote sessions: 2'), findsNWidgets(2));
      expect(find.text('Device 1'), findsNothing);
      expect(find.byIcon(Icons.link_off_rounded), findsNothing);
      expect(find.text('Disconnect all other remote control sessions?'),
          findsOneWidget);
    }
    expect(actions, [('query', '')]);
  });
}
