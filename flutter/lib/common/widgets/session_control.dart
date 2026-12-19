import 'dart:async';
import 'dart:convert';
import 'dart:math' show min;

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';

class SessionControl extends ChangeNotifier {
  SessionControl({required this.onAction});

  final Future<void> Function(String action, String ticket) onAction;
  late final _tag = 'session-control-${identityHashCode(this)}';
  _SessionStatus? _current;
  Object? _dialog;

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
    final canDisconnect = status.canDisconnect;
    var showMembers = status.members.isNotEmpty;

    // Reopening can reuse the same status until the query reply arrives.
    final dialog = _dialog = Object();
    bool current() =>
        _dialog == dialog && _current == status && manager.existing(_tag);

    void finish([String? action]) {
      if (!current()) return;
      manager.dismissByTag(_tag);
      if (action == null) return;
      unawaited(onAction(action, status.ticket));
      if (action == 'decline') status.onDecline();
    }

    manager.show((setState, _, context) {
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
            if (showMembers)
              _memberList(context, status.members, (slot) {
                if (showMembers) finish('disconnect:$slot');
              })
            else if (status.others > 0) ...[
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
          if (showMembers)
            TextButton(
              onPressed: () {
                if (current()) setState(() => showMembers = false);
              },
              child: Text(translate('Disconnect others')),
            ),
          dialogButton(
            status.pending
                ? 'End session'
                : (canDisconnect && !showMembers ? 'Cancel' : 'Close'),
            onPressed: () => finish(status.pending ? 'decline' : null),
            isOutline: canDisconnect && !showMembers,
          ),
          if (canDisconnect && !showMembers)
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

typedef _Member = ({int slot, String peerId, String name});

Widget _memberList(
    BuildContext context, List<_Member> members, ValueChanged<int> disconnect) {
  final theme = Theme.of(context);
  final action = translate('Disconnect');
  final localizations = MaterialLocalizations.of(context);
  // AlertDialog measures both intrinsic dimensions of the lazy viewport.
  return SizedBox(
    width: 380,
    height: min(MediaQuery.sizeOf(context).height * .4,
        min(members.length, 4) * 73.0),
    child: ListView.separated(
      primary: false,
      padding: EdgeInsets.zero,
      itemCount: members.length,
      separatorBuilder: (_, __) => const Divider(height: 1),
      itemBuilder: (_, index) {
        final member = members[index];
        final slot = '#${localizations.formatDecimal(member.slot)}';
        final hasId = member.peerId.isNotEmpty;
        final label = hasId ? member.peerId : member.name;
        return ListTile(
          contentPadding: EdgeInsets.zero,
          minLeadingWidth: 0,
          horizontalTitleGap: 8,
          leading: label.isEmpty
              ? null
              : Text(slot, style: theme.textTheme.labelMedium),
          title: Text(label.isEmpty ? slot : label,
              textDirection: hasId ? TextDirection.ltr : null,
              maxLines: 1,
              overflow: TextOverflow.ellipsis),
          subtitle: !hasId || member.name.isEmpty
              ? null
              : Text(member.name, maxLines: 1, overflow: TextOverflow.ellipsis),
          trailing: IconButton(
            tooltip: label.isEmpty ? '$action $slot' : '$action $slot: $label',
            icon: const Icon(Icons.link_off_rounded),
            color: theme.colorScheme.error,
            onPressed: () => disconnect(member.slot),
          ),
        );
      },
    ),
  );
}

class _SessionStatus {
  _SessionStatus(Map<String, dynamic> event, this.manager, this.onDecline)
      : others = int.parse(event['others']),
        privacy = event['privacy'] == 'true',
        pending = event['pending'] == 'true',
        allowed = event['allowed'] == 'true',
        ticket = event['ticket'] {
    members = canDisconnect && event['pending'] == 'false' && !privacy
        ? _readMembers(event['members'], others)
        : const [];
  }

  final OverlayDialogManager manager;
  final VoidCallback onDecline;
  final int others;
  final bool privacy;
  final bool pending;
  final bool allowed;
  final String ticket;
  late final List<_Member> members;

  bool get canDisconnect => others > 0 && allowed && ticket.isNotEmpty;
  String get label => translate('Other remote sessions: {$others}');

  static final _unsafeText = RegExp(
      r'[\x00-\x1f\x7f-\x9f\u061c\u200e\u200f\u2028-\u202e\u2066-\u2069]');
  // The host sends an empty ID in place of a network address.
  static final _unsafeId = RegExp(r'[^\p{Alphabetic}\p{N}_-]', unicode: true);

  static List<_Member> _readMembers(Object? raw, int count) {
    // Allow for JSON escapes, but bound the input before decoding it.
    if (raw is! String || count > 128 || raw.length > count * 8192) {
      return const [];
    }
    try {
      final list = jsonDecode(raw);
      if (list is! List || list.length != count) return const [];
      final result = <_Member>[];
      for (final entry in list) {
        if (entry case {
          'slot': int slot,
          'peer_id': String peerId,
          'name': String name,
        } when slot == result.length + 1 &&
            utf8.encode(peerId).length <= 512 &&
            utf8.encode(name).length <= 512 &&
            !_unsafeId.hasMatch(peerId) &&
            !_unsafeText.hasMatch(name)) {
          result.add((slot: slot, peerId: peerId, name: name.trim()));
        } else {
          return const [];
        }
      }
      return result;
    } on FormatException {
      return const [];
    }
  }
}
