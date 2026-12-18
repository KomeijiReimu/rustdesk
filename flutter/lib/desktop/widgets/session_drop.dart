import 'dart:async';

import 'package:bot_toast/bot_toast.dart';
import 'package:desktop_drop/desktop_drop.dart';
import 'package:file_picker/file_picker.dart';
import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:path/path.dart' as path;
import 'package:uuid/uuid.dart';

import '../../common.dart';
import '../../models/platform_model.dart';

enum CmDropGesture { invalid, remote, local }

const _gestureMargin = Duration(milliseconds: 120);
const remoteSendBarTip =
    'Drop files on the send bar in the remote connection manager. Someone there must confirm. If no one is there, use File Transfer instead.';
const _sendBarUnavailable =
    'The remote send bar is unavailable. Check file permissions or use File Transfer.';
const _confirmLocally =
    'Confirm on this computer. Remote clicks cannot send files.';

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

/// Bound to one remote page or one CM connection, including while a native
/// picker or the CM's local-click check is pending.
class SessionDrop {
  SessionDrop({
    required this.peer,
    required this.dialogs,
    required this.enabled,
    required this.onAction,
    this.sendAllowed,
    this.recoveryRound,
    this.checkGesture,
    this.chooseFiles,
    this.chooseDirectory,
  });

  final String peer;
  final OverlayDialogManager dialogs;
  final bool Function() enabled;
  final bool Function()? sendAllowed;
  final int Function()? recoveryRound;
  final Future<void> Function(String action, String offer, List<String> paths)
      onAction;
  final Future<CmDropGesture> Function(int startedAt)? checkGesture;
  final Future<FilePickerResult?> Function()? chooseFiles;
  final Future<String?> Function()? chooseDirectory;

  bool get canReceive => enabled() && !dialogs.hasOpenDialogs.value;
  bool get canSend => canReceive && (sendAllowed?.call() ?? true);

  void send(List<String> paths) => unawaited(_send(paths));
  void pickFiles() => unawaited(_send(null));

  void explainLocalConfirmation() {
    if (canSend) _notify(_confirmLocally);
  }

  Future<void> showRemoteSendBar() async {
    if (!canReceive) return;
    _notify(remoteSendBarTip);
    try {
      await onAction('show', '', const []);
    } catch (e) {
      debugPrint('Could not show the remote send bar: $e');
      _notify(_sendBarUnavailable);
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
          if (round == recoveryRound?.call()) explainLocalConfirmation();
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
    BotToast.showText(
      text: '${translate(key)} · $peer${folder.isEmpty ? '' : '\n$folder'}',
      duration:
          Duration(seconds: folder.isEmpty && key != remoteSendBarTip ? 3 : 6),
      onlyOne: true,
      clickClose: true,
    );
  }

  void update(Map<String, dynamic> event) {
    if (event['state'] == 'unavailable') {
      _notify(_sendBarUnavailable);
      return;
    }
    final String offer = event['offer'];
    final round = recoveryRound?.call();
    final tag = 'session-drop-${event['id']}-$round-$offer';
    if (event['state'] != 'offer') {
      dialogs.dismissByTag(tag);
      switch (event['state']) {
        case 'sending':
          _notify('Sending files…');
        case 'receiving':
          _notify('Receiving files…');
        case 'done':
          _notify('File transfer complete', event['folder'] ?? '');
        case 'cancelled':
          _notify('File transfer cancelled');
        case 'error':
          _notify('File transfer failed');
      }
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
            folder = await (chooseDirectory?.call() ??
                FilePicker.platform.getDirectoryPath(
                  dialogTitle: translate('Choose folder'),
                  lockParentWindow: true,
                ));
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
    this.isCanvasPoint,
    this.blockedPage,
    this.checkProposal,
  });

  final SessionDrop session;
  final Widget? canvas;
  final bool Function(Offset)? isCanvasPoint;
  final RenderObject? Function()? blockedPage;
  final Future<CmDropGesture> Function(int startedAt)? checkProposal;

  @override
  State<SessionDropTarget> createState() => _SessionDropTargetState();
}

class _SessionDropTargetState extends State<SessionDropTarget> {
  bool _over = false;
  String? _requestTag;

  @override
  void dispose() {
    final tag = _requestTag;
    if (tag != null) widget.session.dialogs.dismissByTag(tag);
    super.dispose();
  }

  // A native drop on the CM may come from the remote mouse. It can request
  // consent but never substitutes for a separate local click on Send.
  Future<void> _requestDrop(List<String> paths) async {
    final session = widget.session;
    final check = session.checkGesture;
    if (_requestTag != null ||
        check == null ||
        paths.isEmpty ||
        !paths.every(path.isAbsolute)) return;
    final names = paths.map(path.basename).toList();
    if (names.any((name) => name.isEmpty || path.isAbsolute(name))) return;

    final tag = _requestTag = 'cm-drop-${const Uuid().v4()}';
    final dialogs = session.dialogs;
    Timer? expiry;
    try {
      final source = await (widget.checkProposal ?? check)(
          DateTime.now().millisecondsSinceEpoch);
      if (source == CmDropGesture.invalid) return;
      if (source == CmDropGesture.remote) {
        // The release that requested consent is not a click on the dialog.
        // Let it clear the guard *before* displaying a fresh Send button.
        await Future<void>.delayed(
            _gestureMargin + const Duration(milliseconds: 1));
      }
      if (!mounted || !session.canSend) return;

      // A late button callback or an IPC retry must not age remote input out
      // of this confirmation's guard interval.
      final confirmationStart = DateTime.now().millisecondsSinceEpoch;
      var checking = false;
      expiry =
          Timer(const Duration(minutes: 1), () => dialogs.dismissByTag(tag));
      await dialogs.show((_, close, context) {
        Future<void> approve() async {
          if (checking || !dialogs.existing(tag)) return;
          checking = true;
          try {
            final gesture = await check(confirmationStart);
            if (gesture == CmDropGesture.invalid || !dialogs.existing(tag)) {
              return;
            }
            close();
            if (gesture == CmDropGesture.remote) {
              session._notify(
                  'Remote input detected. Stop using the remote mouse, then try again on this computer.');
              return;
            }
            if (gesture == CmDropGesture.local &&
                mounted &&
                session.canSend &&
                WidgetsBinding.instance.lifecycleState ==
                    AppLifecycleState.resumed) {
              await session._post('send', '', paths);
            }
          } catch (e) {
            session._failed(e);
          } finally {
            checking = false;
          }
        }

        return CustomAlertDialog(
          title: Text(translate('Send files to {${session.peer}}?')),
          content: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(translate(_confirmLocally)),
              const SizedBox(height: 8),
              Text('${translate('Total')}: ${names.length}',
                  style: Theme.of(context).textTheme.titleSmall),
              for (final name in names)
                Padding(
                    padding: const EdgeInsets.only(top: 8), child: Text(name)),
            ],
          ),
          actions: [
            dialogButton('Cancel', onPressed: close, isOutline: true),
            ExcludeFocus(child: dialogButton('Send', onPressed: approve)),
          ],
          onCancel: close,
        );
      }, tag: tag);
    } catch (e) {
      session._failed(e);
    } finally {
      expiry?.cancel();
      _requestTag = null;
    }
  }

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
    if (hit.path.any((entry) => entry.target == target)) return true;
    // desktop_drop already restricts events to the bar's bounds. A remote
    // drag can hit the CM's pointer guard instead of the bar, but not a modal
    // or another window surface. Only a proposal can use this exception.
    final guard = widget.canvas == null ? widget.blockedPage?.call() : null;
    return guard != null && hit.path.any((entry) => entry.target == guard);
  }

  void _hover(DropEventDetails event) {
    final over = _hit(event.globalPosition);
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
          unawaited(_requestDrop(paths));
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
    final consent = translate('Local confirmation required');
    return Tooltip(
      message: '${translate('Upload files')}…\n$consent',
      child: OutlinedButton(
        style: OutlinedButton.styleFrom(
          minimumSize: const Size.fromHeight(44),
          visualDensity: VisualDensity.standard,
          textStyle: const TextStyle(fontSize: 13, fontWeight: FontWeight.w500),
          padding: const EdgeInsets.symmetric(horizontal: 8),
          tapTargetSize: MaterialTapTargetSize.shrinkWrap,
          backgroundColor:
              _over ? MyTheme.accent : MyTheme.accent.withOpacity(.08),
          foregroundColor: _over ? Colors.white : scheme.onSurface,
          side: BorderSide(color: _over ? MyTheme.accent : MyTheme.accent50),
          shape:
              RoundedRectangleBorder(borderRadius: BorderRadius.circular(10)),
        ),
        onPressed: session.pickFiles,
        child: Row(
          mainAxisAlignment: MainAxisAlignment.center,
          children: [
            const Icon(Icons.upload_file_rounded, size: 20),
            const SizedBox(width: 8),
            Flexible(
              child: Column(
                mainAxisSize: MainAxisSize.min,
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(label, maxLines: 2, overflow: TextOverflow.ellipsis),
                  Text(consent,
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: TextStyle(
                          fontSize: 11,
                          color: _over ? Colors.white : scheme.onSurfaceVariant)),
                ],
              ),
            ),
          ],
        ),
      ),
    );
  }
}
