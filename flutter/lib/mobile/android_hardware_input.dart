import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

import '../consts.dart';
import '../models/input_model.dart';
import '../models/model.dart';
import '../models/platform_model.dart';

enum _Modifiers { physical, reported, keypadShift }

typedef _HeldKey = ({int usage, int physical, _Modifiers modifiers});

/// Owns the physical-input stream for the current Android control page. Touch
/// events and the soft keyboard never enter this channel.
class AndroidHardwareInput {
  AndroidHardwareInput(
      this.input, this.cursor, this.requestKeyboardAuthorization) {
    _current?.setActive(false, capturePointer: false);
    _current = this;
    _channel.setMethodCallHandler(_onCall);
  }

  static const _channel = MethodChannel('org.rustdesk.rustdesk/hardware_input');
  static AndroidHardwareInput? _current;
  static int _nextGeneration = 0;

  final InputModel input;
  final CursorModel cursor;
  final VoidCallback requestKeyboardAuthorization;
  final _keys = <(int, int), _HeldKey>{};
  final _buttons = <(int, String)>{};
  final _moves = <int, Offset>{};
  final _wheels = <int, Offset>{};
  int _generation = 0;
  int _lockModes = 0;
  bool _active = false;
  bool _wantPointer = false;
  bool _captured = false;

  void setActive(bool active, {required bool capturePointer}) {
    if (_current != this) return;
    final wantPointer = active && capturePointer;
    if (_active == active && _wantPointer == wantPointer) return;
    _active = active;
    _wantPointer = wantPointer;
    final generation = _generation = ++_nextGeneration;
    _release();
    _setCaptured(false);
    unawaited(_setNativeActive(generation));
  }

  Future<void> _setNativeActive(int generation) async {
    try {
      await _channel.invokeMethod<void>('setActive', {
        'generation': generation,
        'active': _active,
        'capturePointer': _wantPointer,
      });
    } on PlatformException catch (error) {
      debugPrint('Android hardware input request failed: ${error.code}');
    }
  }

  Future<void> openKeyboardSettings() =>
      _channel.invokeMethod<void>('openKeyboardSettings');

  void dispose() {
    _release();
    if (_current != this) return;
    setActive(false, capturePointer: false);
    _current = null;
    _channel.setMethodCallHandler(null);
  }

  Future<void> _onCall(MethodCall call) async {
    final args = call.arguments;
    if (args is! Map || args['generation'] != _generation) return;
    switch (call.method) {
      case 'captureChanged':
        _setCaptured(_wantPointer && args['captured'] == true);
        break;
      case 'keyboardAuthorizationRequired':
        if (_active) requestKeyboardAuthorization();
        break;
      case 'releaseInput':
        _release(args['device'] as int?);
        break;
      case 'input':
        if (_active && input.keyboardPerm && !input.isViewOnly) {
          _onInput(args);
        }
        break;
    }
  }

  void _setCaptured(bool captured) {
    if (captured == _captured) return;
    _captured = captured;
    if (!captured) {
      _releaseButtons();
    }
    input.androidHardwareMouseCaptured = captured;
    if (captured
        ? input.peerPlatform == kPeerPlatformWindows
        : cursor.hostPointerFeedback.value) {
      cursor.setHostPointerFeedback(captured);
      bind.sessionSetHostPointerFeedback(
          sessionId: input.sessionId, enabled: captured);
    } else if (captured) {
      // A hover before capture can disable the local touch recognizers.
      input.isPhysicalMouse.value = false;
    }
  }

  void _onInput(Map args) {
    final device = args['device'] as int? ?? 0;
    final type = args['type'];
    if (type == 'key') {
      final scan = args['scanCode'] as int;
      final keyCode = args['keyCode'] as int;
      final meta = args['metaState'] as int;
      final id = (device, scan != 0 ? scan : -keyCode);
      // Android uses bits 20–22 for Caps/Num/Scroll; RustDesk uses 1–3.
      _lockModes = ((meta >> 20) & 7) << 1;
      if (args['down'] == true) {
        final held = _keys[id];
        if (held != null) {
          if (input.peerPlatform == kPeerPlatformLinux &&
              held.usage >= 0xe0 &&
              held.usage <= 0xe7) return;
          if ((args['repeat'] as int? ?? 0) > 0) _sendDown(held, id, meta);
          return;
        }
        // Keep Flutter's Android scan-code mapping for events intercepted before its engine.
        // ignore: deprecated_member_use
        final hid = RawKeyEventDataAndroid(scanCode: scan, keyCode: keyCode)
            .physicalKey
            .usbHidUsage;
        final physical = hid >> 16 == 7 ? hid & 0xffff : null;
        final action = _reportedAction(keyCode);
        final keypad = switch (keyCode) {
          144 => 0x62, // Keypad 0
          >= 145 && <= 153 => 0x59 + keyCode - 145, // Keypad 1–9
          158 => 0x63, // Keypad decimal
          _ => null,
        };
        if (input.peerPlatform == kPeerPlatformLinux) {
          final target = action ??
              (scan == 0 ? null : physical) ??
              keypad ??
              _linuxFallbackHid(keyCode);
          if (target == null) return;
          // Map owns one press per target HID. Keep that identity for repeats
          // and releases, even when different keyboards report the same action.
          final key = (
            usage: target,
            physical: 0x70000 | target,
            modifiers: _Modifiers.physical
          );
          final first = !_keys.containsValue(key);
          _keys[id] = key;
          if (first) _sendDown(key, id, meta);
          return;
        }
        final usage = action ?? keypad ?? physical;
        if (usage == null) return;
        final useMeta =
            action != null || (keypad != null && keypad != physical);
        // Some Android layouts already report the keypad navigation result but
        // leave Shift set. Use that result, not the legend for the scan code.
        final keypadAction = physical != null &&
            physical >= 0x59 &&
            physical <= 0x63 &&
            action != null &&
            action >= 0x49 &&
            action <= 0x52;
        final invert = (keypad != null || keypadAction) &&
            (_lockModes & (1 << 2)) != 0 &&
            (_hasKey(0xe1) || _hasKey(0xe5)) &&
            (meta & 0x08) == 0 && // Android META_FUNCTION_ON
            !_shortcutModifiers
                .any((m) => _hasKey(m) || _reportedModifier(meta, m));
        // Preserve physical keypad shortcuts unless Android consumed a modifier
        // from this keyboard to produce the reported action.
        final mixedKeypad = keypadAction &&
                _shortcutModifiers.any(_hasKey) &&
                !_keys.entries.any((entry) =>
                    entry.key.$1 == device &&
                    entry.value.usage >= 0xe0 &&
                    entry.value.usage <= 0xe7 &&
                    !_reportedModifier(meta, entry.value.usage))
            ? physical
            : null;
        final key = (
          usage: mixedKeypad ?? usage,
          physical: hid,
          modifiers: invert
              ? _Modifiers.keypadShift
              : useMeta
                  ? _Modifiers.reported
                  : _Modifiers.physical
        );
        // Rust owns one press per physical HID, even across keyboards with
        // different layouts. Its target stays fixed until the last release.
        final owner = _keys.entries
            .where((e) =>
                e.value == key ||
                (physical != null &&
                    e.key.$1 != device &&
                    e.value.physical == hid))
            .firstOrNull;
        _keys[id] = owner?.value ?? key;
        if (owner == null) _sendDown(key, id, meta);
      } else {
        final key = _keys.remove(id);
        if (key != null) _sendUp(key, id.$2);
      }
      return;
    }
    if (!_captured) return;
    final linux = input.peerPlatform == kPeerPlatformLinux;
    if (linux && type != 'up' && cursor.isPeerControlProtected) return;
    if (type == 'move' || type == 'wheel') {
      final dx = (args['dx'] as num).toDouble();
      final dy = (args['dy'] as num).toDouble();
      if (!dx.isFinite || !dy.isFinite) return;
      if (linux && type == 'move') {
        // Pan in logical pixels; keep absolute moves on the same synchronous
        // channel as clicks so a button cannot overtake the preceding move.
        cursor.updatePan(
            Offset(dx, dy) / cursor.devicePixelRatio, Offset.zero, false,
            sendAbsolute: (x, y) {
          _sendMouse({'x': '${x.toInt()}', 'y': '${y.toInt()}'});
        });
        return;
      }
      final store = type == 'move' ? _moves : _wheels;
      final offset = (store[device] ?? Offset.zero) + Offset(dx, dy);
      var x = offset.dx.truncate();
      var y = offset.dy.truncate();
      store[device] = offset - Offset(x.toDouble(), y.toDouble());
      if (type == 'wheel') {
        if (x != 0 || y != 0) {
          // Android's positive HSCROLL is right. RustDesk inverts x on receipt.
          _sendMouse({'type': 'wheel', 'x': '${-x}', 'y': '$y'});
        }
        return;
      }
      while (x != 0 || y != 0) {
        final mx =
            x.clamp(-kMaxRelativeMouseDelta, kMaxRelativeMouseDelta).toInt();
        final my =
            y.clamp(-kMaxRelativeMouseDelta, kMaxRelativeMouseDelta).toInt();
        _sendMouse({'type': 'move_relative', 'x': '$mx', 'y': '$my'});
        x -= mx;
        y -= my;
      }
    } else if (type == 'down' || type == 'up') {
      final button = args['button'] as String;
      final id = (device, button);
      if (type == 'down') {
        final alreadyHeld = _buttons.any((other) => other.$2 == button);
        if (_buttons.add(id) && !alreadyHeld) {
          _sendMouse({'type': 'down', 'buttons': button});
        }
      } else if (_buttons.remove(id) && !_buttons.any((b) => b.$2 == button)) {
        _sendMouse({'type': 'up', 'buttons': button});
      }
    }
  }

  static const _shortcutModifiers = {0xe0, 0xe4, 0xe2, 0xe6, 0xe3, 0xe7};

  // Some keyboards omit the scan code. Recover key positions, not text;
  // the Linux keyboard layout still determines the resulting characters.
  static int? _linuxFallbackHid(int code) => switch (code) {
        7 => 0x27, // 0
        >= 8 && <= 16 => 0x1e + code - 8, // 1–9
        >= 29 && <= 54 => 0x04 + code - 29, // A–Z
        55 => 0x36, // Comma
        56 => 0x37, // Period
        57 => 0xe2,
        58 => 0xe6, // Alt
        59 => 0xe1,
        60 => 0xe5, // Shift
        61 => 0x2b, // Tab
        62 => 0x2c, // Space
        66 => 0x28, // Enter
        68 => 0x35, // Grave
        >= 69 && <= 73 => 0x2d + code - 69, // Minus through backslash
        74 => 0x33, // Semicolon
        75 => 0x34, // Quote
        76 => 0x38, // Slash
        111 => 0x29, // Escape
        113 => 0xe0,
        114 => 0xe4, // Ctrl
        115 => 0x39, // Caps Lock
        116 => 0x47, // Scroll Lock
        117 => 0xe3,
        118 => 0xe7, // Meta
        143 => 0x53, // Num Lock
        >= 154 && <= 157 => 0x54 + code - 154, // Keypad / * - +
        160 => 0x58, // Keypad Enter
        _ => null,
      };

  // Only Android keyCode results independent of the host's text layout.
  static int? _reportedAction(int code) => switch (code) {
        19 => 0x52,
        20 => 0x51,
        21 => 0x50,
        22 => 0x4f, // D-pad arrows
        67 => 0x2a,
        112 => 0x4c,
        124 => 0x49, // Backspace, Delete, Insert
        92 => 0x4b,
        93 => 0x4e, // Page Up, Page Down
        122 => 0x4a,
        123 => 0x4d, // Home, End
        >= 131 && <= 142 => 0x3a + code - 131, // F1–F12
        >= 326 && <= 337 => 0x68 + code - 326, // F13–F24
        _ => null,
      };

  bool _hasKey(int usage) => _keys.values.any((key) => key.usage == usage);

  bool _heldElsewhere(int usage, int device) => _keys.entries
      .any((entry) => entry.key.$1 != device && entry.value.usage == usage);

  static bool _reportedModifier(int meta, int usage) {
    final (any, left, right) = const [
      (0x1000, 0x2000, 0x4000), // Ctrl
      (0x01, 0x40, 0x80), // Shift
      (0x02, 0x10, 0x20), // Alt
      (0x10000, 0x20000, 0x40000), // Meta
    ][usage & 3];
    // A generic modifier bit with no side specified retains either held side.
    return meta & (left | right) == 0
        ? meta & any != 0
        : meta & (usage < 0xe4 ? left : right) != 0;
  }

  void _sendDown(_HeldKey key, (int, int) id, int meta) {
    var withheld = 0;
    if (key.modifiers == _Modifiers.keypadShift) {
      final left = _hasKey(0xe1), right = _hasKey(0xe5);
      // On Windows, breaking either of two held sides can clear generic Shift.
      if (left != right) withheld = 1 << (left ? 1 : 5);
    } else if (key.modifiers == _Modifiers.reported) {
      for (var usage = 0xe0; usage <= 0xe7; usage++) {
        if (_hasKey(usage) &&
            !_reportedModifier(meta, usage) &&
            !_heldElsewhere(usage, id.$1)) {
          withheld |= 1 << (usage - 0xe0);
        }
      }
    }
    _sendKey(key, id.$2, true, withheld);
  }

  void _sendUp(_HeldKey key, int sourceCode) {
    if (!_keys.containsValue(key)) _sendKey(key, sourceCode, false, 0);
  }

  void _sendKey(_HeldKey key, int sourceCode, bool down, int withheld) {
    final locks = key.modifiers == _Modifiers.keypadShift &&
            key.usage >= 0x59 &&
            key.usage <= 0x63
        ? _lockModes & ~(1 << 2)
        : _lockModes;
    final physical = key.physical >> 16 == 7 ? key.physical & 0xffff : null;
    if (physical != key.usage ||
        withheld != 0 ||
        locks != _lockModes ||
        (!down && _hasKey(key.usage))) {
      bind.sessionAndroidResolvedKey(
          sessionId: input.sessionId,
          physicalHid: physical,
          sourceCode: sourceCode,
          targetHid: key.usage,
          withheldModifiers: withheld,
          lockModes: locks,
          down: down);
    } else {
      bind.sessionAndroidHardwareKey(
          sessionId: input.sessionId,
          usbHid: key.usage,
          lockModes: locks,
          down: down);
    }
  }

  void _sendMouse(Map<String, dynamic> event) {
    // Key and mouse packets are queued in event order. The Windows button-down
    // path uses this snapshot to reconcile modifiers before injecting the click.
    if (_hasKey(0xe0) || _hasKey(0xe4)) {
      event['ctrl'] = 'true';
    }
    if (_hasKey(0xe1) || _hasKey(0xe5)) {
      event['shift'] = 'true';
    }
    if (_hasKey(0xe2) || _hasKey(0xe6)) {
      event['alt'] = 'true';
    }
    if (_hasKey(0xe3) || _hasKey(0xe7)) {
      event['command'] = 'true';
    }
    bind.sessionAndroidHardwareMouse(
        sessionId: input.sessionId, msg: jsonEncode(input.modify(event)));
  }

  void _releaseButtons([int? device]) {
    final held =
        _buttons.where((b) => device == null || b.$1 == device).toList();
    _buttons.removeAll(held);
    for (final button in held.map((b) => b.$2).toSet()) {
      if (!_buttons.any((b) => b.$2 == button)) {
        _sendMouse({'type': 'up', 'buttons': button});
      }
    }
    if (device == null) {
      _moves.clear();
      _wheels.clear();
    } else {
      _moves.remove(device);
      _wheels.remove(device);
    }
  }

  void _release([int? device]) {
    _releaseButtons(device);
    final held = _keys.entries
        .where((e) => device == null || e.key.$1 == device)
        .toList();
    for (final entry in held) {
      _keys.remove(entry.key);
      _sendUp(entry.value, entry.key.$2);
    }
  }
}
