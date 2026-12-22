import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/overlay.dart';
import 'package:flutter_hbb/generated_bridge.dart' show RustdeskImpl;
import 'package:flutter_hbb/models/input_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

final _sessionId = UuidValue('00000000-0000-0000-0000-000000000000');

class _Binding extends Fake implements RustdeskImpl {
  final options = <String, String>{};

  @override
  String getLocalFlutterOption({required String k, dynamic hint}) =>
      options[k] ?? '';

  @override
  Future<void> setLocalFlutterOption(
      {required String k, required String v, dynamic hint}) async {
    options[k] = v;
  }

  @override
  String translate(
          {required String name, required String locale, dynamic hint}) =>
      name;

  @override
  Future<bool?> sessionGetToggleOption(
          {required UuidValue sessionId,
          required String arg,
          dynamic hint}) async =>
      true;

  @override
  Future<void> sessionReconnect(
      {required UuidValue sessionId,
      required bool forceRelay,
      dynamic hint}) async {}
}

class _Input extends Fake implements InputModel {
  @override
  bool setRelativeMouseMode(bool enabled) => false;
}

class _Peer extends FfiModel {
  _Peer(super.parent);

  @override
  Future<void> handlePeerInfo(
      Map<String, dynamic> evt, String peerId, bool isCache) async {}
}

class _FakeFFI extends Fake implements FFI {
  @override
  bool closed = false;

  @override
  UuidValue get sessionId => _sessionId;

  @override
  late final ffiModel = _Peer(WeakReference(this))
    ..waitForFirstImage.value = false;

  @override
  late final qualityMonitorModel = QualityMonitorModel(WeakReference(this));

  @override
  final inputModel = _Input();

  @override
  final dialogManager = OverlayDialogManager();
}

void main() {
  setUp(() => platformFFI.setBindingForTesting(_Binding()));

  testWidgets('route follows the live connection without waiting for FPS',
      (tester) async {
    final ffi = _FakeFFI();
    final event = ffi.ffiModel.startEventListener(_sessionId, 'peer');
    await ffi.qualityMonitorModel.checkShowQualityMonitor(_sessionId);
    await tester.pumpWidget(MaterialApp(
        home: Scaffold(
            body: Center(child: QualityMonitor(ffi.qualityMonitorModel)))));
    expect(find.textContaining('Connection'), findsNothing);

    for (final (direct, stream, label) in const [
      (false, 'Relay', 'Relay Connection'),
      (false, 'Relay/TCP', 'Relay Connection · TCP'),
      (false, 'Relay/WebSocket', 'Relay Connection · WebSocket'),
      (true, 'LAN/TCP', 'Direct Connection · LAN/TCP'),
      (true, 'LAN/WebRTC', 'Direct Connection · LAN/WebRTC (UDP)'),
      (true, 'WAN/TCP', 'Direct Connection · WAN/TCP'),
      (true, 'WAN/KCP4', 'Direct Connection · WAN/KCP4'),
      (true, 'WAN/KCP6', 'Direct Connection · WAN/KCP6'),
      (true, 'WAN/WebRTC', 'Direct Connection · WAN/WebRTC'),
      (true, 'UDP', 'Direct Connection · UDP/KCP'),
      (true, 'IPv6', 'Direct Connection · UDP/KCP (IPv6)'),
      (true, 'WebRTC/IPv6', 'Direct Connection · WebRTC/IPv6'),
      (false, 'WebRTC', 'Relay Connection · WebRTC'),
      (true, 'TCP', 'Direct Connection · TCP'),
    ]) {
      await event({
        'name': 'connection_ready',
        'direct': '$direct',
        'stream_type': stream,
      });
      await tester.pump();
      expect(find.text(label), findsOneWidget);
      expect(find.text('Transport'), findsNothing);
    }

    await event({'name': 'msgbox', 'type': 'restarting'});
    await tester.pump();
    expect(find.textContaining('Connection'), findsNothing);
    await event({
      'name': 'connection_ready',
      'direct': 'false',
      'stream_type': 'WebSocket',
    });
    await tester.pump();
    expect(find.text('Relay Connection · WebSocket'), findsOneWidget);
  });

  testWidgets('shows measured delay at idle and separates relay legs and peaks',
      (tester) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(238, 220);
    addTearDown(tester.view.reset);
    final ffi = _FakeFFI();
    final event = ffi.ffiModel.startEventListener(_sessionId, 'peer');
    await ffi.qualityMonitorModel.checkShowQualityMonitor(_sessionId);
    await tester.pumpWidget(MaterialApp(
        home: Scaffold(
            body: Center(child: QualityMonitor(ffi.qualityMonitorModel)))));
    Future<void> sample(Map<String, String> fields) async {
      await event({'name': 'update_quality_status', ...fields});
      await tester.pump();
    }

    ffi.ffiModel.setConnectionType('peer', true, false, 'Relay/TCP');
    await sample({
      'fps': '{"0":0}',
      'tcp_rtt_ms': '8',
      'host_tcp_rtt_ms': '17',
      'encode_us': '3400',
      'queue_us': '280',
      'write_us': '12',
      'decode_us': '1500',
    });
    await sample({'delay': '43'});
    for (final text in [
      'App delay', '43 ms', 'Local ↔ relay RTT', '8 ms', 'Host ↔ relay RTT',
      '17 ms', 'Peak', 'Encode', '3.4 ms', 'Send queue', '280 µs',
      'Socket write', '12 µs', 'Decode', '1.5 ms',
    ]) {
      expect(find.text(text), findsOneWidget);
    }
    expect(tester.takeException(), isNull);
    await sample({'tcp_rtt_ms': '0', 'queue_us': '', 'delay': ''});
    expect(find.text('Local ↔ relay RTT'), findsNothing);
    expect(find.text('Send queue'), findsNothing);
    expect(find.text('17 ms'), findsOneWidget);
    expect(find.text('43 ms'), findsOneWidget);
    ffi.ffiModel.setConnectionType('peer', true, true, 'WAN/TCP');
    await tester.pump();
    expect(find.text('17 ms'), findsNothing);
    expect(find.text('43 ms'), findsNothing);
    expect(find.text('Peak'), findsNothing);
    await sample({'tcp_rtt_ms': '7', 'host_tcp_rtt_ms': '9'});
    expect(find.text('TCP RTT'), findsOneWidget);
    expect(find.text('7 ms'), findsOneWidget);
    expect(find.text('9 ms'), findsNothing);
    await sample({'tcp_rtt_ms': ''});
    expect(find.text('9 ms'), findsOneWidget);
    ffi.qualityMonitorModel.resetForRecovery();
    await tester.pump();
    expect(find.text('TCP RTT'), findsNothing);
  });

  testWidgets('desktop width previews, persists and resets to automatic sizing',
      (tester) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(900, 720);
    addTearDown(tester.view.reset);
    final ffi = _FakeFFI();
    final model = ffi.qualityMonitorModel;
    await model.checkShowQualityMonitor(_sessionId);
    await tester.pumpWidget(MaterialApp(
        navigatorKey: globalKey,
        home: Scaffold(body: Center(child: QualityMonitor(model)))));
    final panel = find.byType(QualityMonitor);
    final preview = find.ancestor(
        of: find.descendant(
            of: find.byType(CustomAlertDialog), matching: find.text('Speed')),
        matching: find.byType(FittedBox));
    Future<void> open() async {
      QualityMonitor.adjustWidth(ffi);
      await tester.pumpAndSettle();
    }

    Future<void> tap(String text) async {
      await tester.tap(find.text(text));
      await tester.pumpAndSettle();
    }

    const key = 'desktop-quality-monitor-width';
    expect(tester.getSize(panel).width, 200);
    await open();
    await tap('Custom');
    await tester.drag(find.byType(Slider), const Offset(-500, 0));
    await tester.pumpAndSettle();
    expect(tester.getSize(preview).width, 160);
    expect(tester.getSize(panel).width, 200);
    await tap('Cancel');
    expect(bind.getLocalFlutterOption(k: key), isEmpty);

    await open();
    ffi.ffiModel.setConnectionType('peer', true, false, 'Relay/TCP');
    model.updateQualityStatus({'tcp_rtt_ms': '8', 'host_tcp_rtt_ms': '17'});
    await tester.pump();
    expect(tester.getSize(panel).width, 256);
    expect(find.text('17 ms'), findsNWidgets(2));
    await tester.drag(find.byType(Slider), const Offset(500, 0));
    await tester.pumpAndSettle();
    expect(tester.getSize(preview).width, 360);
    await tap('Apply');
    expect(tester.getSize(panel).width, 360);
    expect(bind.getLocalFlutterOption(k: key), '360');

    tester.view.physicalSize = const Size(124, 180);
    await tester.pump();
    expect(tester.getSize(panel).width, lessThanOrEqualTo(104));
    expect(tester.takeException(), isNull);
    tester.view.physicalSize = const Size(900, 720);
    await tester.pump();
    expect(tester.getSize(panel).width, 360);
    await open();
    expect(find.text('360 px'), findsOneWidget);
    await tap('Restore default');
    expect(find.text('256 px'), findsOneWidget);
    await tap('Apply');
    expect(tester.getSize(panel).width, 256);
    expect(bind.getLocalFlutterOption(k: key), isEmpty);
    await tester.pump(const Duration(seconds: 3));
    expect(find.text('17 ms'), findsNothing);
    expect(tester.getSize(panel).width, 200);
  });

  test('a second display uses the snapshot until a live route arrives',
      () async {
    final source = _FakeFFI();
    final display = _FakeFFI();
    source.ffiModel.setConnectionType('peer', true, false, 'Relay');
    final cache =
        CachedPeerData.fromString(source.ffiModel.cachedPeerData.toString())!;
    await display.ffiModel.handleCachedPeerData(cache, 'peer');
    expect(display.qualityMonitorModel.connectionLabels, ['Relay Connection']);
    display.ffiModel.setConnectionType('peer', true, true, 'LAN/WebRTC');
    await display.ffiModel.handleCachedPeerData(cache, 'peer');
    expect(display.qualityMonitorModel.connectionLabels,
        ['Direct Connection', 'LAN/WebRTC (UDP)']);
    display.ffiModel.clear();
    expect(display.qualityMonitorModel.connectionLabels, isNull);
  });
}
