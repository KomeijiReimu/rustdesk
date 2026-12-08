import 'package:flutter/services.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/mobile/android_hardware_input.dart';
import 'package:flutter_hbb/models/input_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

class _Input extends Fake implements InputModel {
  @override
  final sessionId = const Uuid().v4obj();
  @override
  bool get keyboardPerm => true;
  @override
  bool get isViewOnly => false;
}

class _Cursor extends Fake implements CursorModel {}

class _Keys extends Fake implements RustdeskImpl {
  final events = <int>[]; // HID usage, negative for release.
  @override
  void sessionAndroidHardwareKey(
      {required UuidValue sessionId,
      required int usbHid,
      required int lockModes,
      required bool down,
      dynamic hint}) {
    events.add(down ? usbHid : -usbHid);
  }
}

void main() {
  final messenger =
      TestWidgetsFlutterBinding.ensureInitialized().defaultBinaryMessenger;
  const channel = MethodChannel('org.rustdesk.rustdesk/hardware_input');
  test('Android hardware input forwards reported actions and keypad chords',
      () async {
    final input = _Input(), keys = _Keys();
    platformFFI.setBindingForTesting(keys);
    late int generation;
    messenger.setMockMethodCallHandler(channel, (call) async {
      generation = call.arguments['generation'];
      return null;
    });
    final hardware = AndroidHardwareInput(input, _Cursor(), () {});
    hardware.setActive(true, capturePointer: false);
    addTearDown(() {
      hardware.dispose();
      messenger.setMockMethodCallHandler(channel, null);
    });
    var numLock = true;
    void expectKeys(List<int> expected) {
      expect(keys.events, expected);
      keys.events.clear();
    }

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
    const left = 0xe1, right = 0xe5, kp7 = 0x5f, home = 0x4a;
    await key(42, 59); // Left Shift
    await key(54, 60); // Right Shift
    expectKeys([left, right]);
    await key(71, 151, meta: 0xc1); // Keypad 7, both Shifts active
    await key(71, 151, repeat: 1, meta: 0xc1);
    const inverted = [-left, -right, home, left, right];
    expectKeys([...inverted, ...inverted]);
    await key(8, 14); // Top-row 7, while keypad is still held
    await key(8, 14, down: false);
    await key(71, 151, down: false);
    await key(102, 122, meta: 0xc1); // Dedicated Shift+Home
    await key(102, 122, down: false);
    await key(54, 60, down: false);
    await key(42, 59, down: false);
    expectKeys([0x24, -0x24, -home, home, -home, -right, -left]);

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
    expectKeys([-right, 0x4c, right, -right, -0x4c]);

    await key(42, 59);
    await key(71, 122); // Android MOVE_HOME with a physical keypad scan.
    await key(102, 122, meta: 0x41); // Independent dedicated Shift+Home.
    await key(71, 122, down: false);
    await key(102, 122, repeat: 1, meta: 0x41);
    await key(102, 122, down: false);
    await key(42, 59, down: false);
    expectKeys([left, -left, home, left, home, home, -home, -left]);

    for (final (scan, code, usage) in const [
      (71, 123, 0x4d), (71, 135, 0x3e), // KP7 reports End or F5
      (36, 122, home), (900, 135, 0x3e), // Letter or unmapped scan
      (71, 145, 0x59), (36, 145, 0x59), // Android reports keypad 1
    ]) {
      await key(scan, code);
      await key(scan, code, down: false);
      expectKeys([usage, -usage]);
    }

    await key(42, 59, meta: 0x41);
    expectKeys([left]);
    for (final (code, usage) in const [(122, home), (123, 0x4d)]) {
      await key(71, code, meta: 0x41); // Keypad fallback can retain Shift.
      await key(71, code, down: false, meta: 0x41);
      expectKeys([-left, usage, left, -usage]);
    }
    await key(71, 145, meta: 0x41); // Shift + reported keypad 1 → End, not Home
    await key(71, 145, down: false);
    await key(71, 38, meta: 0x41); // No reported keypad/action identity
    await key(71, 38, down: false);
    expectKeys([-left, 0x4d, left, -0x4d, kp7, -kp7]);

    const alt = 0xe2;
    await key(56, 57, meta: 0x53);
    await key(102, 122, meta: 0x41); // Home retained Shift, consumed Alt.
    await key(102, 122, repeat: 1, meta: 0x12); // Now only Alt is effective.
    await key(102, 122, down: false);
    expectKeys([alt, -alt, home, alt, -left, home, left, -home]);
    await key(900, 135, device: 2); // No authority over keyboard 0's modifiers.
    await key(900, 135, device: 2, down: false);
    await key(56, 57, down: false, meta: 0x41);
    await key(42, 59, down: false);
    expectKeys([0x3e, -0x3e, -alt, -left]);
  });
}
