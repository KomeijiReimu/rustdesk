import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/generated_bridge.dart' show RustdeskImpl;
import 'package:flutter_hbb/mobile/widgets/quality_monitor.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:provider/provider.dart';

class _Binding extends Fake implements RustdeskImpl {
  final options = <String, String>{};
  @override
  String translate(
          {required String name, required String locale, dynamic hint}) =>
      name;
  @override
  String getLocalFlutterOption({required String k, dynamic hint}) =>
      options[k] ?? '';
  @override
  Future<void> setLocalFlutterOption(
      {required String k, required String v, dynamic hint}) async {
    options[k] = v;
  }
}

class _Frame extends Fake implements ui.Image {
  _Frame(this.width, this.height);
  @override
  final int width;
  @override
  final int height;
}

class _Images extends Fake with ChangeNotifier implements ImageModel {
  @override
  ui.Image? image = _Frame(1000, 1000);

  void frame(int width, int height) {
    image = _Frame(width, height);
    notifyListeners();
  }
}

class _Canvas extends Fake with ChangeNotifier implements CanvasModel {
  @override
  double x = 0;
  @override
  double y = 0;
  @override
  double scale = 2;
  double adjust = 0;
  @override
  double getAdjustY() => adjust;
}

class _Display extends Fake implements Display {
  @override
  double get scale => 2;
}

class _Peer extends Fake implements FfiModel {
  @override
  bool get isPeerLinux => true;
  @override
  final pi = PeerInfo()..displays.add(_Display());
  @override
  bool direct = true;
  @override
  final cachedPeerData = CachedPeerData()..streamType = 'TCP';
}

class _Quality extends QualityMonitorModel {
  _Quality(super.parent);

  void refresh() => notifyListeners();

  @override
  bool show = true;
  @override
  final data = QualityMonitorData()
    ..fps = '60'
    ..delay = '18'
    ..speed = '42kB/s'
    ..targetBitrate = '4048'
    ..codecFormat = 'H264'
    ..chroma = '4:4:4';
}

class _Session extends Fake implements FFI {
  @override
  late final _Quality qualityMonitorModel = _Quality(WeakReference(this));
  @override
  final _Peer ffiModel = _Peer();
  @override
  final _Images imageModel = _Images();
  @override
  final _Canvas canvasModel = _Canvas();
  @override
  final dialogManager = OverlayDialogManager();
  @override
  ConnType connType = ConnType.defaultConn;
}

void main() {
  late _Session session;
  const compact = '60 FPS · 18 ms · 42 kB/s · TCP Direct';
  final badge = find.descendant(
      of: find.byType(MobileQualityMonitor),
      matching: find.byType(DecoratedBox));
  final mobile = isMobile;
  setUp(() {
    isMobile = true;
    session = _Session();
    platformFFI.setBindingForTesting(_Binding());
  });
  tearDown(() => isMobile = mobile);

  Future<void> mount(WidgetTester tester,
      {Widget? canvas, double? keyBarHeight}) async {
    final key = GlobalKey<MobileQualityMonitorState>();
    await tester.pumpWidget(MultiProvider(
      providers: [
        ChangeNotifierProvider<ImageModel>.value(value: session.imageModel),
        ChangeNotifierProvider<CanvasModel>.value(value: session.canvasModel),
      ],
      child: MaterialApp(
        navigatorKey: globalKey,
        home: Scaffold(
            body: SafeArea(
                child: Stack(children: [
          if (canvas != null) Positioned.fill(child: canvas),
          if (keyBarHeight != null)
            MobileQualityMonitor.belowKeyHelp(
                SizedBox(height: keyBarHeight), key, session)
          else
            Positioned.fill(
                child: MobileQualityMonitor(key: key, ffi: session)),
          Positioned(
              left: 0,
              bottom: 0,
              width: 220,
              child: CheckboxListTile(
                value: true,
                onChanged: (_) => fail('settings must not toggle the monitor'),
                secondary: qualityMonitorButton(
                    kShortcutActionToggleQualityMonitor, key),
              )),
        ]))),
      ),
    ));
  }

  testWidgets(
      'uses the actual spare band after scaling, panning and keyboard adjustment',
      (tester) async {
    tester.view.physicalSize = const Size(800, 600);
    tester.view.devicePixelRatio = 1;
    tester.view.padding = const FakeViewPadding(left: 16, top: 28);
    addTearDown(tester.view.reset);
    session.canvasModel.adjust = 64;
    session.imageModel.frame(800, 400);
    await mount(tester, keyBarHeight: 64);
    expect(find.text(compact), findsOneWidget);
    expect(tester.getRect(badge).top, greaterThanOrEqualTo(28 + 64 + 400));

    session.canvasModel
      ..x = 400
      ..y = -120;
    session.imageModel.frame(400, 800);
    await tester.pump();
    expect(find.textContaining('TCP Direct'), findsOneWidget);
    expect(tester.getSize(badge).height, lessThanOrEqualTo(44));
    expect(tester.getRect(badge).right, lessThanOrEqualTo(16 + 400));
    expect(tester.getRect(badge).top, greaterThanOrEqualTo(28 + 64));

    session.connType = ConnType.viewCamera;
    session.canvasModel
      ..x = -12
      ..y = 0;
    session.imageModel.frame(400, 200);
    await mount(tester);
    expect(tester.getRect(badge).top, greaterThanOrEqualTo(28 + 64 + 400));
    session.canvasModel.adjust = 0;
    await mount(tester, keyBarHeight: 104);
    expect(tester.getRect(badge).top, greaterThanOrEqualTo(28 + 400));
    session.imageModel.frame(400, 300);
    await tester.pump();
    expect(tester.getRect(badge).top, greaterThanOrEqualTo(28 + 104));
  });

  testWidgets('compact TCP relay includes the live speed without diagnostic rows',
      (tester) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(800, 600);
    addTearDown(tester.view.reset);
    session.ffiModel.direct = false;
    session.ffiModel.cachedPeerData.streamType = 'Relay/TCP';
    session.qualityMonitorModel.data
      ..fps = '30'
      ..delay = '43'
      ..speed = '2457.60kB/s';
    session.qualityMonitorModel.updateQualityStatus({
      'tcp_rtt_ms': '9', 'host_tcp_rtt_ms': '14', 'decode_us': '4500',
    });
    await mount(tester);
    expect(find.text('30 FPS · 43 ms · 2.4 MB/s · TCP Relay'), findsOneWidget);
    final normal = tester.getSize(badge);
    expect(normal.height, lessThanOrEqualTo(44));

    tester.view.physicalSize = const Size(240, 520);
    session.qualityMonitorModel.data.speed = '315.25kB/s';
    session.qualityMonitorModel.refresh();
    await tester.pump();
    final text = tester.widget<Text>(find.textContaining('TCP Relay')).data!;
    expect(text.split('\n').length, lessThanOrEqualTo(2));
    expect(text.replaceAll('\n', ' · '),
        '30 FPS · 43 ms · 315.25 kB/s · TCP Relay');
    expect(tester.getSize(badge).height, lessThanOrEqualTo(44));
    expect(tester.getRect(badge).left, greaterThanOrEqualTo(0));

    tester.view.physicalSize = const Size(800, 600);
    tester.platformDispatcher.textScaleFactorTestValue = 1.8;
    addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
    await tester.pump();
    expect(tester.getSize(badge).height, greaterThan(normal.height));
    expect(find.textContaining('315.25 kB/s'), findsOneWidget);
    expect(tester.getRect(badge).right, lessThanOrEqualTo(800));
    await tester.pump(const Duration(seconds: 3));
    expect(find.textContaining('315.25 kB/s'), findsOneWidget);
    expect(tester.takeException(), isNull);
  });

  testWidgets('compact route wraps on a narrow screen without hiding UDP',
      (tester) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(240, 640);
    addTearDown(tester.view.reset);
    session.ffiModel.cachedPeerData.streamType = 'LAN/WebRTC';
    await mount(tester);
    expect(find.textContaining('LAN/WebRTC (UDP) Direct'), findsOneWidget);
    expect(find.textContaining('42 kB/s'), findsOneWidget);
    expect(tester.getSize(badge).height, lessThanOrEqualTo(44));
    expect(tester.getRect(badge).left, greaterThanOrEqualTo(0));
    expect(tester.getRect(badge).right, lessThanOrEqualTo(240));
  });

  testWidgets('mobile separates relay RTT from app delay and detailed peaks',
      (tester) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(240, 520);
    addTearDown(tester.view.reset);
    session.ffiModel.direct = false;
    session.ffiModel.cachedPeerData.streamType = 'Relay/TCP';
    session.qualityMonitorModel.data.fps = '0';
    session.qualityMonitorModel.updateQualityStatus({
      'tcp_rtt_ms': '9', 'host_tcp_rtt_ms': '14',
      'queue_us': '23', 'decode_us': '4500',
    });
    await bind.setLocalFlutterOption(
        k: 'mobile-quality-monitor', v: 'standard,35,1,0,,');
    await mount(tester);
    expect(find.textContaining('App delay 18 ms'), findsOneWidget);
    expect(find.textContaining('Local ↔ relay RTT 9 ms'), findsOneWidget);
    expect(find.textContaining('Host ↔ relay RTT 14 ms'), findsOneWidget);
    expect(find.textContaining('Peak'), findsNothing);
    expect(tester.getRect(badge).right, lessThanOrEqualTo(240));
    await bind.setLocalFlutterOption(
        k: 'mobile-quality-monitor', v: 'detailed,35,1,0,,');
    await mount(tester);
    expect(find.textContaining('Local ↔ relay RTT 9 ms'), findsOneWidget);
    expect(find.textContaining('Host ↔ relay RTT 14 ms'), findsOneWidget);
    expect(find.textContaining('Peak'), findsOneWidget);
    expect(find.textContaining('Send queue 23 µs'), findsOneWidget);
    expect(find.textContaining('Decode 4.5 ms'), findsOneWidget);
    expect(tester.getRect(badge).left, greaterThanOrEqualTo(0));
    expect(tester.getRect(badge).right, lessThanOrEqualTo(240));

    await tester.pump(const Duration(seconds: 2));
    session.qualityMonitorModel.updateQualityStatus({'tcp_rtt_ms': '11'});
    await tester.pump(const Duration(seconds: 1));
    expect(find.textContaining('Host ↔ relay RTT'), findsNothing);
    expect(find.textContaining('Local ↔ relay RTT 11 ms'), findsOneWidget);
    await tester.pump(const Duration(seconds: 2));
    expect(find.textContaining('Local ↔ relay RTT'), findsNothing);
    expect(find.textContaining('42kB/s'), findsOneWidget);
  });

  testWidgets(
      'compact overlay lets canvas receive touch, mouse, long press and drag',
      (tester) async {
    final events = <String>[];
    await mount(tester,
        keyBarHeight: 0,
        canvas: GestureDetector(
          behavior: HitTestBehavior.opaque,
          onTap: () => events.add('tap'),
          onLongPress: () => events.add('long'),
          onPanStart: (_) => events.add('drag'),
        ));
    final point = tester.getCenter(find.text(compact));
    await tester.tapAt(point);
    await tester.tapAt(point, kind: ui.PointerDeviceKind.mouse);
    await tester.longPressAt(point);
    await tester.dragFrom(point, const Offset(-60, 60));
    expect(events, ['tap', 'tap', 'long', 'drag']);
  });

  testWidgets(
      'preview edits are local, persist per orientation and override automatic fallback',
      (tester) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(480, 880);
    addTearDown(tester.view.reset);
    await mount(tester);
    Future<void> tap(Finder finder) async {
      await tester.tap(finder);
      await tester.pumpAndSettle();
    }

    final button = find.byTooltip('Quality monitor');
    await tap(button);
    expect(find.text('Background opacity: 35%'), findsOneWidget);
    await tap(find.text('Standard'));
    expect(find.text('60 FPS · 18 ms · 42kB/s\nDirect Connection · TCP'),
        findsOneWidget);
    await tap(find.text('Detailed'));
    await tap(find.byTooltip('Bottom left'));
    await tester.drag(
        find.textContaining('Target Bitrate'), const Offset(42, -54));
    await tester.pumpAndSettle();
    await tester.drag(find.byType(Slider), const Offset(-500, 0));
    await tester.pumpAndSettle();
    expect(find.text('Background opacity: 0%'), findsOneWidget);
    await tap(find.text('Apply'));
    expect(find.textContaining('Target Bitrate 4048 kb · H264 · 4:4:4'),
        findsOneWidget);
    final portrait = tester.getRect(badge);
    expect(portrait.left, greaterThan(8));
    expect(portrait.bottom, lessThan(872));

    tester.view.physicalSize = const Size(880, 480);
    await tester.pumpAndSettle();
    expect(find.text(compact), findsOneWidget);
    session.ffiModel.direct = false;
    session.ffiModel.cachedPeerData.streamType = 'Relay';
    session.qualityMonitorModel.refresh();
    session.imageModel.frame(880, 300);
    await tester.pump();
    expect(find.textContaining('Relay Connection'), findsOneWidget);
    expect(find.textContaining('Relay Connection · TCP'), findsNothing);
    expect(tester.getRect(badge).top, greaterThanOrEqualTo(300));

    // A short landscape screen has a scrollable settings dialog. A vertical
    // drag starting in the preview should still move the label, not the form.
    await tap(button);
    final preview = find.descendant(
        of: find.byType(CustomAlertDialog),
        matching: find.textContaining('Relay Connection'));
    final gesture = await tester.startGesture(tester.getCenter(preview));
    for (var i = 0; i < 3; i++) {
      await gesture.moveBy(const Offset(0, 10));
      await tester.pump();
    }
    await gesture.up();
    await tap(find.text('Apply'));
    expect(tester.getRect(badge).top, inExclusiveRange(8, 300));

    tester.view.physicalSize = const Size(480, 880);
    await mount(tester);
    expect(tester.getRect(badge), portrait);
    await tap(button);
    expect(find.text('Background opacity: 0%'), findsOneWidget);
    await tap(find.text('Restore default'));
    expect(find.text('Background opacity: 35%'), findsOneWidget);
    await tap(find.text('Cancel'));
    expect(tester.getRect(badge), portrait);
    await tap(button);
    await tap(find.text('Restore default'));
    await tap(find.text('Apply'));
    await mount(tester);
    expect(find.text('60 FPS · 18 ms · 42 kB/s · Relay'), findsOneWidget);
    expect(tester.getRect(badge).top, greaterThanOrEqualTo(300));
  });
}
