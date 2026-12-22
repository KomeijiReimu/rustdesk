import 'dart:async';

import 'package:flutter/foundation.dart';

/// A view of the native session. Only Rust schedules retries, including when
/// several windows are showing different displays of the same peer.
class ConnectionRecovery extends ChangeNotifier {
  int round = 0;
  int attempt = 0;
  String phase = '';
  String reason = '';
  bool relay = false;
  bool canRelay = true;
  bool forcedRelay = false;
  bool liveRoute = false;
  String routeMode = 'auto';
  String linkState = '';
  int delay = 0;
  int elapsed = 0;
  Timer? _ticker;

  bool get obscured =>
      attempt > 0 && phase != 'ready' && phase != 'legacy';
  bool get active => obscured && phase != 'auth';

  bool update(Map<String, dynamic> event) {
    final next = int.parse(event['round']);
    if (next < round) return false;
    final wasRunning = _ticker != null;
    _ticker?.cancel();
    _ticker = null;
    round = next;
    phase = event['phase'];
    attempt = int.parse(event['attempt']);
    relay = event['relay'] == '1';
    canRelay = event['can_relay'] != '0';
    forcedRelay = event['forced_relay'] == '1';
    final ready = round > 0 && phase == 'ready';
    liveRoute = ready && canRelay && !forcedRelay && event['live_route'] == '1';
    // A preference is not evidence of the transport in use.
    routeMode = ready && event['route_mode'] == 'relay' ? 'relay' : 'auto';
    linkState = ready ? event['link_state'] ?? '' : '';
    reason = event['reason'];
    delay = int.parse(event['delay']);
    if (active && phase != 'failed' && phase != 'paused') {
      if (!wasRunning && phase != 'image') elapsed = 0;
      _ticker = Timer.periodic(const Duration(seconds: 1), (_) {
        elapsed++;
        if (delay > 0) delay--;
        notifyListeners();
      });
    }
    notifyListeners();
    return true;
  }

  // Mobile reuses the FFI instance across remote pages.
  void reset() {
    _ticker?.cancel();
    _ticker = null;
    round = attempt = elapsed = delay = 0;
    phase = reason = '';
    relay = false;
    canRelay = true;
    forcedRelay = false;
    liveRoute = false;
    routeMode = 'auto';
    linkState = '';
  }

  @override
  void dispose() {
    reset();
    super.dispose();
  }
}
