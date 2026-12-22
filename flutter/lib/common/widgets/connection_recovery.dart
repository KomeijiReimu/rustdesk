import 'dart:async';

import 'package:flutter/material.dart';
import 'package:get/get.dart' show Obx;

import '../../common.dart';
import '../../models/model.dart';
import '../../models/platform_model.dart';
import 'connection_route_details.dart';
import 'overlay.dart';
import 'privacy_status.dart';

// The normal dialog overlay lives inside the remote page and can move when the
// first frame arrives. Keep recovery prompts above the shield and session-local.
class ConnectionRecoveryLayer extends OverlayKeyState {
  ConnectionRecoveryLayer(this.ffi);

  final FFI ffi;
  late BlockableOverlayState _page;

  bool get _enabled => !isWeb && ffi.connType == ConnType.defaultConn;

  void attach(BlockableOverlayState page) {
    _page = page;
    page.applyFfi(ffi);
    if (_enabled) ffi.dialogManager.setOverlayState(this);
  }

  @override
  OverlayState? get state =>
      ffi.ffiModel.recovery.obscured ? super.state : _page.state;

  // Ready is shared across displays, but the first frame is local to this window.
  bool get _waitingForDesktopFrame {
    final model = ffi.ffiModel;
    return model.waitForFirstImage.value &&
        model.recovery.round > 1 &&
        model.recovery.phase == 'ready' &&
        !model.isRefreshing;
  }

  bool get desktopInputBlocked =>
      _enabled && (ffi.ffiModel.recovery.obscured || _waitingForDesktopFrame);

  Widget wrapDesktopCanvas(Widget canvas) {
    if (!_enabled) return canvas;
    return ListenableBuilder(
      listenable: ffi.ffiModel.recovery,
      child: canvas,
      builder: (_, child) => Obx(() {
        final waiting = _waitingForDesktopFrame;
        return Stack(fit: StackFit.passthrough, children: [
          ExcludeFocus(
            excluding: waiting,
            child: Offstage(offstage: waiting, child: child),
          ),
          if (waiting)
            ColoredBox(
              color: MyTheme.canvasColor,
              child: Center(
                child: Text(translate('Connected, waiting for image...'),
                    textAlign: TextAlign.center,
                  style: const TextStyle(color: Colors.white70)),
              ),
            ),
          if (!waiting) Positioned.fill(child: PrivacyStatusBadge(ffi.ffiModel)),
        ]);
      }),
    );
  }

  Widget wrap(Widget child, {required VoidCallback onClose}) {
    if (!_enabled) return child;
    final recovery = ffi.ffiModel.recovery;
    return ListenableBuilder(
      listenable: recovery,
      child: child,
      builder: (context, child) {
        final obscured = recovery.obscured;
        return Stack(fit: StackFit.expand, children: [
          ExcludeFocus(
            excluding: obscured,
            child: ExcludeSemantics(
              excluding: obscured,
              child: IgnorePointer(ignoring: obscured, child: child),
            ),
          ),
          if (obscured)
            Material(
              color: MyTheme.canvasColor,
              child: recovery.active
                  ? _RecoveryPanel(
                      model: ffi.ffiModel,
                      quality: ffi.qualityMonitorModel,
                      onClose: onClose,
                    )
                  : null,
            ),
          if (_linkLabel(recovery.linkState) case final label?)
            _LinkNotice(ffi, label,
                key: ValueKey((recovery.round, recovery.linkState))),
          Overlay(key: key),
        ]);
      },
    );
  }
}

String? _linkLabel(String state) => switch (state) {
      'unstable' => 'Network connection is unstable.',
      'video' => 'Waiting for the remote screen to update…',
      'switching' => 'Switching routes…',
      'restored' => 'Connection restored.',
      'kept' => 'Kept the current route.',
      'no_relay' => 'Relay unavailable. Keeping the current route.',
      _ => null,
    };

class _LinkNotice extends StatefulWidget {
  const _LinkNotice(this.ffi, this.label, {required super.key});

  final FFI ffi;
  final String label;

  @override
  State<_LinkNotice> createState() => _LinkNoticeState();
}

class _LinkNoticeState extends State<_LinkNotice> {
  Timer? _timer;

  @override
  void initState() {
    super.initState();
    // Repeated snapshots of the same state must not keep the notice visible.
    _timer = Timer(const Duration(seconds: 3), () {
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
    if (_timer == null) return const SizedBox.shrink();
    final (icon, color) = switch (widget.ffi.ffiModel.recovery.linkState) {
      'restored' => (Icons.check_circle_outline, Colors.greenAccent),
      'switching' => (Icons.swap_horiz, Colors.lightBlueAccent),
      'kept' => (Icons.info_outline, Colors.white),
      _ => (Icons.warning_amber_rounded, Colors.amber),
    };
    return ValueListenableBuilder<bool>(
      valueListenable: widget.ffi.dialogManager.hasOpenDialogs,
      builder: (_, open, child) => open ? const SizedBox.shrink() : child!,
      child: IgnorePointer(
        child: SafeArea(
          minimum: const EdgeInsets.all(8),
          child: Align(
            alignment: const Alignment(0, -.7),
            child: Container(
              constraints: const BoxConstraints(maxWidth: 400),
              padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
              decoration: BoxDecoration(
                color: Colors.black87,
                borderRadius: BorderRadius.circular(7),
              ),
              child: Semantics(
                liveRegion: true,
                child: Row(mainAxisSize: MainAxisSize.min, children: [
                  Icon(icon, size: 17, color: color),
                  const SizedBox(width: 7),
                  Flexible(
                    child: Text(translate(widget.label),
                        maxLines: 2,
                        overflow: TextOverflow.ellipsis,
                        style: const TextStyle(
                            color: Colors.white,
                            fontSize: 13,
                            height: 1.35,
                            decoration: TextDecoration.none)),
                  ),
                ]),
              ),
            ),
          ),
        ),
      ),
    );
  }
}

class _RecoveryPanel extends StatefulWidget {
  const _RecoveryPanel({
    required this.model,
    required this.quality,
    required this.onClose,
  });

  final FfiModel model;
  final QualityMonitorModel quality;
  final VoidCallback onClose;

  @override
  State<_RecoveryPanel> createState() => _RecoveryPanelState();
}

class _RecoveryPanelState extends State<_RecoveryPanel> {
  Timer? _cooldown;

  void _act(String action) {
    if (_cooldown != null || !widget.model.recovery.active) return;
    setState(() {
      _cooldown = Timer(const Duration(milliseconds: 600), () {
        setState(() => _cooldown = null);
      });
    });
    unawaited(widget.model.recoveryAction(action));
  }

  @override
  void dispose() {
    _cooldown?.cancel();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final recovery = widget.model.recovery;
    final theme = Theme.of(context);
    final stopped = recovery.phase == 'paused' || recovery.phase == 'failed';
    // Block remote input immediately, without putting live buttons under a
    // user's pointer during a momentary interruption.
    final brief = !stopped && recovery.attempt == 1 && recovery.elapsed == 0;
    final title = switch (recovery.phase) {
      'image' => 'Connected, waiting for image...',
      'paused' => 'Reconnection paused',
      'failed' => 'Reconnection failed',
      _ => 'Reconnecting...',
    };
    final reason = switch (recovery.reason) {
      'session_closing' => 'The previous remote session is closing',
      'offline' => 'Remote desktop is offline',
      'timeout' => 'Timeout',
      'no_image' => 'No image received',
      'network' => 'Network error',
      _ => null,
    };
    final progress = [
      if (recovery.round > 0) translate('Round {${recovery.round}}'),
      if (recovery.attempt > 0) translate('Attempt {${recovery.attempt}}'),
    ];
    final countdown = recovery.phase == 'waiting' && recovery.delay > 0;
    // Backoff can still have the previous attempt's route.
    final showRoute = recovery.phase == 'connecting' || recovery.phase == 'image';
    final String strategy;
    if (!recovery.canRelay) {
      strategy = 'Direct IP Access';
    } else if (recovery.forcedRelay) {
      strategy = 'Always connect via relay';
    } else if (recovery.relay) {
      strategy = 'Use server relay once';
    } else {
      strategy = 'Choose automatically';
    }

    final content = Column(mainAxisSize: MainAxisSize.min, children: [
      Semantics(
        header: true,
        liveRegion: !brief,
        child: Text(translate(title),
            style: theme.textTheme.titleMedium?.copyWith(fontWeight: FontWeight.w600),
            textAlign: TextAlign.center),
      ),
      if (reason != null && (recovery.phase == 'waiting' || stopped))
        Text(translate(reason), textAlign: TextAlign.center),
      const SizedBox(height: 6),
      Wrap(
        alignment: WrapAlignment.center,
        crossAxisAlignment: WrapCrossAlignment.center,
        spacing: 8,
        children: [
          Text(translate('Connection method'), style: theme.textTheme.bodySmall),
          ListenableBuilder(
            listenable: widget.quality,
            builder: (_, __) {
              final route = showRoute ? widget.quality.connectionLabels : null;
              return Text(route?.join(' · ') ?? translate(strategy),
                  textAlign: TextAlign.center,
                  style: theme.textTheme.labelMedium);
            },
          ),
        ],
      ),
      if (!brief && (stopped || recovery.phase == 'waiting'))
        LastConnectionAttempt(quality: widget.quality),
      const SizedBox(height: 4),
      Wrap(alignment: WrapAlignment.center, spacing: 12, children: [
        Text(progress.join(' · '), textAlign: TextAlign.center),
        Text(
          countdown
              ? translate('Retrying in {${recovery.delay}} s')
              : translate('Elapsed: {${recovery.elapsed}} s'),
          textAlign: TextAlign.center,
          style: countdown
              ? TextStyle(
                  color: theme.colorScheme.primary, fontWeight: FontWeight.w600)
              : null,
        ),
      ]),
      const SizedBox(height: 12),
      if (!brief) ...[
        Wrap(alignment: WrapAlignment.center, spacing: 12, children: [
          ElevatedButton(
            onPressed: _cooldown == null ? () => _act('retry') : null,
            child: Text(translate(stopped ? 'Reconnect' : 'Retry now')),
          ),
          if (!recovery.forcedRelay && (recovery.relay || recovery.canRelay))
            OutlinedButton(
              onPressed: _cooldown == null
                  ? () => _act(recovery.relay ? 'auto' : 'relay')
                  : null,
              child: Text(translate(recovery.relay
                  ? 'Choose automatically'
                  : 'Use server relay once')),
            ),
        ]),
        Wrap(alignment: WrapAlignment.center, spacing: 12, children: [
          if (!stopped)
            TextButton(
              onPressed: _cooldown == null ? () => _act('cancel') : null,
              child: Text(translate('Pause reconnection')),
            ),
          TextButton(
            onPressed: widget.onClose,
            child: Text(translate('End session'),
                style: TextStyle(color: theme.colorScheme.error)),
          ),
        ]),
      ],
    ]);
    return SafeArea(
      minimum: const EdgeInsets.all(12),
      child: Center(
        child: SingleChildScrollView(
          child: SizedBox(
            width: 528,
            child: Material(
              color: theme.dialogBackgroundColor,
              shape: theme.dialogTheme.shape,
              clipBehavior: Clip.antiAlias,
              child: Column(mainAxisSize: MainAxisSize.min, children: [
                if (!stopped) const LinearProgressIndicator(minHeight: 3),
                Padding(
                  padding: const EdgeInsets.fromLTRB(12, 16, 12, 8),
                  child: content,
                ),
              ]),
            ),
          ),
        ),
      ),
    );
  }
}

Future<void> showConnectionMethodDialog(FFI ffi) async {
  final model = ffi.ffiModel;
  final recovery = model.recovery;
  final round = recovery.round;
  bool current() => !ffi.closed && !recovery.obscured && recovery.round == round;
  if (!current()) return;
  var choice = 'auto';
  final live = recovery.liveRoute;
  if (live) {
    String? draft;
    String preference() => draft ?? recovery.routeMode;
    bool canApply() =>
        current() && recovery.liveRoute && recovery.linkState != 'switching';
    final request = await ffi.dialogManager.show<String>((update, close, _) {
      return CustomAlertDialog(
        title: Text(translate('Connection method')),
        content: ListenableBuilder(
          listenable: recovery,
          child: ConnectionRouteDetails(ffi: ffi),
          builder: (context, details) => Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              details!,
              if (recovery.forcedRelay)
                Text(translate('Always connect via relay'))
              else if (recovery.liveRoute) ...[
                Text(translate('Route preference for this session'),
                    style: Theme.of(context).textTheme.titleSmall),
                for (final option in const [
                  ('auto', 'Choose automatically'),
                  ('relay', 'Use server relay'),
                ])
                  RadioListTile<String>(
                    contentPadding: EdgeInsets.zero,
                    title: Text(translate(option.$2)),
                    value: option.$1,
                    groupValue: preference(),
                    onChanged: canApply()
                        ? (value) => update(() => draft = value)
                        : null,
                  ),
              ],
              if (_linkLabel(recovery.linkState) case final label?)
                Semantics(liveRegion: true, child: Text(translate(label))),
            ],
          ),
        ),
        actions: [
          TextButton(
            onPressed: () => close('reconnect'),
            child: Text('${translate('Reconnect')}…'),
          ),
          dialogButton('Cancel', onPressed: close, isOutline: true),
          ListenableBuilder(
            listenable: recovery,
            builder: (_, __) => dialogButton('Apply without reconnecting',
                onPressed: canApply()
                    ? () => close(preference() == 'relay'
                        ? 'live_relay'
                        : 'live_auto')
                    : null),
          ),
        ],
        onCancel: close,
      );
    }, backDismiss: true);
    if (request == null || !current()) return;
    if (request != 'reconnect') {
      if (canApply()) {
        await bind.sessionRecoveryAction(
            sessionId: ffi.sessionId, action: request, round: round);
      }
      return;
    }
    if (recovery.canRelay && !recovery.forcedRelay) choice = preference();
  }

  final action = await ffi.dialogManager.show<String>((update, close, _) {
    return CustomAlertDialog(
      title: Text(translate('Connection method')),
      content: Column(
        mainAxisSize: MainAxisSize.min,
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          if (!live) ConnectionRouteDetails(ffi: ffi),
          if (model.recovery.forcedRelay)
            Padding(
              padding: const EdgeInsets.symmetric(vertical: 12),
              child: Text(translate('Always connect via relay')),
            )
          else
            for (final option in [
              ('auto', 'Choose automatically'),
              if (model.recovery.canRelay) ('relay', 'Use server relay once'),
            ])
              RadioListTile<String>(
                contentPadding: EdgeInsets.zero,
                title: Text(translate(option.$2)),
                value: option.$1,
                groupValue: choice,
                onChanged: (value) => update(() => choice = option.$1),
              ),
          Text(translate('Reconnecting briefly interrupts this session. '
              'Your saved settings will not change.')),
          ListenableBuilder(
            listenable: model,
            builder: (_, __) {
              // The host can lock on last disconnect independently of the
              // controller's own lock request and keyboard permission.
              final privacy = model.privacyStatus.activeImpl.isNotEmpty;
              final lock = !model.isPeerAndroid &&
                  model.pi.platformAdditions['lock_after_session_end'] != false;
              final warning = switch ((privacy, lock)) {
                (true, true) => 'Reconnecting may turn off privacy mode and '
                    'lock the remote screen.',
                (true, false) => 'Reconnecting may turn off privacy mode.',
                (false, true) => 'Reconnecting may lock the remote screen.',
                _ => null,
              };
              if (warning == null) return const SizedBox.shrink();
              return Padding(
                padding: const EdgeInsets.only(top: 8),
                child: Text(translate(warning)),
              );
            },
          ),
        ],
      ),
      actions: [
        dialogButton('Cancel', onPressed: close, isOutline: true),
        dialogButton('Reconnect', onPressed: () => close(choice)),
      ],
      onCancel: close,
    );
  }, backDismiss: true);
  if (action != null && current()) {
    if (action == 'relay' && !recovery.canRelay) return;
    await model.recoveryAction(recovery.forcedRelay ? 'retry' : action);
  }
}
