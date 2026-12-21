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
    final inherited = _event['inherited'];
    if (inherited is String) return inherited;
    if (_event['on'] != 'true') return '';
    final key = _event['impl_key'];
    // Peers before 1.2.4 have only the unnamed magnifier mode.
    return key is String && key.isNotEmpty ? key : kPrivacyModeImplMag;
  }

  String get state =>
      _event['state'] ?? (activeImpl.isEmpty ? 'off' : 'unknown');
  bool get input => state != 'unknown' && _event['input'] == 'true';
  bool get screen => state != 'unknown' && _event['screen'] == 'true';
  bool get protected =>
      state == 'active' && activeImpl.isNotEmpty && screen && input;

  String? get message {
    if (state == 'off') return null;
    final virtual = activeImpl == 'privacy_mode_impl_virtual_display';
    if (protected) {
      return translate(virtual
          ? 'Protected: physical displays off'
          : 'Protected: remote screens covered');
    }
    final stage = switch (state) {
      'starting' => 'Starting privacy mode…',
      'deferred' => 'Privacy mode deferred',
      'login' => 'Privacy mode will retry after sign-in',
      'retrying' => 'Retrying privacy mode…',
      'image_failed' => 'Custom image unavailable',
      'unsupported' => 'The remote device does not support privacy mode',
      'denied' => 'Privacy mode denied',
      'failed' => 'Privacy mode failed',
      'stopping' => 'Turning off privacy mode…',
      'partial' || 'active' when screen != input => null,
      _ => 'Privacy protection unconfirmed',
    };
    final coverage = switch ((screen, input)) {
      (true, true) =>
        virtual ? 'Physical displays off' : 'Remote screens covered',
      (true, false) => virtual
          ? 'Physical displays off. Keyboard and mouse may still work.'
          : 'Remote screens covered. Keyboard and mouse may still work.',
      (false, true) => 'Input blocked on the remote device. Screens may be visible.',
      (false, false) => 'Remote screens may be visible and input may still work.',
    };
    return [if (stage != null) translate(stage), translate(coverage)]
        .join(' · ');
  }
}

class PrivacyStatusBadge extends StatelessWidget {
  const PrivacyStatusBadge(this.model, {super.key});

  final FfiModel model;

  @override
  Widget build(BuildContext context) => ListenableBuilder(
        listenable: model,
        builder: (context, _) {
          final status = model.privacyStatus;
          final message = status.message;
          if (message == null) return const SizedBox.shrink();
          return IgnorePointer(
            child: Align(
              alignment: AlignmentDirectional.bottomStart,
              child: Container(
                constraints: const BoxConstraints(maxWidth: 400),
                margin: EdgeInsetsDirectional.fromSTEB(
                    8, 4, isMobile ? 64 : 8, 8),
                padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 4),
                decoration: BoxDecoration(
                  color: Colors.black87,
                  borderRadius: BorderRadius.circular(6),
                ),
                child: Semantics(
                  liveRegion: true,
                  child: Row(mainAxisSize: MainAxisSize.min, children: [
                    Icon(
                      status.protected
                          ? Icons.verified_user_outlined
                          : Icons.warning_amber_rounded,
                      size: 16,
                      color: status.protected
                          ? Colors.greenAccent
                          : Colors.amber,
                    ),
                    const SizedBox(width: 6),
                    Flexible(
                      child: Text(message,
                          style: const TextStyle(
                              color: Colors.white,
                              fontSize: 12,
                              height: 1.3,
                              decoration: TextDecoration.none)),
                    ),
                  ]),
                ),
              ),
            ),
          );
        },
      );
}
