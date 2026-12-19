import 'dart:async';
import 'dart:convert';

import 'package:flutter/gestures.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_hbb/common.dart' show SessionID;
import 'package:flutter_hbb/common/widgets/gestures.dart';
import 'package:flutter_hbb/common/widgets/remote_input.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/connection_recovery.dart';
import 'package:flutter_hbb/models/input_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:get/get.dart';
import 'package:uuid/uuid.dart';

class _Input extends Fake implements InputModel {
  final moves = <Offset>[];
  Completer<void>? pendingMove;
  @override
  final SessionID sessionId = const Uuid().v4obj();
  @override
  bool keyboardPerm = true;
  @override
  bool get isViewOnly => false;
  @override
  bool get isViewCamera => false;
  @override
  final relativeMouseMode = false.obs;
  @override
  Map<String, dynamic> modify(Map<String, dynamic> evt) =>
      {...evt, 'ctrl': 'true'};
  @override
  Future<void> moveMouse(double x, double y) async {
    moves.add(Offset(x, y));
    final pending = pendingMove;
    pendingMove = null;
    await pending?.future;
  }
}

class _Buttons extends Fake implements RustdeskImpl {
  final events = <(SessionID, String)>[];
  @override
  void sessionAndroidHardwareMouse(
      {required SessionID sessionId, required String msg, dynamic hint}) {
    final event = json.decode(msg);
    expectSync(event['buttons'], MouseButtons.left.value);
    expectSync(event['ctrl'], 'true');
    events.add((sessionId, event['type'] as String));
  }
}

class _Canvas extends Fake implements CanvasModel {
  @override
  double get x => -40;
  @override
  double get y => -20;
  @override
  double get scale => 2;
  @override
  double getAdjustY() => 8;
  @override
  Size getSize() => const Size(800, 600);
  @override
  void resetOffset() {}
}

class _Peer extends Fake implements FfiModel {
  @override
  final recovery = ConnectionRecovery();
  @override
  bool get touchMode => true;
  @override
  bool get isPeerWindows => true;
  @override
  bool get isPeerAndroid => false;
  @override
  Rect get rect => const Rect.fromLTWH(50, 20, 1280, 720);
}

class _Session extends Fake implements FFI {
  @override
  late final cursorModel = CursorModel(WeakReference(this));
  @override
  final _Input inputModel = _Input();
  @override
  final canvasModel = _Canvas();
  @override
  final ffiModel = _Peer();
}

Future<CustomTouchGestureRecognizer> _mountDrag(
    WidgetTester tester, _Session session) async {
  await tester.pumpWidget(RawTouchGestureDetectorRegion(
      ffi: session, child: const SizedBox.expand()));
  final raw =
      tester.widget<RawGestureDetector>(find.byType(RawGestureDetector));
  final factory = raw.gestures[CustomTouchGestureRecognizer]!
      as GestureRecognizerFactory<CustomTouchGestureRecognizer>;
  final drag = factory.constructor();
  factory.initializer(drag);
  addTearDown(drag.dispose);
  return drag;
}

final _start = DragStartDetails(
    globalPosition: const Offset(200, 200), kind: PointerDeviceKind.touch);

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  for (final stop in ['end', 'cancel', 'dispose', 'blocked']) {
    testWidgets('direct button pair: $stop', (tester) async {
      final buttons = _Buttons();
      platformFFI.setBindingForTesting(buttons);
      final session = _Session();
      final drag = await _mountDrag(tester, session);
      session.cursorModel.blockEvents = stop == 'blocked';
      drag.onOneFingerPanStart!(_start);
      await tester.pump();
      final id = session.inputModel.sessionId;
      expect(buttons.events, stop == 'blocked' ? [] : [(id, 'down')]);
      session.inputModel.keyboardPerm = false;
      if (stop == 'end' || stop == 'blocked')
        drag.onOneFingerPanEnd!(DragEndDetails());
      if (stop == 'cancel') drag.onOneFingerPanCancel!();
      if (stop != 'dispose') {
        expect(buttons.events,
            stop == 'blocked' ? [] : [(id, 'down'), (id, 'up')]);
      }
      await tester.pumpWidget(const SizedBox());
      expect(
          buttons.events, stop == 'blocked' ? [] : [(id, 'down'), (id, 'up')]);
    });
  }

  testWidgets(
      'a delayed old start cannot press or release a replacement contact',
      (tester) async {
    final buttons = _Buttons();
    platformFFI.setBindingForTesting(buttons);
    final session = _Session();
    final drag = await _mountDrag(tester, session);
    final first = session.inputModel.pendingMove = Completer<void>();
    drag.onOneFingerPanStart!(_start);
    drag.onOneFingerPanEnd!(DragEndDetails());
    final second = session.inputModel.pendingMove = Completer<void>();
    drag.onOneFingerPanStart!(_start);
    first.complete();
    await tester.pump();
    expect(buttons.events, isEmpty);
    await tester.pumpWidget(const SizedBox());
    final replacement = _Session();
    final next = await _mountDrag(tester, replacement);
    next.onOneFingerPanStart!(_start);
    second.complete();
    await tester.pump();
    next.onOneFingerPanEnd!(DragEndDetails());
    final id = replacement.inputModel.sessionId;
    expect(buttons.events, [(id, 'down'), (id, 'up')]);
  });
  testWidgets('a held touch cannot finish on a replacement connection',
      (tester) async {
    final buttons = _Buttons();
    platformFFI.setBindingForTesting(buttons);
    final session = _Session();
    final drag = await _mountDrag(tester, session);
    final id = session.inputModel.sessionId;
    drag.onOneFingerPanStart!(_start);
    await tester.pump();
    expect(buttons.events, [(id, 'down')]);
    final moves = session.inputModel.moves.length;
    for (final phase in ['connecting', 'image', 'ready']) {
      session.ffiModel.recovery.update({
        'round': '2', 'phase': phase, 'attempt': '1',
        'reason': '', 'delay': '0', 'relay': '0',
      });
    }
    drag.onOneFingerPanUpdate!(DragUpdateDetails(
        globalPosition: const Offset(240, 200), delta: const Offset(40, 0)));
    drag.onOneFingerPanEnd!(DragEndDetails());
    await tester.pump();
    expect(session.inputModel.moves, hasLength(moves));
    expect(buttons.events, [(id, 'down')]);
  });

  for (final hostFeedback in [false, true]) {
    test('drag and paint follow the finger with host feedback $hostFeedback',
        () async {
      final session = _Session();
      final cursor = CursorModel(WeakReference(session));
      cursor.setHostPointerFeedback(hostFeedback);
      final feedback = {
        'x': '100',
        'y': '100',
        if (hostFeedback) 'visible': 'true',
      };
      cursor.updateDisplayOrigin(50, 20, updateCursorPos: false);
      cursor.moveLocal(60, 148, adjust: 8);
      cursor.androidDirectTouchDrag = true;
      final painted = <Offset>[];
      for (var i = 1; i <= 10; i++) {
        await cursor.updateDirectTouchDrag(Offset(60.0 + i * 48, 148));
        if (i <= 7) {
          await cursor.updateCursorPosition(feedback, 'peer');
        }
        painted.add(Offset(cursor.x, cursor.y));
      }
      expect(session.inputModel.moves.last, const Offset(340, 100));
      for (var i = 0; i < painted.length; i++) {
        expect(painted[i], Offset(50.0 + (i + 1) * 24, 80));
      }
      // A finger that leaves the viewport clamps at the edge and tracks again on re-entry.
      await cursor.updateDirectTouchDrag(const Offset(850, 148));
      expect(session.inputModel.moves.last, const Offset(470, 100));
      await cursor.updateDirectTouchDrag(const Offset(790, 148));
      expect(session.inputModel.moves.last, const Offset(465, 100));
      cursor.androidDirectTouchDrag = false;
      expect(cursor.hostPointerVisible, hostFeedback);
      await cursor.updateCursorPosition(feedback, 'peer');
      expect(cursor.offset, const Offset(100, 100));
    });
  }

  testWidgets('two separate touchscreen drags each get a start and an end',
      (tester) async {
    final events = <String>[];
    await tester.pumpWidget(RawGestureDetector(
      behavior: HitTestBehavior.opaque,
      gestures: {
        CustomTouchGestureRecognizer:
            GestureRecognizerFactoryWithHandlers<CustomTouchGestureRecognizer>(
                () => CustomTouchGestureRecognizer(), (r) {
          r.isDirectTouch = () => true;
          r.onOneFingerPanStart = (_) => events.add('start');
          r.onOneFingerPanEnd = (_) => events.add('end');
        }),
      },
    ));
    for (var i = 0; i < 2; i++) {
      final finger = await tester.startGesture(const Offset(100, 100));
      await finger.moveBy(const Offset(40, 0));
      await finger.moveBy(const Offset(40, 0));
      await finger.up();
      await tester.pump(const Duration(milliseconds: 50));
    }
    await tester.pump(const Duration(milliseconds: 200));
    expect(events, ['start', 'end', 'start', 'end']);
  });
}
