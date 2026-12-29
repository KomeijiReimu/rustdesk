import 'dart:convert';
import 'dart:ui' as ui;

import 'package:flutter/services.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/mobile/android_hardware_input.dart';
import 'package:flutter_hbb/models/input_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:get/get.dart';
import 'package:uuid/uuid.dart';

class _Input extends Fake implements InputModel {
  @override
  final sessionId = const Uuid().v4obj();
  @override
  String peerPlatform = kPeerPlatformWindows;
  @override
  bool keyboardPerm = true;
  @override
  bool isViewOnly = false;
  @override
  bool androidHardwareMouseCaptured = false;
  @override
  final isPhysicalMouse = false.obs;
  @override
  Map<String, dynamic> modify(Map<String, dynamic> evt) => evt;
}

class _Frame extends Fake implements ui.Image {}

class _Images extends Fake implements ImageModel {
  @override
  final image = _Frame();
}

class _Canvas extends Fake implements CanvasModel {
  @override
  double x = 0;
  @override
  double y = 0;
  @override
  double scale = 2;
  @override
  double get devicePixelRatio => 2;
  @override
  ui.Size getSize() => const ui.Size(800, 600);
  @override
  void panX(double dx) => x += dx;
  @override
  void panY(double dy) => y += dy;
}

class _Peer extends Fake implements FfiModel {
  @override
  final pi = PeerInfo()..platform = kPeerPlatformLinux;
  @override
  ui.Rect get rect => const ui.Rect.fromLTWH(0, 0, 400, 300);
}

class _Session extends Fake implements FFI {
  @override
  final imageModel = _Images();
  @override
  final _Canvas canvasModel = _Canvas();
  @override
  final ffiModel = _Peer();
  @override
  late final cursorModel = CursorModel(WeakReference(this));
}

class _Keys extends Fake implements RustdeskImpl {
  final mouse = <Map<String, dynamic>>[];
  final feedback = <bool>[];
  @override
  void sessionAndroidHardwareMouse(
      {required UuidValue sessionId, required String msg, dynamic hint}) {
    mouse.add(jsonDecode(msg));
  }

  @override
  void sessionSetHostPointerFeedback(
      {required UuidValue sessionId, required bool enabled, dynamic hint}) {
    feedback.add(enabled);
  }

  final events = <int>[]; // HID usage, negative for release.
  final locks = <int>[];
  final withheld = <int>[];
  final resolvedSources = <int?>[];
  @override
  void sessionAndroidHardwareKey(
      {required UuidValue sessionId,
      required int usbHid,
      required int lockModes,
      required bool down,
      dynamic hint}) {
    events.add(down ? usbHid : -usbHid);
    locks.add(lockModes);
    withheld.add(0);
  }

  @override
  void sessionAndroidResolvedKey(
      {required UuidValue sessionId,
      int? physicalHid,
      required int sourceCode,
      required int targetHid,
      required int withheldModifiers,
      required int lockModes,
      required bool down,
      dynamic hint}) {
    events.add(down ? targetHid : -targetHid);
    locks.add(lockModes);
    withheld.add(withheldModifiers);
    resolvedSources.add(physicalHid);
  }
}

void main() {
  final messenger =
      TestWidgetsFlutterBinding.ensureInitialized().defaultBinaryMessenger;
  const channel = MethodChannel('org.rustdesk.rustdesk/hardware_input');
  late _Input input;
  late _Session session;
  late _Keys keys;
  late AndroidHardwareInput hardware;
  late int generation;
  var numLock = true;
  setUp(() {
    input = _Input();
    keys = _Keys();
    numLock = true;
    platformFFI.setBindingForTesting(keys);
    messenger.setMockMethodCallHandler(channel, (call) async {
      generation = call.arguments['generation'];
      return null;
    });
    session = _Session();
    hardware = AndroidHardwareInput(input, session.cursorModel, () {});
    addTearDown(() {
      hardware.dispose();
      messenger.setMockMethodCallHandler(channel, null);
    });
  });

  Future<void> send(String method, Map<String, dynamic> args) async {
    final result = await messenger.handlePlatformMessage(
        channel.name,
        channel.codec.encodeMethodCall(
            MethodCall(method, {'generation': generation, ...args})),
        null);
    channel.codec.decodeEnvelope(result!);
  }

  Future<void> key(int scan, int code,
          {bool down = true, int repeat = 0, int meta = 0, int device = 0}) =>
      send('input', {
        'type': 'key',
        'device': device,
        'scanCode': scan,
        'keyCode': code,
        'metaState': (numLock ? 1 << 21 : 0) | meta,
        'down': down,
        'repeat': repeat
      });

  test('Linux pans in absolute coordinates and releases a captured drag',
      () async {
    input.peerPlatform = kPeerPlatformLinux;
    input.isPhysicalMouse.value = true;
    session.cursorModel.moveLocal(200, 200);
    hardware.setActive(true, capturePointer: true);
    await send('input', {'type': 'move', 'dx': 40, 'dy': 40});
    await send('captureChanged', {'captured': true});
    expect(input.androidHardwareMouseCaptured, isTrue);
    expect(input.isPhysicalMouse.value, isFalse);
    expect(session.cursorModel.hostPointerFeedback.value, isFalse);
    await key(29, 113); // Ctrl
    await send('input', {'type': 'move', 'dx': 3.5, 'dy': 4});
    await send('input', {'type': 'down', 'button': 'left'});
    await send('input', {'type': 'move', 'dx': 0.5, 'dy': -8});
    await send('input', {'type': 'wheel', 'dx': 1, 'dy': -1});
    input.keyboardPerm = false;
    await send('input', {'type': 'move', 'dx': 40, 'dy': 40});
    hardware.setActive(false, capturePointer: false);
    expect(input.androidHardwareMouseCaptured, isFalse);
    expect(session.cursorModel.offset, const ui.Offset(101, 99));
    expect(keys.feedback, isEmpty);
    expect(keys.mouse, [
      {'x': '100', 'y': '101', 'ctrl': 'true'},
      {'type': 'down', 'buttons': 'left', 'ctrl': 'true'},
      {'x': '101', 'y': '99', 'ctrl': 'true'},
      {'type': 'wheel', 'x': '-1', 'y': '-1', 'ctrl': 'true'},
      {'type': 'up', 'buttons': 'left', 'ctrl': 'true'},
    ]);
  });

  test('Linux pans a zoomed desktop and clamps both letterboxed corners',
      () async {
    input.peerPlatform = kPeerPlatformLinux;
    hardware.setActive(true, capturePointer: true);
    await send('captureChanged', {'captured': true});
    final canvas = session.canvasModel..scale = 4;
    session.cursorModel.moveLocal(400, 300);
    await send('input', {'type': 'move', 'dx': 80, 'dy': 40});
    expect((canvas.x, canvas.y), (-40, -20));
    await send('input', {'type': 'move', 'dx': -80, 'dy': -40});
    expect((canvas.x, canvas.y), (0, 0));
    canvas
      ..scale = 0.5
      ..x = 300
      ..y = 225;
    session.cursorModel.moveLocal(400, 300);
    await send('input', {'type': 'move', 'dx': 240, 'dy': 190});
    await send('input', {'type': 'move', 'dx': -450, 'dy': -375});
    input.isViewOnly = true;
    await send('input', {'type': 'down', 'button': 'left'});
    expect(keys.mouse, [
      {'x': '110', 'y': '80'},
      {'x': '100', 'y': '75'},
      {'x': '399', 'y': '299'},
      {'x': '0', 'y': '0'},
    ]);
  });

  test('Windows capture keeps relative motion and host feedback', () async {
    hardware.setActive(true, capturePointer: true);
    await send('captureChanged', {'captured': true});
    expect(session.cursorModel.hostPointerFeedback.value, isTrue);
    await send('input', {'type': 'move', 'dx': 8, 'dy': -4});
    await send('captureChanged', {'captured': false});
    await send('input', {'type': 'move', 'dx': 8, 'dy': -4});
    expect(session.cursorModel.hostPointerFeedback.value, isFalse);
    expect(keys.feedback, [true, false]);
    expect(keys.mouse, [
      {'type': 'move_relative', 'x': '8', 'y': '-4'},
    ]);
  });

  test('Linux receives Meta and Alt+Tab through Map only while active', () async {
    input.peerPlatform = kPeerPlatformLinux;
    hardware.setActive(true, capturePointer: false);
    for (final scan in [125, 0]) {
      await key(scan, 117);
      await key(scan, 117, down: false);
    }
    await key(56, 57);
    await key(0, 57, device: 2);
    await key(15, 61, meta: 0x12);
    await key(15, 61, down: false);
    await send('releaseInput', {'device': 0});
    await key(0, 61, device: 2, meta: 0x12);
    await key(0, 61, device: 2, down: false);
    hardware.setActive(false, capturePointer: false);
    await key(0, 57, device: 2, down: false);
    await key(125, 117);
    hardware.setActive(true, capturePointer: false);
    input.keyboardPerm = false;
    await key(125, 117);
    input.keyboardPerm = true;
    input.isViewOnly = true;
    await key(0, 118);
    expect(keys.events, [
      0xe3, -0xe3, 0xe3, -0xe3, // Meta
      0xe2, 0x2b, -0x2b, 0x2b, -0x2b, -0xe2, // Alt+Tab twice
    ]);
    expect(keys.resolvedSources, isEmpty);
  });

  test('Linux distinguishes reported navigation from physical Shift+keypad',
      () async {
    input.peerPlatform = kPeerPlatformLinux;
    hardware.setActive(true, capturePointer: false);
    await key(36, 135); // Letter scan rewritten as F5
    await key(36, 135, down: false);
    await key(0, 21); // Left arrow without a scan
    await key(0, 21, down: false);
    await key(71, 151); // NumLock on, plain KP7
    await key(71, 151, down: false);
    await key(42, 59);
    await key(54, 60);
    await key(71, 122); // Android reports Home on the KP7 scan
    await key(102, 122, device: 2); // Dedicated Home shares the target
    await key(71, 122, repeat: 1);
    await key(71, 122, down: false);
    await send('releaseInput', {'device': 2});
    await key(79, 123); // Android reports End on the KP1 scan
    await key(79, 123, down: false);
    await key(71, 151);
    await key(71, 151, down: false);
    await key(79, 145);
    await key(79, 145, down: false);
    await send('releaseInput', {});
    numLock = false;
    await key(71, 151);
    await key(71, 151, down: false);
    expect(keys.events, [
      0x3e, -0x3e, 0x50, -0x50, 0x5f, -0x5f,
      0xe1, 0xe5, 0x4a, 0x4a, -0x4a, 0x4d, -0x4d,
      0x5f, -0x5f, 0x59, -0x59, -0xe1, -0xe5,
      0x5f, -0x5f,
    ]);
    expect(keys.resolvedSources, isEmpty);
  });

  test('Linux repeats scanless keys without repeating shared modifiers', () async {
    input.peerPlatform = kPeerPlatformLinux;
    hardware.setActive(true, capturePointer: false);
    for (final (scan, code, modifier, keyCode, usage) in const [
      (29, 113, 0xe0, 29, 0x04), // Ctrl+A
      (29, 113, 0xe0, 55, 0x36), // Ctrl+Comma
      (29, 113, 0xe0, 157, 0x57), // Ctrl+Keypad Add
      (56, 57, 0xe2, 8, 0x1e), // Alt+1
      (125, 117, 0xe3, 7, 0x27), // Meta+0
    ]) {
      await key(scan, code);
      await key(0, code, device: 2);
      await key(0, code, device: 2, repeat: 1);
      await key(scan, code, down: false);
      await key(0, keyCode, device: 2);
      await key(0, keyCode, device: 2, repeat: 1);
      await key(0, keyCode, device: 2, down: false);
      await key(0, code, device: 2, down: false);
      expect(keys.events, [modifier, usage, usage, -usage, -modifier]);
      keys.events.clear();
    }
    expect(keys.resolvedSources, isEmpty);
  });

  test('Android hardware input forwards reported actions and keypad chords',
      () async {
    hardware.setActive(true, capturePointer: false);
    void expectKeys(List<int> expected,
        [List<int>? locks, List<int>? withheld]) {
      expect(keys.events, expected);
      if (locks != null) expect(keys.locks, locks);
      expect(keys.withheld, withheld ?? List.filled(expected.length, 0));
      keys.events.clear();
      keys.locks.clear();
      keys.withheld.clear();
      keys.resolvedSources.clear();
    }

    const left = 0xe1, right = 0xe5, kp7 = 0x5f, home = 0x4a;
    await key(42, 59); // Left Shift
    await key(54, 60); // Right Shift
    expectKeys([left, right]);
    await key(71, 151, meta: 0xc1); // Keypad 7, both Shifts active
    await key(71, 151, repeat: 1, meta: 0xc1);
    expectKeys([kp7, kp7], [0, 0]);
    await key(8, 14); // Top-row 7, while keypad is still held
    await key(8, 14, down: false);
    await key(71, 151, down: false);
    await key(102, 122, meta: 0xc1); // Dedicated Shift+Home
    await key(102, 122, down: false);
    await key(54, 60, down: false);
    await key(42, 59, down: false);
    expectKeys(
        [0x24, -0x24, -kp7, home, -home, -right, -left], [4, 4, 0, 4, 4, 4, 4]);

    for (final (scan, code, hid) in const [
      (29, 113, 0xe0), (97, 114, 0xe4), // Ctrl
      (56, 57, 0xe2), (100, 58, 0xe6), // Alt / AltGr
      (125, 117, 0xe3), (126, 118, 0xe7), // Meta
    ]) {
      await key(scan, code);
      await key(42, 59);
      await key(71, 151);
      await key(71, 151, repeat: 1);
      await key(71, 151, down: false);
      await key(42, 59, down: false);
      await key(scan, code, down: false);
      expectKeys([hid, left, kp7, kp7, -kp7, -left, -hid]);
    }

    await key(71, 151); // Unshifted NumLock digit
    await key(71, 151, down: false);
    await key(54, 60);
    numLock = false;
    await key(71, 151);
    await key(71, 151, down: false);
    numLock = true;
    expectKeys([kp7, -kp7, right, kp7, -kp7]);
    await key(83, 158); // Shift+keypad decimal → Delete
    await send('releaseInput', {});
    expectKeys([0x63, -right, -0x63], [0, 4, 0], [32, 0, 0]);

    await key(42, 59);
    await key(71, 122); // Android MOVE_HOME with a physical keypad scan.
    await key(102, 122, meta: 0x41); // Independent dedicated Shift+Home.
    await key(71, 122, down: false);
    await key(102, 122, repeat: 1, meta: 0x41);
    await key(102, 122, down: false);
    await key(42, 59, down: false);
    expect(keys.resolvedSources, [kp7, kp7]);
    expectKeys([left, home, home, -home, home, -home, -left], null,
        [0, 2, 0, 0, 0, 0, 0]);

    for (final (firstUp, lastUp) in const [(1, 2), (2, 1)]) {
      await key(71, 151,
          device: 1); // Same physical KP7, different Android results.
      await key(71, 122, device: 2);
      await key(71, firstUp == 1 ? 151 : 122, device: firstUp, down: false);
      expectKeys([kp7]);
      await key(71, lastUp == 1 ? 151 : 122, device: lastUp, repeat: 1);
      await key(71, lastUp == 1 ? 151 : 122, device: lastUp, down: false);
      expectKeys([kp7, -kp7]);
      await key(71, 122, device: 2);
      await key(71, 122, device: 2, down: false);
      expectKeys([home, -home]);
    }

    for (final (scan, code, usage) in const [
      (71, 123, 0x4d), (71, 135, 0x3e), // KP7 reports End or F5
      (36, 122, home), (900, 135, 0x3e), // Letter or unmapped scan
      (71, 145, 0x59), (36, 145, 0x59), // Android reports keypad 1
    ]) {
      await key(scan, code);
      await key(scan, code, down: false);
      if (scan == 900) expect(keys.resolvedSources, [null, null]);
      expectKeys([usage, -usage]);
    }

    await key(42, 59, meta: 0x41);
    expectKeys([left]);
    for (final (code, usage) in const [(122, home), (123, 0x4d)]) {
      await key(71, code, meta: 0x41); // Keypad fallback can retain Shift.
      await key(71, code, down: false, meta: 0x41);
      expectKeys([usage, -usage], null, [2, 0]);
    }
    // Android reports Fn, Ctrl, Alt or Meta without a captured modifier down.
    for (final extra in const [0x08, 0x1000, 0x02, 0x10000]) {
      await key(71, 123, meta: 0x41 | extra);
      await key(71, 123, down: false, meta: 0x41 | extra);
      expectKeys([0x4d, -0x4d], [4, 4]); // Retain Shift on reported End.
    }
    await key(71, 145,
        meta: 0x41); // The remote interprets the reported keypad 1.
    await key(71, 145, down: false);
    await key(71, 38, meta: 0x41); // No reported keypad/action identity
    await key(71, 38, down: false);
    expectKeys([0x59, -0x59, kp7, -kp7], [0, 0, 4, 4], [2, 0, 0, 0]);

    const alt = 0xe2;
    await key(56, 57, meta: 0x53);
    await key(102, 122, meta: 0x41); // Home retained Shift, consumed Alt.
    await key(102, 122, repeat: 1, meta: 0x12); // Now only Alt is effective.
    await key(102, 122, down: false);
    expectKeys([alt, home, home, -home], null, [0, 4, 2, 0]);
    await key(900, 135, device: 2); // No authority over keyboard 0's modifiers.
    await key(900, 135, device: 2, down: false);
    await key(56, 57, down: false, meta: 0x41);
    await key(42, 59, down: false);
    expectKeys([0x3e, -0x3e, -alt, -left]);

    const ctrl = 0xe0, end = 0x4d;
    await key(42, 59,
        meta: 0x41); // Keypad 2 does not report keyboard 0's Shift.
    expectKeys([left]);
    for (final (code, usage) in const [(151, kp7), (122, home), (123, end)]) {
      await key(71, code, device: 2);
      await key(71, code, device: 2, down: false);
      final locks = code == 151 ? 0 : 4;
      expectKeys([usage, -usage], [locks, locks], [2, 0]);
    }
    await key(102, 122,
        device: 2); // Dedicated Home must retain keyboard 0's Shift.
    await key(102, 122, device: 2, down: false);
    await key(42, 59, down: false);
    expectKeys([home, -home, -left]);
    await key(29, 113, meta: 0x3000);
    await key(42, 59, meta: 0x3041);
    await key(71, 122, meta: 0x3041); // Active Ctrl: no local Ctrl+Shift+Home.
    await key(71, 122, down: false, meta: 0x3041);
    expectKeys([ctrl, left, kp7, -kp7]);
    await key(71, 123, meta: 0x41); // Consumed Ctrl: honor the reported End.
    await key(71, 123, down: false, meta: 0x41);
    await key(42, 59, down: false, meta: 0x3000);
    await key(29, 113, down: false);
    expectKeys([end, -end, -left, -ctrl], null, [1, 0, 0, 0]);

    await key(56, 57, meta: 0x12);
    await key(71, 122); // Alt selected Home on the keypad.
    await key(71, 122, down: false);
    await key(102, 122, meta: 0x12); // Actual Alt+Home keeps Alt down.
    await key(102, 122, down: false, meta: 0x12);
    expectKeys([alt, home, -home, home, -home], null, [0, 4, 0, 0, 0]);
    await key(29, 113, meta: 0x3012);
    await key(71, 122,
        meta: 0x3000); // Alt selected Home; Ctrl is still active.
    await key(71, 122, down: false, meta: 0x3000);
    await key(29, 113, down: false, meta: 0x12);
    await key(56, 57, down: false);
    expect(keys.resolvedSources, [kp7, kp7]);
    expectKeys([ctrl, home, -home, -ctrl, -alt], null, [0, 4, 0, 0, 0]);

    for (final firstLeft in [false, true]) {
      final first = firstLeft ? left : right;
      final second = firstLeft ? right : left;
      await key(firstLeft ? 42 : 54, firstLeft ? 59 : 60);
      await key(firstLeft ? 54 : 42, firstLeft ? 60 : 59);
      expectKeys([first, second]);
      for (final (code, usage, lock) in const [(151, kp7, 0), (122, home, 4)]) {
        await key(71, code, meta: 0xc1);
        await key(71, code, repeat: 1, meta: 0xc1);
        await key(71, code, down: false, meta: 0xc1);
        expectKeys([usage, usage, -usage], [lock, lock, lock]);
      }
      await key(71, 122,
          meta: firstLeft ? 0x41 : 0x81); // Android consumed the second side.
      await key(firstLeft ? 42 : 54, firstLeft ? 59 : 60, down: false);
      await key(71, 122, repeat: 1, meta: firstLeft ? 0x81 : 0x41);
      await key(71, 122, down: false);
      await send('releaseInput', {});
      expectKeys([home, -first, home, -home, -second], null,
          [0, 0, firstLeft ? 32 : 2, 0, 0]);
    }
  });
}
