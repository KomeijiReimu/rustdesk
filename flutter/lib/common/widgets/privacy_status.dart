import 'dart:async';

import 'package:flutter/material.dart';

import '../../common.dart';
import '../../consts.dart';
import '../../models/model.dart';

/// The implementation switch and the two protection checks are independent.
/// Older peers can confirm the switch, but neither check.
class PrivacyStatus {
  const PrivacyStatus(this._event);

  final Map<String, dynamic> _event;

  String get activeImpl {
    if (_event['state'] == 'off') return '';
    final inherited = _event['inherited'];
    if (inherited is String) return inherited;
    if (_event['on'] != 'true') return '';
    final key = _event['impl_key'];
    // Peers before 1.2.4 have only the unnamed magnifier mode.
    return key is String && key.isNotEmpty ? key : kPrivacyModeImplMag;
  }

  String get state =>
      _event['state'] ?? (activeImpl.isEmpty ? 'off' : 'unknown');
  bool get _hasChecks =>
      state != 'unknown' && state != 'legacy' && state != 'off';
  bool get input => _hasChecks && _event['input'] == 'true';
  bool get screen => _hasChecks && _event['screen'] == 'true';
  bool get protected =>
      (state == 'active' || state == 'image_failed') &&
      activeImpl.isNotEmpty &&
      screen &&
      input;

  bool get _legacy => state == 'legacy' && _event['on'] == 'true';
  bool get _transient => protected || _legacy || state == 'off';
  bool get _progress =>
      const {'starting', 'deferred', 'login', 'retrying', 'stopping'}
          .contains(state);

  String? get _key {
    if (state == 'off') {
      if (_event['name'] != 'privacy_status' || _event['state'] != 'off') {
        return null;
      }
      return switch (_event['reason']) {
        'local' => 'Privacy mode was turned off on the remote device.',
        'revoked' => 'Privacy mode ended because permission was revoked.',
        'lost' => 'Privacy protection ended.',
        _ => null,
      };
    }
    if (_legacy) {
      return 'Privacy mode is on. This older version cannot verify protection.';
    }
    final virtual = activeImpl == 'privacy_mode_impl_virtual_display';
    if (protected) {
      return virtual
          ? 'Physical displays off. Keyboard and mouse blocked.'
          : 'Remote screens covered. Keyboard and mouse blocked.';
    }
    if (screen != input) {
      if (input) {
        return 'Input blocked on the remote device. Screens may be visible.';
      }
      return virtual
          ? 'Physical displays off. Keyboard and mouse may still work.'
          : 'Remote screens covered. Keyboard and mouse may still work.';
    }
    return switch (state) {
      'starting' => 'Starting privacy mode…',
      'deferred' => 'Privacy mode is waiting to start.',
      'login' => 'RustDesk will try to start privacy mode again after sign-in.',
      'retrying' => 'Retrying privacy mode…',
      'unsupported' => 'The remote device does not support privacy mode',
      'denied' => 'Permission to use privacy mode was denied.',
      'failed' => 'Could not change privacy mode.',
      'stopping' => 'Turning off privacy mode…',
      _ => 'Unable to verify screen and input protection.',
    };
  }

  String _text(String key) => state == 'image_failed'
      ? '${translate(key)}\n${translate('Custom image unavailable')}'
      : translate(key);

  // The menu describes the current mode, not the last exit notification.
  String? get message => state == 'off' ? null : _text(_key!);

  PrivacyNotice? noticeAfter(PrivacyNotice? previous, {required bool live}) {
    final key = _key;
    if (key == null) return null;
    if (previous != null &&
        previous._key == key &&
        previous._imageFailed == (state == 'image_failed')) {
      return previous;
    }
    return PrivacyNotice._(key, state == 'image_failed', live);
  }
}

// Only this window may announce its live transitions. A rebuilt canvas or
// another monitor can still show the current warning without replaying it.
class PrivacyNotice {
  PrivacyNotice._(this._key, this._imageFailed, this._unread);

  final String _key;
  final bool _imageFailed;
  bool _unread;
}

class PrivacyStatusBadge extends StatelessWidget {
  const PrivacyStatusBadge(this.model, {super.key});

  final FfiModel model;

  @override
  Widget build(BuildContext context) => ListenableBuilder(
        listenable: model,
        builder: (context, _) {
          final notice = model.privacyNotice;
          if (notice == null || model.recovery.obscured) {
            return const SizedBox.shrink();
          }
          return _NoticeView(notice, model.privacyStatus,
              key: ObjectKey(notice));
        },
      );
}

class _NoticeView extends StatefulWidget {
  const _NoticeView(this.notice, this.status, {super.key});

  final PrivacyNotice notice;
  final PrivacyStatus status;

  @override
  State<_NoticeView> createState() => _NoticeViewState();
}

class _NoticeViewState extends State<_NoticeView> {
  Timer? _timer;

  @override
  void initState() {
    super.initState();
    if (!widget.notice._unread) return;
    widget.notice._unread = false;
    _timer = Timer(Duration(seconds: widget.status.protected ? 3 : 5), () {
      setState(() => _timer = null);
    });
  }

  @override
  void dispose() {
    _timer?.cancel();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final status = widget.status;
    final expanded = _timer != null;
    if (!expanded && status._transient) return const SizedBox.shrink();
    final message = status._text(widget.notice._key);
    final (icon, color) = status.protected
        ? (Icons.verified_user_outlined, Colors.greenAccent)
        : status._legacy || status._progress
            ? (Icons.info_outline, Colors.white)
            : (Icons.warning_amber_rounded, Colors.amber);
    return IgnorePointer(
      child: SafeArea(
        child: Align(
          alignment: AlignmentDirectional.bottomStart,
          child: Container(
            constraints: const BoxConstraints(maxWidth: 400),
            margin: EdgeInsetsDirectional.fromSTEB(8, 4, isMobile ? 64 : 8, 8),
            padding: EdgeInsets.symmetric(
                horizontal: expanded ? 9 : 5, vertical: 5),
            decoration: BoxDecoration(
              color: Colors.black87,
              borderRadius: BorderRadius.circular(7),
            ),
            child: Semantics(
              container: true,
              liveRegion: expanded,
              label: message,
              excludeSemantics: true,
              child: Row(mainAxisSize: MainAxisSize.min, children: [
                Icon(icon, size: 17, color: color),
                if (expanded) ...[
                  const SizedBox(width: 7),
                  Flexible(
                    child: Text(message,
                        style: const TextStyle(
                            color: Colors.white,
                            fontSize: 13,
                            height: 1.35,
                            decoration: TextDecoration.none)),
                  ),
                ],
              ]),
            ),
          ),
        ),
      ),
    );
  }
}
