import 'dart:math';

import 'package:flutter/gestures.dart';
import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';

/// Each engine has one HWND/channel, but can retain multiple remote tabs.
/// Pin the local gesture to the tab selected at DragEnter, including when it
/// enters through the tab bar. Never look up a different peer at Drop.
class WindowsFileDrop {
  static const _channel = MethodChannel('rustdesk/remote-file-drop');
  static final _surfaces = <WindowsFileDrop>[];
  static WindowsFileDrop? _owner;

  final canvasKey = GlobalKey();
  final bool Function() enabled;
  final Point? Function(Offset) mapPoint;
  final void Function(int, String, int, int, List<String>) send;
  final void Function(String) showError;

  int _gesture = 0, _pointId = 0, _offer = 0;
  bool _hoverCopy = false;
  List<String> _paths = const [];
  final _committed = <int>{};

  WindowsFileDrop(
      {required this.enabled,
      required this.mapPoint,
      required this.send,
      required this.showError});

  void attach() {
    if (_surfaces.isEmpty) {
      _channel.setMethodCallHandler(_handle);
      _channel.invokeMethod<void>('attach');
    }
    _surfaces.add(this);
  }

  void dispose() {
    if (_owner == this) _effect(false);
    _end();
    _surfaces.remove(this);
    if (_surfaces.isEmpty) {
      _channel.setMethodCallHandler(null);
      _channel.invokeMethod<void>('detach');
    }
  }

  void checkEnabled() {
    if (_owner == this && !enabled()) {
      _effect(false);
      _end();
    }
  }

  void feedback(int offer, String state, String error) {
    if (state == 'end' && _committed.remove(offer)) {
      if (error.isNotEmpty) showError(error);
      return;
    }
    if (offer != _offer || _owner != this) return;
    if (state == 'end') {
      _effect(false);
      _offer = 0; // Already terminated by Rust.
      _end();
      if (error.isNotEmpty) showError(error);
    } else if (state == 'copy' || state == 'none') {
      _hoverCopy = state == 'copy';
      _effect(_hoverCopy && enabled());
    }
  }

  void _effect(bool copy) {
    _channel.invokeMethod<void>('effect', [_gesture, _pointId, copy]);
  }

  void _cancelOffer() {
    if (_offer != 0) send(_offer, 'cancel', 0, 0, const []);
    _offer = 0;
    _hoverCopy = false;
  }

  void _end() {
    _cancelOffer();
    _paths = const [];
    _gesture = _pointId = 0;
    if (_owner == this) _owner = null;
  }

  Point? _hit(int x, int y) {
    final context = canvasKey.currentContext;
    if (context == null) return null;
    final view = View.of(context);
    final logical = Offset(x.toDouble(), y.toDouble()) / view.devicePixelRatio;
    final hit = HitTestResult();
    WidgetsBinding.instance.hitTestInView(hit, logical, view.viewId);
    final canvas = context.findRenderObject();
    if (!hit.path.any((entry) => entry.target == canvas)) return null;
    return mapPoint(logical);
  }

  static Future<bool> _handle(MethodCall call) async {
    final a = call.arguments as List;
    final gesture = a[0] as int, pointId = a[1] as int;
    if (call.method == 'enter') {
      _owner?._end();
      for (final surface in _surfaces) {
        if (surface.enabled()) {
          _owner = surface;
          surface._gesture = gesture;
          surface._paths = (a[4] as List).cast<String>();
          break;
        }
      }
    }
    final owner = _owner;
    if (owner == null || owner._gesture != gesture) return false;
    if (call.method == 'leave' || !owner.enabled()) {
      owner._end();
      return false;
    }
    final point = owner._hit(a[2], a[3]);
    if (call.method == 'commit') {
      if (point != null && owner._offer != 0 && owner._pointId == pointId) {
        owner.send(
            owner._offer, 'commit', point.x.toInt(), point.y.toInt(), const []);
        owner._committed.add(owner._offer);
        owner._offer = 0; // DragLeave/dispose must not revoke committed reads.
      }
      owner._end();
      return false;
    }
    if (!const ['enter', 'over', 'probe'].contains(call.method)) return false;
    if (pointId <= owner._pointId) return false;
    owner._pointId = pointId;
    if (point == null) {
      owner._cancelOffer();
      return false;
    }
    if (owner._offer == 0) {
      owner._offer = pointId;
      owner._hoverCopy = true;
      owner.send(
          pointId, 'begin', point.x.toInt(), point.y.toInt(), owner._paths);
    } else {
      owner.send(
          owner._offer, 'over', point.x.toInt(), point.y.toInt(), const []);
    }
    // Feedback has no coordinates. Only the host's OLE Drop can decide which
    // Explorer child accepts the release; the final probe checks local eligibility.
    return call.method == 'probe' || owner._hoverCopy;
  }
}
