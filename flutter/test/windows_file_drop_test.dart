import 'dart:math';

import 'package:flutter/services.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/desktop/widgets/windows_file_drop.dart';
import 'package:flutter_hbb/models/input_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

class _Canvas extends Fake implements CanvasModel {
  @override
  double x = 20, y = 10, scale = 2, scrollX = .25, scrollY = .5;
  @override
  Size size = const Size(200, 100);
  @override
  ScrollStyle scrollStyle = ScrollStyle.scrollauto;
}

class _Peer extends FfiModel {
  _Peer(super.parent);
  @override
  bool secure = true;
  @override
  bool viewOnly = false;
  @override
  Rect get rect => displaysRect()!;
}

class _Session extends Fake implements FFI {
  @override
  final sessionId = UuidValue('00000000-0000-0000-0000-000000000000');
  @override
  final _Canvas canvasModel = _Canvas();
  @override
  late final _Peer ffiModel = _Peer(WeakReference(this));
  @override
  late final inputModel = InputModel(WeakReference(this));
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  test(
      'drop points use desktop zoom, scroll and origin without mouse snapping or movement',
      () {
    final s = _Session();
    s.ffiModel.pi.displays.add(Display()
      ..x = -100
      ..y = -20
      ..width = 200
      ..height = 100);
    final input = s.inputModel;
    final origin = Offset(CanvasModel.leftToEdge, CanvasModel.topToEdge);
    Point? point(int x, int y) =>
        input.windowsFileDropPoint(origin + Offset(x.toDouble(), y.toDouble()));
    expect(point(40, 30), const Point(-90, -10));
    expect(point(19, 30), isNull); // Black bar one pixel from the image.
    s.canvasModel.scrollStyle = ScrollStyle.scrollbar;
    expect(point(40, 30), const Point(-30, 45));
    expect(input.lastMousePos, Offset.zero);
  });

  testWidgets(
      'only the native drop on an eligible hit commits the pinned offer',
      (tester) async {
    final model = _Session().ffiModel;
    model.pi
      ..platform = 'Windows'
      ..version = '1.5.5';
    model.pi.isSet.value = true;
    model.waitForFirstImage.value = false;
    final sent = <List>[];
    const channel = MethodChannel('rustdesk/remote-file-drop');
    const files = ['selected'];
    final messenger = tester.binding.defaultBinaryMessenger;
    final effects = <List>[];
    messenger.setMockMethodCallHandler(channel, (call) async {
      if (call.method == 'effect') effects.add(call.arguments as List);
      return null;
    });
    tester.view.devicePixelRatio = 2;
    final drop = WindowsFileDrop(
      enabled: () => model.acceptsWindowsFileDrop,
      mapPoint: (p) => Point(p.dx, p.dy),
      send: (id, action, x, y, paths) => sent.add([id, action, x, y, paths]),
      showError: fail,
    )..attach();
    const label = 'Transfer file: Not available';
    await tester.pumpWidget(MaterialApp(
        home: Scaffold(body: Stack(children: [
          Positioned.fill(
              child: Listener(
                  key: drop.canvasKey, behavior: HitTestBehavior.opaque)),
          const Positioned(
              left: 15,
              top: 15,
              width: 20,
              height: 20,
              child: Listener(behavior: HitTestBehavior.opaque)),
          drop.buildAdvisory(label),
        ]))));
    addTearDown(() {
      drop.dispose();
      tester.view.resetDevicePixelRatio();
      messenger.setMockMethodCallHandler(channel, null);
    });
    Future<bool> event(String action, int gesture, int id, int pixel) async {
      final reply = await messenger.handlePlatformMessage(
          channel.name,
          channel.codec.encodeMethodCall(
            MethodCall(action,
                [gesture, id, pixel, pixel, if (action == 'enter') files]),
          ),
          null);
      return channel.codec.decodeEnvelope(reply!) as bool;
    }

    expect(await event('enter', 1, 1, 10), isFalse); // Old peer.
    model.pi.platformAdditions['windows_file_drop_v1'] = true;
    model.permissions['file'] = false;
    expect(await event('enter', 2, 2, 10), isFalse);
    model.permissions.clear();
    model.secure = false;
    expect(await event('enter', 3, 3, 10), isFalse);
    model.secure = true;
    expect(await event('enter', 3, 3, 10), isTrue);
    expect(await event('over', 3, 4, 40), isFalse); // Covered by toolbar.
    expect(await event('over', 3, 5, 80), isTrue);
    drop.feedback(3, 'none', ''); // Feedback for the cancelled offer.
    await tester.pump();
    expect(find.text(label), findsNothing);
    expect(effects, isEmpty);
    drop.feedback(5, 'none', '');
    await tester.pump();
    expect(find.text(label), findsOneWidget);
    expect(find.bySemanticsLabel(label), findsOneWidget);
    // The visible advisory is not an overlay that invalidates its own canvas.
    final underLabel = tester.hitTestOnBinding(tester.getCenter(find.text(label)));
    expect(underLabel.path.map((entry) => entry.target),
        contains(drop.canvasKey.currentContext!.findRenderObject()));
    expect(await event('over', 3, 6, 86), isTrue); // OLE must still call Drop.
    // NONE describes an earlier hover, not the Explorer child at release.
    expect(await event('probe', 3, 7, 94), isTrue);
    await event('commit', 3, 7, 94);
    await tester.pump();
    expect(find.text(label), findsNothing);
    await event('commit', 3, 7, 94);
    await event('leave', 3, 7, 94);
    expect(sent, [
      [3, 'begin', 5, 5, files],
      [3, 'cancel', 0, 0, []],
      [5, 'begin', 40, 40, files],
      [5, 'over', 43, 43, []],
      [5, 'over', 47, 47, []],
      [5, 'commit', 47, 47, []]
    ]);
    expect(effects, isEmpty); // Remote feedback must not disable OLE at rest.
    sent.clear();
    expect(await event('enter', 8, 8, 80), isTrue);
    drop.feedback(8, 'none', '');
    await tester.pump();
    model.permissions['keyboard'] = false;
    drop.checkEnabled();
    await tester.pump();
    expect(find.text(label), findsNothing);
    expect(await event('probe', 8, 9, 94), isFalse);
    await event('commit', 8, 9, 94);
    expect(sent.map((e) => e[1]), ['begin', 'cancel']);
    model.permissions.clear();
    model.viewOnly = true;
    expect(await event('enter', 10, 10, 80), isFalse);
    model.viewOnly = false;
    sent.clear();
    expect(await event('enter', 11, 11, 80), isTrue);
    expect(await event('probe', 11, 12, 90), isTrue); // No network round trip.
    await event('commit', 11, 12, 90);
    expect(sent.last, [11, 'commit', 45, 45, []]);
    sent.clear();
    expect(await event('enter', 13, 13, 80), isTrue);
    drop.feedback(13, 'none', '');
    await tester.pump();
    drop.feedback(13, 'copy', '');
    await tester.pump();
    expect(find.text(label), findsNothing);
    drop.feedback(13, 'none', '');
    expect(await event('probe', 13, 14, 40), isFalse); // Toolbar at release.
    await tester.pump();
    expect(find.text(label), findsNothing);
    await event('leave', 13, 14, 40);
    expect(await event('probe', 13, 14, 80), isFalse);
    expect(sent.map((e) => e[1]), ['begin', 'cancel']);
  });
}
