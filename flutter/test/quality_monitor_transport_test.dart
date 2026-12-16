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
      (false, 'Relay', 'Relay Connection · TCP'),
      (true, 'LAN/WebRTC', 'Direct Connection · LAN/WebRTC (UDP)'),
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

  test('a second display uses the snapshot until a live route arrives',
      () async {
    final source = _FakeFFI();
    final display = _FakeFFI();
    source.ffiModel.setConnectionType('peer', true, false, 'Relay');
    final cache =
        CachedPeerData.fromString(source.ffiModel.cachedPeerData.toString())!;
    await display.ffiModel.handleCachedPeerData(cache, 'peer');
    expect(display.qualityMonitorModel.connectionLabels,
        ['Relay Connection', 'TCP']);
    display.ffiModel.setConnectionType('peer', true, true, 'LAN/WebRTC');
    await display.ffiModel.handleCachedPeerData(cache, 'peer');
    expect(display.qualityMonitorModel.connectionLabels,
        ['Direct Connection', 'LAN/WebRTC (UDP)']);
    display.ffiModel.clear();
    expect(display.qualityMonitorModel.connectionLabels, isNull);
  });
}
