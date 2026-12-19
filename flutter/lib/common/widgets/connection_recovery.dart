import 'dart:async';

import 'package:flutter/material.dart';
import 'package:get/get.dart' show Obx;

import '../../common.dart';
import '../../models/model.dart';
import '../../models/platform_model.dart';
import 'overlay.dart';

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
          Overlay(key: key),
        ]);
      },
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
  if (model.recovery.obscured || ffi.closed) return;
  final warnAboutScreen = model.pi.features.privacyMode ||
      bind.sessionGetToggleOptionSync(
          sessionId: ffi.sessionId, arg: 'privacy-mode') ||
      bind.sessionGetToggleOptionSync(
          sessionId: ffi.sessionId, arg: 'lock-after-session-end');
  var choice = 'auto';
  final action = await ffi.dialogManager.show<String>((update, close, _) {
    return CustomAlertDialog(
      title: Text(translate('Connection method')),
      content: Column(
        mainAxisSize: MainAxisSize.min,
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          ListenableBuilder(
            listenable: ffi.qualityMonitorModel,
            builder: (context, _) {
              final labels = ffi.qualityMonitorModel.connectionLabels;
              final delay = ffi.qualityMonitorModel.recentDelay;
              return Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
                if (labels != null)
                  Text(translate('Current connection: {${labels.join(' · ')}}')),
                if (delay != null && delay.isNotEmpty)
                  Text(translate('Recent delay: {$delay} ms')),
              ]);
            },
          ),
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
          if (warnAboutScreen)
            Padding(
              padding: const EdgeInsets.only(top: 8),
              child: Text(translate('Reconnecting can end privacy mode or lock '
                  'the remote screen.')),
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
  if (action != null && !ffi.closed && !model.recovery.obscured) {
    await model.recoveryAction(action);
  }
}
