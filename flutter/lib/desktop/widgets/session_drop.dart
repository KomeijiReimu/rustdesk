import 'dart:async';
import 'dart:io' show FileSystemException, OSError;

import 'package:bot_toast/bot_toast.dart';
import 'package:desktop_drop/desktop_drop.dart';
import 'package:file_picker/file_picker.dart';
import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart' show PlatformException;
import 'package:path/path.dart' as path;

import '../../common.dart';
import '../../models/platform_model.dart';

enum CmDropGesture { invalid, remote, local }

const _gestureMargin = Duration(milliseconds: 120);
const _transferBusy = 'A file transfer is already in progress.';
const _sendBarUnavailable = 'The remote send bar is unavailable. Check file permissions or use File Transfer.';
const dropTargetUnavailable = 'This location does not accept file drops.';

String remoteSendBarTooltip(Map<String, dynamic> additions) =>
    additions['session_drop_explicit'] == true
        ? 'Get files from the remote computer'
        : 'Open file transfer. This session may not support dropping files into a specific folder.';

String _transferError(Map<String, dynamic> event, {bool remoteSource = false}) {
  final state = event['state'];
  final stage = event['stage'];
  final reason = event['reason'];
  if (state == 'interrupted') return 'The connection was interrupted. Transfer the files again.';
  if (state == 'permission_revoked') return 'File transfer permission was revoked.';
  if (reason == 'resource') return 'Too many files to save at once. Transfer them in smaller batches.';
  if (stage == 'protocol') return 'The file transfer could not be verified.';
  if (state == 'source_error' || stage == 'open' || stage == 'read') {
    return switch (reason) {
      'busy' => 'The file is in use. Close it and try again.',
      'permission' => 'You do not have permission to read this file.',
      'unsupported' || 'invalid' => 'This file or folder cannot be transferred.',
      _ => remoteSource ? 'Could not read the remote file.' : 'Could not read the file.',
    };
  }
  if (stage == 'verify') return 'The saved files could not be verified.';
  if (state == 'save_error' || state == 'save_retry' ||
      const ['target', 'create', 'write', 'sync'].contains(stage)) {
    return switch (reason) {
      'busy' => 'The destination is in use.',
      'no_space' => 'There is not enough space to save the files.',
      'unsupported' || 'invalid' => 'Files cannot be saved in this location.',
      _ when state == 'save_retry' => 'Cannot write to this folder. Choose another location.',
      'permission' => 'You do not have permission to save files here.',
      _ when stage == 'create' => 'Could not create the file or folder.',
      _ when stage == 'sync' => 'Could not finish saving the files.',
      _ => 'Could not write the file.',
    };
  }
  return 'File transfer failed';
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

typedef _DropPrompt = ({
  int? round,
  String message,
  String action,
  VoidCallback? proceed,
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
    this.openFileTransfer,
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
  final VoidCallback? openFileTransfer;

  bool _disposed = false;
  Timer? _requestExpiry;
  ({String tag, String offer, int? round})? _folder;
  Timer? _folderExpiry;
  bool _saveSubmitted = false;
  final _prompt = ValueNotifier<_DropPrompt?>(null);
  final _progress = ValueNotifier<_DropProgress?>(null);
  final _windowsProgress = ValueNotifier<_DropProgress?>(null);

  bool get canReceive => !_disposed && enabled() && !dialogs.hasOpenDialogs.value;
  bool get canSend => canReceive && (sendAllowed?.call() ?? true);

  void send(List<String> paths) => unawaited(_send(paths));
  void pickFiles() => unawaited(_send(null));

  void dispose() {
    dismissRemoteSendBar();
    _disposed = true;
    _folderExpiry?.cancel();
    _prompt.value = null;
    _prompt.dispose();
    for (final slot in [_progress, _windowsProgress]) {
      slot.value = null;
      slot.dispose();
    }
  }

  // Native desktop drops also use canSend, but have a separate transfer slot.
  bool _warnIfBusy(int? round) {
    final progress = _progress.value;
    if ((progress != null && progress.round == round) ||
        (_folder?.round == round && (_folderExpiry != null || _saveSubmitted))) {
      _notify(_transferBusy);
      return true;
    }
    return false;
  }

  Future<void> showRemoteSendBar(Map<String, dynamic> additions) async {
    if (!canReceive) return;
    if (additions['session_drop_explicit'] != true) {
      openFileTransfer?.call();
      return;
    }
    if (_requestExpiry != null || _warnIfBusy(recoveryRound?.call())) return;
    final expiry = _requestExpiry = Timer(const Duration(seconds: 120), () {
      dismissRemoteSendBar();
      _notify('The file request expired.');
    });
    _prompt.value = (
      round: recoveryRound?.call(),
      message: 'Drag files or folders to the drop area on the remote desktop.',
      action: 'Open file transfer',
      proceed: openFileTransfer == null ? null : () {
        dismissRemoteSendBar();
        openFileTransfer!();
      },
      cancel: dismissRemoteSendBar,
    );
    try {
      await onAction('show', '', const []);
    } catch (_) {
      if (_requestExpiry != expiry) return;
      _finishRequest();
      _notify(_sendBarUnavailable);
    }
  }

  void checkRemoteSendBar() {
    if (_requestExpiry != null &&
        (!canReceive || _prompt.value?.round != recoveryRound?.call())) {
      dismissRemoteSendBar();
    }
    final folder = _folder;
    if (folder == null) return;
    if (folder.round != recoveryRound?.call()) {
      _finishFolder();
    } else if (_folderExpiry != null && !enabled()) {
      // A pending picker can be cancelled, but a submitted save belongs to
      // the transfer, even when the user switches to another tab.
      _finishFolder();
      unawaited(_post('cancel', folder.offer, const []));
    }
  }

  void _finishRequest() {
    if (_requestExpiry == null) return;
    _requestExpiry!.cancel();
    _requestExpiry = null;
    _prompt.value = null;
  }

  void dismissRemoteSendBar() {
    if (_requestExpiry == null) return;
    _finishRequest();
    unawaited(_post('dismiss', '', const []));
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
    bool ready() =>
        canSend && round == recoveryRound?.call() && !_warnIfBusy(round);
    try {
      if (paths == null) {
        if (checkGesture != null &&
            await checkGesture!(start) != CmDropGesture.local) {
          return;
        }
        if (!ready()) return;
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
      if (ready()) {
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
    debugPrint('Session file transfer failed: ${error.runtimeType}');
    _notify('File transfer failed');
  }

  void _notify(String key) {
    if (_disposed) return;
    BotToast.showText(
      text: translate(key),
      duration: const Duration(seconds: 3),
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

  void _finishFolder() {
    _saveSubmitted = false;
    if (_folderExpiry == null) return;
    _folderExpiry!.cancel();
    _folderExpiry = null;
    _prompt.value = null;
  }

  void _save(String offer, String tag, int? round, {String? retry}) {
    if (retry == null ? _folder?.tag == tag : _folder?.tag != tag || !_saveSubmitted) return;
    _finishFolder();
    _folder = (tag: tag, offer: offer, round: round);
    if (!canReceive) {
      unawaited(_post('cancel', offer, const []));
      return;
    }

    // A native picker can outlive a cancellation, reconnect or newer offer.
    late final Timer expiry;
    bool active() => !_disposed && _folderExpiry == expiry;

    Future<void> submit(String folder) async {
      _saveSubmitted = true;
      try {
        await onAction('save', offer, [folder]);
      } catch (_) {
        if (_disposed || round != recoveryRound?.call()) return;
        _save(offer, tag, round, retry: 'Could not start saving the files. Try again.');
      }
    }

    void finish(String? folder) {
      if (!active()) return;
      _finishFolder();
      if (round != recoveryRound?.call()) return;
      if (folder != null && path.isAbsolute(folder) && canReceive) {
        unawaited(submit(folder));
      } else {
        unawaited(_post('cancel', offer, const []));
      }
    }

    void prompt(String message, String action, VoidCallback pick) {
      if (!active()) return;
      if (round != recoveryRound?.call() || !canReceive) {
        finish(null);
        return;
      }
      _prompt.value = (round: round, message: message, action: action,
          proceed: pick, cancel: () => finish(null));
    }

    Future<void> pick() async {
      if (!active()) return;
      _prompt.value = null;
      final watch = Stopwatch()..start();
      debugPrint('Session drop operation=$offer direction=receive stage=picker');
      try {
        final folder = await _chooseDirectory();
        if (!active()) return;
        debugPrint('Session drop operation=$offer direction=receive stage=picker '
            'state=${folder == null ? 'cancelled' : 'selected'} elapsed_ms=${watch.elapsedMilliseconds}');
        finish(folder);
      } catch (error) {
        if (!active()) return;
        final code = switch (error) {
          PlatformException() => int.tryParse(error.code),
          FileSystemException() => error.osError?.errorCode,
          OSError() => error.errorCode,
          _ => null,
        };
        debugPrint('Session drop operation=$offer direction=receive stage=picker '
            'state=error os=$code elapsed_ms=${watch.elapsedMilliseconds}');
        prompt('Could not open the save dialog.', 'Retry', pick);
      }
    }

    expiry = Timer(const Duration(minutes: 2), () {
      finish(null);
      if (round == recoveryRound?.call()) _notify('The file request expired.');
    });
    _folderExpiry = expiry;
    if (retry == null) {
      unawaited(pick());
    } else {
      prompt(retry, 'Choose another folder', pick);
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
            _promptCard(),
          ]),
        ),
      );

  Widget _promptCard() => ValueListenableBuilder<_DropPrompt?>(
        valueListenable: _prompt,
        builder: (context, item, _) {
          if (item == null || item.round != recoveryRound?.call()) {
            return const SizedBox.shrink();
          }
          bool current() => !_disposed && _prompt.value == item &&
              item.round == recoveryRound?.call() && canReceive;
          return Padding(
            padding: const EdgeInsets.fromLTRB(12, 0, 12, 12),
            child: Material(
              borderRadius: BorderRadius.circular(10),
              elevation: 6,
              child: Container(
                width: 316,
                padding: const EdgeInsets.fromLTRB(14, 12, 14, 6),
                child: Column(
                  mainAxisSize: MainAxisSize.min,
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: [
                    Semantics(liveRegion: true, child: Text(translate(item.message))),
                    const SizedBox(height: 6),
                    Wrap(alignment: WrapAlignment.end, spacing: 8, children: [
                      TextButton(
                        onPressed: () { if (current()) item.cancel(); },
                        child: Text(translate('Cancel')),
                      ),
                      if (item.proceed != null)
                        TextButton(
                          onPressed: () { if (current()) item.proceed!(); },
                          child: Text(translate(item.action)),
                        ),
                    ]),
                  ],
                ),
              ),
            ),
          );
        },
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
                          Text(translate(item.title),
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
    final state = event['state'];
    if (state == 'busy') {
      if (event['offer'] == '0') _notify(_transferBusy);
      return;
    }
    if (state == 'unavailable') {
      if (_requestExpiry != null) {
        _finishRequest();
        _notify(_sendBarUnavailable);
      }
      return;
    }
    final offer = event['offer'];
    if (offer is! String) return;
    final round = recoveryRound?.call();
    final tag = 'session-drop-${event['id']}-$round-$offer';
    final controller = checkGesture == null;
    if (state == 'target_unavailable') {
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
    if (state == 'save_retry') {
      if (controller) _save(offer, tag, round, retry: _transferError(event));
      return;
    }
    final remoteSource = controller && (_requestExpiry != null || _folder?.tag == tag ||
        (_progress.value?.tag == tag && _progress.value?.title == 'Receiving files…'));
    // The remote source can fail to open before there is a manifest or picker.
    if (state == 'offer' || state == 'source_error' ||
        state == 'interrupted' || state == 'permission_revoked') {
      _finishRequest();
    }
    if (state != 'offer') {
      if (!controller) dialogs.dismissByTag(tag);
      final terminal = const ['done', 'cancelled', 'source_error', 'save_error',
          'error', 'interrupted', 'permission_revoked'].contains(state);
      if (_folder?.tag == tag && (terminal || state == 'receiving')) _finishFolder();
      if (terminal && _progress.value?.tag == tag) _progress.value = null;
      switch (state) {
        case 'sending':
        case 'receiving':
        case 'progress':
          if (controller) {
            _showProgress(_progress, tag, event,
                () => unawaited(_post('cancel', offer, const [])));
          } else if (state != 'progress') {
            _notify(state == 'sending' ? 'Sending files…' : 'Receiving files…');
          }
        case 'done':
          _notify('File transfer complete');
        case 'cancelled':
          _notify('File transfer cancelled');
        case 'source_error':
        case 'save_error':
        case 'interrupted':
        case 'permission_revoked':
        case 'error':
          _notify(_transferError(event, remoteSource: remoteSource));
      }
      return;
    }
    if (controller) {
      _save(offer, tag, round);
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
            Text(path.Context(style: path.Style.windows).basename(event['file']),
                style: Theme.of(context).textTheme.titleSmall),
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
    required this.canvas,
    this.canvasDropAllowed,
    this.isCanvasPoint,
    this.onCanvasDrop,
  });

  final SessionDrop session;
  final Widget canvas;
  final bool Function()? canvasDropAllowed;
  final bool Function(Offset)? isCanvasPoint;
  final void Function(Offset global, List<String> paths)? onCanvasDrop;

  @override
  State<SessionDropTarget> createState() => _SessionDropTargetState();
}

class _SessionDropTargetState extends State<SessionDropTarget> {
  bool _over = false;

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
        if (widget.canvasDropAllowed?.call() == false) {
          if (paths.isNotEmpty) session._notify(dropTargetUnavailable);
        } else if (widget.onCanvasDrop != null) {
          widget.onCanvasDrop!(event.globalPosition, paths);
        } else {
          session.send(paths);
        }
      },
      child: Listener(
        behavior: HitTestBehavior.deferToChild,
        child: DecoratedBox(
          position: DecorationPosition.foreground,
          decoration: BoxDecoration(
            border: _over ? Border.all(color: MyTheme.accent, width: 3) : null,
          ),
          child: canvas,
        ),
      ),
    );
  }
}
