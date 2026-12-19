import 'dart:async';

import 'package:bot_toast/bot_toast.dart';
import 'package:desktop_drop/desktop_drop.dart';
import 'package:file_picker/file_picker.dart';
import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:path/path.dart' as path;

import '../../common.dart';
import '../../models/platform_model.dart';

enum CmDropGesture { invalid, remote, local }

const _gestureMargin = Duration(milliseconds: 120);
const _sendBarUnavailable = 'The remote send bar is unavailable.';
const dropTargetUnavailable = 'This location does not accept file drops.';

String _remoteSendBarTip(bool automatic) => automatic
    ? 'Drag files on the remote desktop. Drop them on the send bar that appears, '
        'then choose a folder on this device.'
    : 'Drop files on the send bar in the remote connection manager. '
        'Someone there must confirm. If no one is there, use File Transfer instead.';

String remoteSendBarTooltip({required bool automatic}) {
  final title = automatic ? 'How to receive files' : 'Show remote send bar';
  return '${translate(title)}\n${translate(_remoteSendBarTip(automatic))}';
}

Future<CmDropGesture> checkCmDropGesture(int connId, int startedAt,
    {required bool Function() blocked}) async {
  if (blocked()) return CmDropGesture.invalid;
  // Query this connection after the guard interval. Both sides of the picker
  // use the original gesture's cutoff, not the time the picker closed.
  await Future<void>.delayed(_gestureMargin);
  final inputTime = await bind.cmDropInputTime(connId: connId);
  if (blocked() ||
      !inputTime.isFinite ||
      inputTime < 0 ||
      inputTime > DateTime.now().millisecondsSinceEpoch) {
    return CmDropGesture.invalid;
  }
  return inputTime < startedAt - _gestureMargin.inMilliseconds
      ? CmDropGesture.local
      : CmDropGesture.remote;
}

typedef _DropProgress = ({
  String tag,
  int? round,
  String title,
  double? fraction,
  String? sizes,
  VoidCallback cancel,
});

/// Bound to one remote page or one CM connection, including while a native
/// picker or the CM's local-click check is pending.
class SessionDrop {
  SessionDrop({
    required this.peer,
    required this.dialogs,
    required this.enabled,
    required this.onAction,
    this.sendAllowed,
    this.windowsDropEnabled,
    this.recoveryRound,
    this.checkGesture,
    this.chooseFiles,
    this.chooseDirectory,
  });

  final String peer;
  final OverlayDialogManager dialogs;
  final bool Function() enabled;
  final bool Function()? sendAllowed;
  final bool Function()? windowsDropEnabled;
  final int Function()? recoveryRound;
  final Future<void> Function(String action, String offer, List<String> paths)
      onAction;
  final Future<CmDropGesture> Function(int startedAt)? checkGesture;
  final Future<FilePickerResult?> Function()? chooseFiles;
  final Future<String?> Function()? chooseDirectory;

  bool _disposed = false;
  String? _folderTag;
  Timer? _folderExpiry;
  final _progress = ValueNotifier<_DropProgress?>(null);
  final _windowsProgress = ValueNotifier<_DropProgress?>(null);

  bool get canReceive => !_disposed && enabled() && !dialogs.hasOpenDialogs.value;
  bool get canSend => canReceive && (sendAllowed?.call() ?? true);

  void send(List<String> paths) => unawaited(_send(paths));
  void pickFiles() => unawaited(_send(null));

  void dispose() {
    _disposed = true;
    _folderExpiry?.cancel();
    for (final slot in [_progress, _windowsProgress]) {
      slot.value = null;
      slot.dispose();
    }
  }

  Future<void> showRemoteSendBar({bool automatic = false}) async {
    if (!canReceive) return;
    _notify(_remoteSendBarTip(automatic));
    if (automatic) return;
    try {
      await onAction('show', '', const []);
    } catch (e) {
      debugPrint('Could not show the remote send bar: $e');
      _notify(_sendBarUnavailable);
    }
  }

  // A legacy drop can propose files, but only a separate local gesture sends them.
  Future<void> showLegacyBar(String tag) async {
    final check = checkGesture;
    if (!canSend || check == null) {
      await _post('unavailable', '', const []);
      return;
    }
    final expiry = Timer(const Duration(minutes: 1), () => dialogs.dismissByTag(tag));
    final target = GlobalKey();
    List<String>? selection;
    late int confirmationStart;
    var checking = false;
    bool active() => !_disposed && dialogs.existing(tag) && enabled() &&
        (sendAllowed?.call() ?? false);
    try {
      await dialogs.show((update, close, context) {
        Future<void> propose(DropDoneDetails event) async {
          if (checking || selection != null || !active()) return;
          final hit = HitTestResult();
          WidgetsBinding.instance.hitTestInView(
              hit, event.globalPosition, View.of(context).viewId);
          final bar = target.currentContext?.findRenderObject();
          if (bar == null || !hit.path.any((entry) => entry.target == bar)) return;
          final paths = event.files.map((file) => file.path).toList();
          if (paths.isEmpty || !paths.every(path.isAbsolute) || paths.any((p) =>
              path.basename(p).isEmpty || path.isAbsolute(path.basename(p)))) return;
          checking = true;
          try {
            final source = await check(DateTime.now().millisecondsSinceEpoch);
            if (source == CmDropGesture.invalid) return;
            if (source == CmDropGesture.remote) {
              await Future<void>.delayed(_gestureMargin + const Duration(milliseconds: 1));
            }
            if (!active()) return;
            // Anchor to first display, not a late button callback or IPC retry.
            confirmationStart = DateTime.now().millisecondsSinceEpoch;
            update(() => selection = paths);
          } catch (e) {
            _failed(e);
          } finally {
            checking = false;
          }
        }

        final files = selection;
        Future<void> approve() async {
          if (checking || files == null || !active()) return;
          checking = true;
          try {
            final gesture = await check(confirmationStart);
            if (!active() || gesture == CmDropGesture.invalid) return;
            close();
            if (gesture == CmDropGesture.local && canSend &&
                WidgetsBinding.instance.lifecycleState == AppLifecycleState.resumed) {
              await _post('send', '', files);
            }
          } catch (e) {
            _failed(e);
          } finally {
            checking = false;
          }
        }

        return CustomAlertDialog(
          title: Text(translate(files == null
              ? 'Local confirmation required' : 'Send files to {$peer}?')),
          content: files == null
              ? DropTarget(
                  onDragDone: propose,
                  child: Listener(
                    key: target,
                    behavior: HitTestBehavior.opaque,
                    child: Container(
                      padding: const EdgeInsets.all(14),
                      decoration: BoxDecoration(
                        color: MyTheme.accent.withOpacity(.1),
                        border: Border.all(color: MyTheme.accent, width: 2),
                        borderRadius: BorderRadius.circular(8),
                      ),
                      child: Text(translate('Drop files to send to {$peer}'),
                          textAlign: TextAlign.center),
                    ),
                  ),
                )
              : Column(
                  mainAxisSize: MainAxisSize.min,
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text('${translate('Total')}: ${files.length}'),
                    for (final file in files) Text(path.basename(file)),
                  ],
                ),
          actions: [
            dialogButton('Cancel', onPressed: close, isOutline: true),
            if (files != null)
              ExcludeFocus(child: dialogButton('Send', onPressed: approve)),
          ],
          onCancel: close,
        );
      }, tag: tag);
    } finally {
      expiry.cancel();
    }
  }

  Future<void> _send(List<String>? paths) async {
    if (!canSend) return;
    final start = DateTime.now().millisecondsSinceEpoch;
    final round = recoveryRound?.call();
    try {
      if (paths == null) {
        if (checkGesture != null &&
            await checkGesture!(start) != CmDropGesture.local) {
          return;
        }
        if (!canSend || round != recoveryRound?.call()) return;
        final files = await (chooseFiles?.call() ??
            FilePicker.platform.pickFiles(
              dialogTitle: translate('Upload files'),
              allowMultiple: true,
              lockParentWindow: true,
            ));
        if (files == null) return;
        paths = files.paths.whereType<String>().toList();
      }
      if (paths.isEmpty || !paths.every(path.isAbsolute)) return;
      if (checkGesture != null &&
          await checkGesture!(start) != CmDropGesture.local) return;
      if (canSend && round == recoveryRound?.call()) {
        await _post('send', '', paths);
      }
    } catch (e) {
      _failed(e);
    }
  }

  Future<void> _post(String action, String offer, List<String> paths) async {
    try {
      await onAction(action, offer, paths);
    } catch (e) {
      _failed(e);
    }
  }

  void _failed(Object error) {
    debugPrint('Session file transfer failed: $error');
    _notify('File transfer failed');
  }

  void _notify(String key, [String folder = '']) {
    if (_disposed) return;
    BotToast.showText(
      text: '${translate(key)} · $peer${folder.isEmpty ? '' : '\n$folder'}',
      duration: Duration(seconds: folder.isEmpty ? 3 : 6),
      onlyOne: true,
      clickClose: true,
    );
  }

  Future<String?> _chooseDirectory() =>
      chooseDirectory?.call() ??
      FilePicker.platform.getDirectoryPath(
        dialogTitle: translate('Choose folder'),
        lockParentWindow: true,
      );

  Future<void> _save(String offer, String tag, int? round) async {
    if (_folderTag == tag) return;
    _folderTag = tag;
    _folderExpiry?.cancel();
    _folderExpiry = null;
    if (!canReceive) {
      await _post('cancel', offer, const []);
      return;
    }

    // A native picker can outlive a cancellation, reconnect or newer offer.
    late final Timer expiry;
    void finish(String? folder) {
      if (_disposed || _folderExpiry != expiry) return;
      expiry.cancel();
      _folderExpiry = null;
      if (round != recoveryRound?.call()) return;
      if (folder != null && path.isAbsolute(folder) && canReceive) {
        unawaited(_post('save', offer, [folder]));
      } else {
        unawaited(_post('cancel', offer, const []));
      }
    }

    expiry = Timer(const Duration(minutes: 2), () => finish(null));
    _folderExpiry = expiry;
    try {
      finish(await _chooseDirectory());
    } catch (e) {
      if (_folderExpiry != expiry) return;
      finish(null);
      _failed(e);
    }
  }

  void updateWindowsFileDrag(
      SessionID sessionId, int offerId, Map<String, dynamic> event) {
    if (_disposed || checkGesture != null) return;
    final tag = '$sessionId-$offerId';
    if (event['state'] == 'end') {
      if (_windowsProgress.value?.tag == tag) _windowsProgress.value = null;
      return;
    }
    _showProgress(_windowsProgress, tag, event, () {
      bind.sessionWindowsFileDrag(
          sessionId: sessionId, offerId: offerId, action: 'cancel',
          x: 0, y: 0, paths: const []);
    });
  }

  void _showProgress(ValueNotifier<_DropProgress?> slot, String tag,
      Map<String, dynamic> event, VoidCallback cancel) {
    final round = recoveryRound?.call();
    final previous = slot.value;
    final update = event['state'] == 'progress';
    if (update && (previous?.tag != tag || previous?.round != round)) return;
    final total = double.tryParse(event['bytes'] ?? '');
    final transferred = double.tryParse(event['transferred'] ?? '');
    final known = event['indeterminate'] != 'true' &&
        total != null && total.isFinite && total > 0 &&
        transferred != null && transferred.isFinite && transferred >= 0;
    slot.value = (
      tag: tag,
      round: round,
      title: update ? previous!.title : event['state'] == 'sending'
          ? 'Sending files…' : 'Receiving files…',
      fraction: known ? (transferred / total).clamp(0.0, 1.0) : null,
      sizes: known ? '${readableFileSize(transferred)} / ${readableFileSize(total)}' : null,
      cancel: cancel,
    );
  }

  // Keep both transfers inside their originating tab, below its modal overlay.
  Widget buildProgress() => SafeArea(
        child: Align(
          alignment: Alignment.bottomRight,
          child: Column(mainAxisSize: MainAxisSize.min, children: [
            _progressCard(_windowsProgress),
            _progressCard(_progress),
          ]),
        ),
      );

  Widget _progressCard(ValueNotifier<_DropProgress?> slot) =>
      ValueListenableBuilder<_DropProgress?>(
        valueListenable: slot,
        builder: (context, item, _) {
          if (item == null || item.round != recoveryRound?.call()) {
            return const SizedBox.shrink();
          }
          return Padding(
            padding: const EdgeInsets.fromLTRB(12, 0, 12, 12),
            child: Material(
              borderRadius: BorderRadius.circular(10),
              elevation: 6,
              child: SizedBox(
                width: 316,
                child: Padding(
                  padding: const EdgeInsets.fromLTRB(14, 10, 6, 10),
                  child: Row(children: [
                    Expanded(
                      child: Column(
                        mainAxisSize: MainAxisSize.min,
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          Text('${translate(item.title)} · $peer',
                              style: Theme.of(context).textTheme.titleSmall,
                              maxLines: 1, overflow: TextOverflow.ellipsis),
                          const SizedBox(height: 8),
                          LinearProgressIndicator(value: item.fraction),
                          if (item.sizes != null) ...[
                            const SizedBox(height: 5),
                            Text(item.sizes!,
                                style: Theme.of(context).textTheme.bodySmall),
                          ],
                        ],
                      ),
                    ),
                    TextButton(
                      onPressed: () {
                        if (_disposed || slot.value?.tag != item.tag ||
                            item.round != recoveryRound?.call() ||
                            dialogs.hasOpenDialogs.value) return;
                        final allowed = slot == _windowsProgress
                            ? windowsDropEnabled ?? enabled : enabled;
                        if (!allowed()) return;
                        // A synchronous cancel can deliver end or detach the tab.
                        slot.value = null;
                        try {
                          item.cancel();
                        } catch (e) {
                          _failed(e);
                        }
                      },
                      child: Text(translate('Cancel')),
                    ),
                  ]),
                ),
              ),
            ),
          );
        },
      );

  void update(Map<String, dynamic> event) {
    if (_disposed) return;
    if (event['state'] == 'unavailable') {
      _notify(_sendBarUnavailable);
      return;
    }
    final offer = event['offer'];
    if (offer is! String) return;
    final round = recoveryRound?.call();
    final tag = 'session-drop-${event['id']}-$round-$offer';
    final controller = checkGesture == null;
    if (event['state'] == 'target_unavailable') {
      if (!controller) return;
      // A refusal before the offer starts owns no progress card.
      if (offer != '0') {
        if (_progress.value?.tag != tag) return;
        _progress.value = null;
      }
      if (canSend) _notify(dropTargetUnavailable);
      return;
    }
    if (!RegExp(r'^[1-9][0-9]*$').hasMatch(offer)) return;
    if (event['state'] != 'offer') {
      if (!controller) dialogs.dismissByTag(tag);
      if (_folderTag == tag) {
        _folderExpiry?.cancel();
        _folderExpiry = null;
      }
      if (_progress.value?.tag == tag &&
          const ['done', 'cancelled', 'error'].contains(event['state'])) {
        _progress.value = null;
      }
      switch (event['state']) {
        case 'sending':
        case 'receiving':
        case 'progress':
          if (controller) {
            _showProgress(_progress, tag, event,
                () => unawaited(_post('cancel', offer, const [])));
          } else if (event['state'] != 'progress') {
            _notify(event['state'] == 'sending' ? 'Sending files…' : 'Receiving files…');
          }
        case 'done':
          _notify('File transfer complete', event['folder'] ?? '');
        case 'cancelled':
          _notify('File transfer cancelled');
        case 'error':
          _notify('File transfer failed');
      }
      return;
    }
    if (controller) {
      unawaited(_save(offer, tag, round));
      return;
    }
    if (dialogs.existing(tag)) return;
    if (!canReceive) {
      unawaited(_post('cancel', offer, const []));
      return;
    }

    final size = readableFileSize(double.parse(event['bytes']));
    bool choosing = false;
    dialogs.show((_, close, context) {
      Future<void> decide(bool accept) async {
        if (choosing || !dialogs.existing(tag)) return;
        final start = DateTime.now().millisecondsSinceEpoch;
        choosing = true;
        try {
          if (checkGesture != null &&
              await checkGesture!(start) != CmDropGesture.local) return;
          if (!dialogs.existing(tag)) return;
          String? folder;
          if (accept && enabled() && round == recoveryRound?.call()) {
            folder = await _chooseDirectory();
            if (folder != null &&
                checkGesture != null &&
                await checkGesture!(start) != CmDropGesture.local) {
              return;
            }
          }
          // A cancellation or disconnect can dismiss the offer while the
          // native picker remains open. Never reuse its result for a new one.
          if (!dialogs.existing(tag)) return;
          close();
          if (round != recoveryRound?.call()) return;
          if (folder != null && path.isAbsolute(folder) && enabled()) {
            await _post('accept', offer, [folder]);
          } else {
            await _post('cancel', offer, const []);
          }
        } catch (e) {
          _failed(e);
        } finally {
          choosing = false;
        }
      }

      return CustomAlertDialog(
        title: Text(translate('Accept files from {$peer}?')),
        content: Column(
          mainAxisSize: MainAxisSize.min,
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Text(event['file'], style: Theme.of(context).textTheme.titleSmall),
            const SizedBox(height: 4),
            Text('${translate('Total')}: ${event['count']} · $size'),
            const SizedBox(height: 12),
            Text(translate(
                'Files will be saved in a new RustDesk folder inside the folder you choose.')),
          ],
        ),
        actions: [
          dialogButton('Decline',
              onPressed: () => decide(false), isOutline: true),
          dialogButton('Accept', onPressed: () => decide(true)),
        ],
        onCancel: () => decide(false),
      );
    }, tag: tag);
  }
}

class SessionDropTarget extends StatefulWidget {
  const SessionDropTarget({
    super.key,
    required this.session,
    this.canvas,
    this.canvasDropAllowed,
    this.isCanvasPoint,
    this.onCanvasDrop,
    this.dragToken,
  });

  final SessionDrop session;
  final Widget? canvas;
  final bool Function()? canvasDropAllowed;
  final bool Function(Offset)? isCanvasPoint;
  final void Function(Offset global, List<String> paths)? onCanvasDrop;
  final String? dragToken;

  @override
  State<SessionDropTarget> createState() => _SessionDropTargetState();
}

class _SessionDropTargetState extends State<SessionDropTarget> {
  bool _over = false;
  String? _deliveredToken;

  bool _hit(Offset position) {
    if (!widget.session.canSend ||
        widget.isCanvasPoint?.call(position) == false) {
      return false;
    }
    // desktop_drop checks bounds only, even behind other tabs and overlays.
    final hit = HitTestResult();
    WidgetsBinding.instance
        .hitTestInView(hit, position, View.of(context).viewId);
    final target = context.findRenderObject();
    return hit.path.any((entry) => entry.target == target);
  }

  void _hover(DropEventDetails event) {
    final over = _hit(event.globalPosition) &&
        widget.canvasDropAllowed?.call() != false;
    if (over != _over) setState(() => _over = over);
  }

  @override
  Widget build(BuildContext context) {
    final session = widget.session;
    final canvas = widget.canvas;
    return DropTarget(
      onDragEntered: _hover,
      onDragUpdated: _hover,
      onDragExited: (_) {
        if (_over) setState(() => _over = false);
      },
      onDragDone: (event) {
        // GTK emits drag-leave before drag-data-received.
        if (!_hit(event.globalPosition)) return;
        final paths = event.files.map((file) => file.path).toList();
        if (canvas == null) {
          final token = widget.dragToken;
          if (token == null || !RegExp(r'^[1-9][0-9]*$').hasMatch(token) ||
              token == _deliveredToken || paths.isEmpty ||
              !paths.every(path.isAbsolute)) return;
          _deliveredToken = token;
          unawaited(session._post('drag', token, paths));
        } else if (widget.canvasDropAllowed?.call() == false) {
          if (paths.isNotEmpty) session._notify(dropTargetUnavailable);
        } else if (widget.onCanvasDrop != null) {
          widget.onCanvasDrop!(event.globalPosition, paths);
        } else {
          session.send(paths);
        }
      },
      child: Listener(
        behavior: canvas == null
            ? HitTestBehavior.opaque
            : HitTestBehavior.deferToChild,
        child: canvas == null
            ? _bar(context, session)
            : DecoratedBox(
                position: DecorationPosition.foreground,
                decoration: BoxDecoration(
                  border: _over
                      ? Border.all(color: MyTheme.accent, width: 3)
                      : null,
                ),
                child: canvas,
              ),
      ),
    );
  }

  Widget _bar(BuildContext context, SessionDrop session) {
    final scheme = Theme.of(context).colorScheme;
    final label = translate('Drop files to send to {${session.peer}}');
    return AnimatedContainer(
      duration: const Duration(milliseconds: 100),
      padding: const EdgeInsets.symmetric(horizontal: 14),
      decoration: BoxDecoration(
        color: _over ? MyTheme.accent : MyTheme.accent.withOpacity(.10),
        border: Border.all(color: MyTheme.accent, width: 2),
        borderRadius: BorderRadius.circular(8),
      ),
      child: Row(mainAxisAlignment: MainAxisAlignment.center, children: [
        Icon(Icons.upload_file_rounded,
            size: 26, color: _over ? Colors.white : MyTheme.accent),
        const SizedBox(width: 10),
        Flexible(
          child: Text(label,
              maxLines: 2,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(
                  color: _over ? Colors.white : scheme.onSurface,
                  fontSize: 14,
                  fontWeight: FontWeight.w600)),
        ),
      ]),
    );
  }
}
