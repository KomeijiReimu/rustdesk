import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

import '../consts.dart';
import '../models/input_model.dart';
import '../models/model.dart';
import '../models/platform_model.dart';

typedef _HeldKey = ({int usage, bool keypadNavigation});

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
    cursor.setHostPointerFeedback(captured);
    bind.sessionSetHostPointerFeedback(
        sessionId: input.sessionId, enabled: captured);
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
          if ((args['repeat'] as int? ?? 0) > 0) _sendDown(held);
          return;
        }
        // Keep Flutter's Android scan-code mapping for events intercepted before its engine.
        // ignore: deprecated_member_use
        final hid = RawKeyEventDataAndroid(scanCode: scan, keyCode: keyCode)
            .physicalKey
            .usbHidUsage;
        if (hid >> 16 != 7) return; // Only keyboard-page usages map to Windows.
        final usage = hid & 0xffff;
        // Keep shortcut chords physical: Ctrl+keypad 7 is not Ctrl+Home.
        final navigation = (_lockModes & (1 << 2)) != 0 &&
                (_hasKey(0xe1) || _hasKey(0xe5)) &&
                !_shortcutModifiers.any(_hasKey)
            ? _keypadNavigation[usage]
            : null;
        final key =
            (usage: navigation ?? usage, keypadNavigation: navigation != null);
        final alreadyHeld = _keys.containsValue(key);
        _keys[id] = key;
        if (!alreadyHeld) _sendDown(key);
      } else {
        final key = _keys.remove(id);
        if (key != null && !_hasKey(key.usage)) {
          _sendKey(key.usage, false);
        }
      }
      return;
    }
    if (!_captured) return;
    if (type == 'move' || type == 'wheel') {
      final dx = (args['dx'] as num).toDouble();
      final dy = (args['dy'] as num).toDouble();
      if (!dx.isFinite || !dy.isFinite) return;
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
  static const _keypadNavigation = {
    0x59: 0x4d, // 1 → End
    0x5a: 0x51, // 2 → Down
    0x5b: 0x4e, // 3 → Page Down
    0x5c: 0x50, // 4 → Left
    0x5e: 0x4f, // 6 → Right
    0x5f: 0x4a, // 7 → Home
    0x60: 0x52, // 8 → Up
    0x61: 0x4b, // 9 → Page Up
    0x62: 0x49, // 0 → Insert
    0x63: 0x4c, // Decimal → Delete
  };

  bool _hasKey(int usage) => _keys.values.any((key) => key.usage == usage);

  void _sendDown(_HeldKey key) {
    if (!key.keypadNavigation) {
      _sendKey(key.usage, true);
      return;
    }
    // Windows consumes Shift for keypad inversion. Restore each held side
    // immediately so unrelated input between this down and its up keeps Shift.
    final shifts = [if (_hasKey(0xe1)) 0xe1, if (_hasKey(0xe5)) 0xe5];
    for (final shift in shifts) {
      _sendKey(shift, false);
    }
    _sendKey(key.usage, true);
    for (final shift in shifts) {
      _sendKey(shift, true);
    }
  }

  void _sendKey(int usage, bool down) => bind.sessionAndroidHardwareKey(
      sessionId: input.sessionId,
      usbHid: usage,
      lockModes: _lockModes,
      down: down);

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
    }
    for (final usage in held.map((e) => e.value.usage).toSet()) {
      if (!_hasKey(usage)) _sendKey(usage, false);
    }
  }
}
