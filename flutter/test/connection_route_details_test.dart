import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/connection_route_details.dart';
import 'package:flutter_hbb/generated_bridge.dart' show RustdeskImpl;
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

class _Binding extends Fake implements RustdeskImpl {
  @override
  String translate({required String name, required String locale, dynamic hint}) =>
      name.replaceAll(RegExp('[{}]'), '');
}

class _Session extends Fake implements FFI {
  @override
  final sessionId = UuidValue('00000000-0000-0000-0000-000000000000');
  @override
  late final ffiModel = FfiModel(WeakReference(this));
  @override
  late final qualityMonitorModel = QualityMonitorModel(WeakReference(this));
}

void main() {
  setUp(() => platformFFI.setBindingForTesting(_Binding()));

  testWidgets('attempts can arrive before ready, with no premature current route',
      (tester) async {
    final ffi = _Session();
    final event = ffi.ffiModel.startEventListener(ffi.sessionId, 'peer');
    await tester.pumpWidget(MaterialApp(home: Scaffold(
        body: SingleChildScrollView(child: ConnectionRouteDetails(ffi: ffi)))));
    await event({
      'name': 'connection_routes',
      'routes': '[{"kind":"lan_webrtc","state":"current"},'
          '{"kind":"relay_tcp","state":"connected"},'
          '{"kind":"direct_ipv6","state":"failed"},'
          '{"kind":"direct_udp","state":"skipped"},'
          '{"kind":"direct_tcp","state":"unknown"}]',
    });
    await tester.pump();
    expect(find.text('In use'), findsNothing);
    expect(find.text('Did not connect'), findsOneWidget);
    expect(find.text('Not attempted'), findsOneWidget);
    await event({'name': 'connection_ready', 'direct': 'true', 'stream_type': 'WebRTC'});
    await tester.pump();
    expect(find.text('Current connection: LAN direct · WebRTC'), findsOneWidget);
    expect(find.text('In use'), findsOneWidget);
    expect(find.text('Connected, not selected'), findsOneWidget);
    expect(find.text('No result yet'), findsOneWidget);
    expect(find.text('Connected, waiting for the first frame'), findsOneWidget);
    final snapshot = CachedPeerData.fromString(ffi.ffiModel.cachedPeerData.toString());
    expect(snapshot?.routes, ffi.qualityMonitorModel.routes);
    void phase(String value) => ffi.ffiModel.recovery.update({
          'round': '1', 'attempt': '0', 'phase': value, 'delay': '0', 'reason': '',
        });
    phase('image');
    ffi.ffiModel.waitForFirstImage.value = false;
    await tester.pump();
    expect(find.textContaining('waiting for'), findsOneWidget);
    phase('ready');
    await tester.pump();
    expect(find.textContaining('waiting for'), findsNothing);
    await event({'name': 'update_quality_status', 'delay': '17'});
    await tester.pump();
    expect(find.text('Recent delay: 17 ms'), findsOneWidget);
    await tester.pump(const Duration(seconds: 3));
    expect(find.textContaining('Recent delay:'), findsNothing);
    await event({'name': 'update_quality_status', 'delay': '32'});
    await event({'name': 'connection_ready', 'direct': 'false', 'stream_type': 'Relay'});
    await tester.pump();
    expect(find.text('Current connection: Relay'), findsOneWidget);
    expect(find.textContaining('LAN direct'), findsNothing);
    expect(find.textContaining('Recent delay:'), findsNothing);
    expect(find.text('Did not connect'), findsNothing);
    expect(getConnectionText(true, false, 'Relay'), isNot(contains('TCP')));
  });

  testWidgets('disconnected and failed reports replace earlier evidence',
      (tester) async {
    final ffi = _Session();
    final event = ffi.ffiModel.startEventListener(ffi.sessionId, 'peer');
    await tester.pumpWidget(MaterialApp(home: Scaffold(
        body: ConnectionRouteDetails(ffi: ffi))));
    await event({'name': 'connection_ready', 'direct': 'false', 'stream_type': 'WebRTC'});
    await tester.pump();
    expect(find.text('Current connection: Relay · WebRTC'), findsOneWidget);
    await event({
      'name': 'connection_routes',
      'routes': '[{"kind":"direct_tcp","state":"failed"}]',
    });
    await tester.pump();
    expect(find.textContaining('Relay'), findsNothing);
    expect(find.text('Did not connect'), findsOneWidget);
    await event({
      'name': 'connection_routes',
      'routes': '[{"kind":"direct_udp","state":"skipped"}]',
    });
    await tester.pump();
    expect(find.text('Did not connect'), findsNothing);
    expect(find.text('Not attempted'), findsOneWidget);
    ffi.ffiModel.clear();
    await tester.pump();
    expect(find.text('Not attempted'), findsNothing);
    expect(tester.takeException(), isNull);
  });
}
