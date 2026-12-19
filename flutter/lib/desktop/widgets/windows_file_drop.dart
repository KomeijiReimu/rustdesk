import 'dart:math';

import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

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
  final bool Function()? sessionDropEnabled;
  final bool Function()? canvasDropAllowed;
  final void Function(int x, int y, List<String> paths)? sendSessionDrop;

  int _gesture = 0, _pointId = 0, _offer = 0;
  bool _sessionOnly = false;
  final _remoteRejected = ValueNotifier(false);
  List<String> _paths = const [];
  final _committed = <int>{};

  WindowsFileDrop(
      {required this.enabled,
      required this.mapPoint,
      required this.send,
      required this.showError,
      this.sessionDropEnabled,
      this.canvasDropAllowed,
      this.sendSessionDrop})
      : assert(sessionDropEnabled == null || sendSessionDrop != null);

  bool get _stillEnabled =>
      _sessionOnly ? sessionDropEnabled?.call() == true : enabled();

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
    _remoteRejected.dispose();
    _surfaces.remove(this);
    if (_surfaces.isEmpty) {
      _channel.setMethodCallHandler(null);
      _channel.invokeMethod<void>('detach');
    }
  }

  void checkEnabled() {
    if (_owner == this && !_stillEnabled) {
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
      if (enabled()) {
        _remoteRejected.value = state == 'none';
      } else {
        checkEnabled();
      }
    }
  }

  Widget buildAdvisory(String label) => Positioned(
        left: 0,
        right: 0,
        bottom: 16,
        child: IgnorePointer(
          child: ValueListenableBuilder<bool>(
            valueListenable: _remoteRejected,
            builder: (_, rejected, __) => rejected
                ? Center(child: Chip(label: Text(label)))
                : const SizedBox.shrink(),
          ),
        ),
      );

  void _effect(bool copy) {
    _channel.invokeMethod<void>('effect', [_gesture, _pointId, copy]);
  }

  void _cancelOffer() {
    if (_offer != 0) send(_offer, 'cancel', 0, 0, const []);
    _offer = 0;
    _remoteRejected.value = false;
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
        final sessionOnly = surface.sessionDropEnabled?.call() == true;
        if (sessionOnly || surface.enabled()) {
          _owner = surface;
          surface._sessionOnly = sessionOnly;
          surface._gesture = gesture;
          surface._paths = (a[4] as List).cast<String>();
          break;
        }
      }
    }
    final owner = _owner;
    if (owner == null || owner._gesture != gesture) return false;
    if (call.method == 'leave' || !owner._stillEnabled) {
      owner._end();
      return false;
    }
    var point = owner._hit(a[2], a[3]);
    if (owner._sessionOnly) {
      owner._remoteRejected.value =
          point != null && owner.canvasDropAllowed?.call() == false;
      if (owner._remoteRejected.value) point = null;
    }
    if (call.method == 'commit') {
      if (owner._sessionOnly) {
        if (point != null && pointId > 0 && owner._pointId == pointId) {
          owner.sendSessionDrop!(point.x.toInt(), point.y.toInt(), owner._paths);
        }
      } else if (point != null &&
          owner._offer != 0 &&
          owner._pointId == pointId) {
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
    // A session transfer has no Explorer hover protocol. Keep the paths local
    // until OLE commits the same successful release probe on the same tab.
    if (owner._sessionOnly) {
      owner._pointId = call.method == 'probe' && point != null ? pointId : 0;
      return point != null;
    }
    owner._pointId = pointId;
    if (point == null) {
      owner._cancelOffer();
      return false;
    }
    if (owner._offer == 0) {
      owner._offer = pointId;
      owner.send(
          pointId, 'begin', point.x.toInt(), point.y.toInt(), owner._paths);
    } else {
      owner.send(
          owner._offer, 'over', point.x.toInt(), point.y.toInt(), const []);
    }
    // OLE can replace Drop with DragLeave if the last local effect was NONE.
    // Keep eligible relay points COPY; show the peer's hover feedback separately.
    return true;
  }
}
