import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';

class SessionControl extends ChangeNotifier {
  SessionControl({required this.onAction});

  final Future<void> Function(String action, String ticket) onAction;
  late final _tag = 'session-control-${identityHashCode(this)}';
  _SessionStatus? _current;

  Widget? get menuLabel {
    if (_current?.pending != false) return null;
    return ListenableBuilder(
      listenable: this,
      builder: (_, __) => Text(_current?.label ?? ''),
    );
  }

  void reset() {
    final previous = _current;
    if (previous == null) return;
    _current = null;
    previous.manager.dismissByTag(_tag);
    notifyListeners();
  }

  void update(Map<String, dynamic> event, OverlayDialogManager manager,
      {required VoidCallback onDecline}) {
    final status = _SessionStatus(event, manager, onDecline);
    final wasPending = _current?.pending == true;
    final open = manager.existing(_tag);
    _current = status;
    if (status.pending && !wasPending) {
      // The login spinner would otherwise stay up until the first peer info.
      manager.dismissAll();
    } else if (open) {
      manager.dismissByTag(_tag);
    }
    if (status.pending || (open && !wasPending)) _show(status);
    notifyListeners();
  }

  void show() {
    final status = _current;
    if (status == null || status.pending || status.manager.existing(_tag)) return;
    _show(status);
    unawaited(onAction('query', ''));
  }

  void _show(_SessionStatus status) {
    final manager = status.manager;
    final canDisconnect =
        status.others > 0 && status.allowed && status.ticket.isNotEmpty;

    void finish([String? action]) {
      // A replacement can arrive while the old button is still on screen.
      if (_current != status || !manager.existing(_tag)) return;
      manager.dismissByTag(_tag);
      if (action == null) return;
      unawaited(onAction(action, status.ticket));
      if (action == 'decline') status.onDecline();
    }

    manager.show((_, __, context) {
      final theme = Theme.of(context);
      return CustomAlertDialog(
        title: Text(translate(status.privacy ? 'Privacy mode' : 'Connection')),
        content: Column(
          mainAxisSize: MainAxisSize.min,
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Semantics(
              liveRegion: true,
              child: Text(status.label, style: theme.textTheme.titleSmall),
            ),
            if (status.privacy) ...[
              const SizedBox(height: 8),
              Text(translate('Another session is using privacy mode.')),
            ],
            if (status.others > 0) ...[
              const SizedBox(height: 8),
              Text(translate(!canDisconnect
                  ? 'You do not have permission to disconnect other sessions.'
                  : status.privacy
                      ? 'Taking over disconnects other remote control sessions and keeps privacy mode on.'
                      : 'Disconnect all other remote control sessions?')),
            ],
          ],
        ),
        actions: [
          dialogButton(
            status.pending
                ? 'End session'
                : (canDisconnect ? 'Cancel' : 'Close'),
            onPressed: () => finish(status.pending ? 'decline' : null),
            isOutline: canDisconnect,
          ),
          if (canDisconnect)
            dialogButton(
              status.privacy ? 'Take over' : 'Disconnect others',
              onPressed: () => finish('takeover'),
              buttonStyle: ElevatedButton.styleFrom(
                backgroundColor: theme.colorScheme.error,
                foregroundColor: theme.colorScheme.onError,
              ),
              style: isMobile ? TextStyle(color: theme.colorScheme.error) : null,
            ),
        ],
        onCancel: status.pending ? null : finish,
      );
    }, tag: _tag, backDismiss: !status.pending);
  }
}

class _SessionStatus {
  _SessionStatus(Map<String, dynamic> event, this.manager, this.onDecline)
      : others = int.parse(event['others']),
        privacy = event['privacy'] == 'true',
        pending = event['pending'] == 'true',
        allowed = event['allowed'] == 'true',
        ticket = event['ticket'];

  final OverlayDialogManager manager;
  final VoidCallback onDecline;
  final int others;
  final bool privacy;
  final bool pending;
  final bool allowed;
  final String ticket;

  String get label => translate('Other remote sessions: {$others}');
}
