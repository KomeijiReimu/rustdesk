import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/connection_recovery.dart';
import 'package:flutter_hbb/common/widgets/overlay.dart';
import 'package:flutter_hbb/generated_bridge.dart' show RustdeskImpl;
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _Binding extends Fake implements RustdeskImpl {
  final actions = <String>[];
  bool lockOnDisconnect = false;

  @override
  bool sessionGetToggleOptionSync(
          {required SessionID sessionId, required String arg, dynamic hint}) =>
      arg == 'lock-after-session-end' && lockOnDisconnect;

  @override
  Future<void> sessionRecoveryAction({
    required SessionID sessionId,
    required String action,
    required int round,
    dynamic hint,
  }) async => actions.add(action);

  @override
  String translate(
          {required String name, required String locale, dynamic hint}) =>
      name;
  @override
  String mainGetLocalOption({required String key, dynamic hint}) => '';
  @override
  String getLocalFlutterOption({required String k, dynamic hint}) => '';
  @override
  bool isDisableAb({dynamic hint}) => false;
  @override
  bool isDisableAccount({dynamic hint}) => false;
  @override
  bool isDisableGroupPanel({dynamic hint}) => false;
}

void main() {
  final binding = _Binding();
  const warning = 'Reconnecting can end privacy mode or lock the remote screen.';
  setUpAll(() async {
    isTest = true;
    platformFFI.setBindingForTesting(binding);
    await initGlobalFFI();
  });

  tearDown(() {
    gFFI.dialogManager.dismissAll();
    gFFI.ffiModel.recovery.reset();
    gFFI.ffiModel.waitForFirstImage.value = true;
    gFFI.qualityMonitorModel.resetForRecovery();
    gFFI.ffiModel.pi.features.privacyMode = false;
    binding.lockOnDisconnect = false;
    binding.actions.clear();
  });

  void phase(String value,
      {int attempt = 2,
      bool relay = false,
      bool canRelay = true,
      bool forcedRelay = false}) {
    gFFI.ffiModel.recovery.update({
      'round': '3',
      'attempt': '$attempt',
      'phase': value,
      'delay': '5',
      'relay': relay ? '1' : '0',
      'can_relay': canRelay ? '1' : '0',
      'forced_relay': forcedRelay ? '1' : '0',
      'reason': 'timeout',
    });
  }

  Future<void> mount(WidgetTester tester, Widget canvas) async {
    final page = BlockableOverlayState();
    final layer = ConnectionRecoveryLayer(gFFI)..attach(page);
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      home: layer.wrap(
        BlockableOverlay(
            state: page, underlying: layer.wrapDesktopCanvas(canvas)),
        onClose: () => binding.actions.add('close'),
      ),
    ));
  }

  testWidgets('recovery shields the canvas, not sign-in or retry after login fails',
      (tester) async {
    final focus = FocusNode();
    addTearDown(focus.dispose);
    var taps = 0;
    final hover = <bool>[];
    await mount(tester, MouseRegion(
      onEnter: (_) => hover.add(true),
      onExit: (_) => hover.add(false),
      child: Focus(
        autofocus: true,
        focusNode: focus,
        child: GestureDetector(
          behavior: HitTestBehavior.opaque,
          onTap: () => taps++,
          child: const Text('remote'),
        ),
      ),
    ));
    final mouse = await tester.createGesture(kind: PointerDeviceKind.mouse);
    await mouse.addPointer(location: const Offset(15, 15));
    addTearDown(mouse.removePointer);
    await tester.pump();
    expect(focus.hasFocus, isTrue);
    final canvas = tester.element(find.text('remote'));
    phase('connecting', attempt: 1);
    await tester.pump();
    expect(find.text('Reconnecting...'), findsOneWidget);
    expect(find.text('End session'), findsNothing);
    await tester.tapAt(const Offset(15, 15));
    focus.requestFocus();
    await tester.pump();
    expect(focus.hasFocus, isFalse);
    expect(taps, 0);
    expect(hover, [true, false]);
    await tester.pump(const Duration(seconds: 1));
    expect(find.text('End session'), findsOneWidget);

    final event = gFFI.ffiModel.startEventListener(gFFI.sessionId, 'peer');
    Future<void> recover(String phase) => event({
          'name': 'recovery',
          'round': '3',
          'attempt': '1',
          'phase': phase,
          'delay': '0',
          'relay': '0',
          'can_relay': '1',
          'forced_relay': '0',
          'reason': phase == 'failed' ? 'timeout' : '',
        });
    gFFI.dialogManager.show((_, close, __) => CustomAlertDialog(
          content: const Text('Sign in'),
          actions: [TextButton(onPressed: close, child: const Text('Approve'))],
        ));
    await recover('auth');
    await tester.pumpAndSettle();
    expect(find.text('Retry now'), findsNothing);
    expect(find.text('Approve').hitTestable(), findsOneWidget);
    await tester.tap(find.text('Approve'));
    await tester.pump();
    expect(find.text('Sign in'), findsNothing);
    await tester.tapAt(const Offset(15, 15));
    expect(taps, 0);

    // Password and 2FA submissions show this until the peer responds. A timeout
    // before PeerInfo must leave the recovery actions reachable in the same round.
    gFFI.dialogManager.showLoading('Logging in...', onCancel: closeConnection);
    await tester.pump();
    expect(find.text('Logging in...'), findsOneWidget);
    await recover('connecting');
    await tester.pump(Duration.zero);
    await recover('failed');
    await tester.pump();
    expect(find.text('Reconnection failed'), findsOneWidget);
    expect(find.text('Reconnect').hitTestable(), findsOneWidget,
        reason: 'Logging in... must not cover the retry action');
    await tester.tap(find.text('Reconnect'));
    expect(binding.actions, ['retry']);

    phase('ready');
    await tester.pump();
    // A different window can have acknowledged the first frame.
    expect(find.text('Connected, waiting for image...'), findsOneWidget);
    expect(find.text('remote'), findsNothing);
    focus.requestFocus();
    await tester.pump();
    await tester.tapAt(const Offset(15, 15));
    expect(focus.hasFocus, isFalse);
    expect(taps, 0);
    gFFI.ffiModel.waitForFirstImage.value = false;
    await tester.pump();
    expect(find.text('Connected, waiting for image...'), findsNothing);
    expect(tester.element(find.text('remote')), same(canvas));
    expect(hover, [true, false, true]);
    focus.requestFocus();
    await tester.pump();
    expect(focus.hasFocus, isTrue);
    await tester.tapAt(const Offset(15, 15));
    expect(taps, 1);
  });

  testWidgets('landscape progress stays actionable without duplicate retries',
      (tester) async {
    tester.view.physicalSize = const Size(568, 280);
    tester.view.devicePixelRatio = 1;
    tester.view.padding = const FakeViewPadding(left: 32, bottom: 16);
    addTearDown(tester.view.reset);
    await mount(tester, const SizedBox.expand());
    phase('waiting');
    await tester.pump();
    await tester.pump(const Duration(seconds: 1));
    expect(find.text('Round 3 · Attempt 2 · Retrying in 4 s'), findsOneWidget);
    await tester.tap(find.text('Retry now'));
    await tester.tap(find.text('Retry now'));
    expect(binding.actions, ['retry']);
    await tester.pump(const Duration(seconds: 1));
    await tester.tap(find.text('Use server relay once'));
    phase('image', relay: true);
    await tester.pump(const Duration(seconds: 1));
    expect(find.text('Connected, waiting for image...'), findsOneWidget);
    await tester.tap(find.text('Choose automatically'));
    await tester.pump(const Duration(seconds: 1));
    await tester.tap(find.text('Pause reconnection'));
    phase('paused');
    await tester.pump(const Duration(seconds: 1));
    expect(find.text('Reconnection paused'), findsOneWidget);
    await tester.tap(find.text('Reconnect'));
    phase('failed', canRelay: false);
    await tester.pump(const Duration(seconds: 1));
    expect(find.text('Reconnection failed'), findsOneWidget);
    expect(find.text('Use server relay once'), findsNothing);
    await tester.tap(find.text('End session'));
    expect(binding.actions,
        ['retry', 'relay', 'auto', 'cancel', 'retry', 'close']);
  });

  testWidgets('landscape route choices and screen warning scroll above confirmation',
      (tester) async {
    tester.view.physicalSize = const Size(568, 280);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    await mount(tester, const SizedBox.expand());
    binding.lockOnDisconnect = true;
    gFFI.ffiModel.cachedPeerData
      ..direct = true
      ..streamType = 'UDP';
    showConnectionMethodDialog(gFFI);
    await tester.pumpAndSettle();
    expect(find.text('Current connection: Direct Connection · UDP/KCP'),
        findsOneWidget);
    expect(find.textContaining('Recent delay:'), findsNothing);
    gFFI.qualityMonitorModel.updateQualityStatus({'delay': '42'});
    await tester.pump();
    expect(find.text('Recent delay: 42 ms'), findsOneWidget);
    expect(find.text(warning).hitTestable(), findsNothing);
    await tester.ensureVisible(find.text('Use server relay once'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Use server relay once'));
    await tester.pumpAndSettle();
    expect(binding.actions, isEmpty);
    await tester.drag(find.byType(SingleChildScrollView), const Offset(0, -400));
    await tester.pumpAndSettle();
    expect(find.text(warning).hitTestable(), findsOneWidget);
    await tester.tap(find.text('Reconnect'));
    await tester.pump();
    expect(binding.actions, ['relay']);

    phase('ready', canRelay: false);
    gFFI.qualityMonitorModel.resetForRecovery();
    binding.lockOnDisconnect = false;
    showConnectionMethodDialog(gFFI);
    await tester.pumpAndSettle();
    expect(find.text('Use server relay once'), findsNothing);
    expect(find.textContaining('Recent delay:'), findsNothing);
    expect(find.text(warning), findsNothing);
    await tester.sendKeyEvent(LogicalKeyboardKey.escape);
    await tester.pump();
    expect(find.text('Connection method'), findsNothing);
    expect(binding.actions, ['relay']);
  });

  testWidgets('forced relay is a policy, not a one-time route choice',
      (tester) async {
    await mount(tester, const SizedBox.expand());
    gFFI.ffiModel.pi.features.privacyMode = true;
    phase('ready', forcedRelay: true);
    showConnectionMethodDialog(gFFI);
    await tester.pumpAndSettle();
    expect(find.text('Always connect via relay'), findsOneWidget);
    expect(find.text('Use server relay once'), findsNothing);
    expect(find.text(warning), findsOneWidget);
    await tester.tap(find.text('Cancel'));
    await tester.pump();
    phase('paused', relay: true, forcedRelay: true);
    await tester.pump();
    expect(find.text('Always connect via relay'), findsOneWidget);
    expect(find.text('Choose automatically'), findsNothing);
    expect(find.text('Reconnect'), findsOneWidget);
    expect(binding.actions, isEmpty);
  });
}
