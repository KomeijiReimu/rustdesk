import 'dart:async';
import 'dart:io';
import 'dart:math';
import 'dart:typed_data' show BytesBuilder;
import 'dart:ui' as ui;

import 'package:file_picker/file_picker.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:image/image.dart' as img;
import 'package:image_picker/image_picker.dart';
import 'package:path/path.dart' as path;
import 'package:path_provider/path_provider.dart';
import 'package:uuid/uuid.dart';

import '../../common.dart';
import '../../consts.dart';
import '../../models/model.dart';
import '../../models/platform_model.dart';
import '../../native/win32.dart' if (dart.library.html) '../../web/win32.dart';
import '../shared_state.dart';

const _maxSide = 4096;
const _maxJpegBytes = 4 * 1024 * 1024;
const _openError = 'Could not open the image.';
const _applyError = 'Could not apply the privacy screen image.';

const kPrivacyModeImplLinux = 'privacy_mode_impl_linux';

bool isPrivacyScreenImageImpl(Object? key) =>
    key == kPrivacyModeImplMag ||
    key == kPrivacyModeImplExcludeFromCapture ||
    key == kPrivacyModeImplLinux;

bool supportsPrivacyScreenImage(List<dynamic> impls) => impls.any(
    (impl) => impl is List && impl.isNotEmpty && isPrivacyScreenImageImpl(impl.first));

bool canSetPrivacyScreenImage(FFI ffi, {bool restoring = false}) {
  final model = ffi.ffiModel;
  return !isWeb &&
      !ffi.closed &&
      ffi.id.isNotEmpty &&
      ffi.connType == ConnType.defaultConn &&
      model.pi.features.privacyMode &&
      model.pi.platformAdditions['privacy_screen_image'] == true &&
      // A confirmed restore can precede the first frame, while interactive
      // input is still blocked. Never override an actual permission denial.
      model.permissions['keyboard'] != false &&
      (model.keyboard || (restoring && model.recovery.phase == 'image')) &&
      !model.viewOnly &&
      model.permissions['privacy_mode'] != false &&
      model.permissions['file'] != false;
}

// The first byte of the saved file and wire payload is the fit index.
enum PrivacyScreenFit {
  cover('Cover', BoxFit.cover),
  contain('Contain', BoxFit.contain),
  stretch('Stretch', BoxFit.fill);

  const PrivacyScreenFit(this.label, this.boxFit);
  final String label;
  final BoxFit boxFit;
}

class PrivacyScreenImage {
  final Uint8List data;
  late final Uint8List jpeg = Uint8List.sublistView(data, 1);
  PrivacyScreenFit get fit => PrivacyScreenFit.values[data.first];
  set fit(PrivacyScreenFit value) => data[0] = value.index;

  PrivacyScreenImage.fromData(this.data) {
    if (data.length < 5 ||
        data.length > _maxJpegBytes + 1 ||
        data.first >= PrivacyScreenFit.values.length ||
        data[1] != 0xff ||
        data[2] != 0xd8 ||
        data[data.length - 2] != 0xff ||
        data.last != 0xd9) {
      throw const FormatException(_openError);
    }
  }

  // Files and previews, unlike picked images, must already be normalized.
  static Future<PrivacyScreenImage> _checked(Uint8List data) async {
    final image = PrivacyScreenImage.fromData(data);
    final buffer = await ui.ImmutableBuffer.fromUint8List(image.jpeg);
    ui.ImageDescriptor? descriptor;
    ui.Codec? codec;
    try {
      descriptor = await ui.ImageDescriptor.encoded(buffer);
      if (descriptor.width > _maxSide || descriptor.height > _maxSide) {
        throw const FormatException(_openError);
      }
      // A readable header alone doesn't make a usable override.
      codec = await descriptor.instantiateCodec(targetWidth: 1, targetHeight: 1);
      (await codec.getNextFrame()).image.dispose();
      return image;
    } finally {
      codec?.dispose();
      descriptor?.dispose();
      buffer.dispose();
    }
  }

  static Future<PrivacyScreenImage> prepare(ui.ImmutableBuffer source) async {
    final codec = await ui.instantiateImageCodecWithSize(source,
        getTargetSize: (width, height) {
      final scale = min(1.0, _maxSide / max(width, height));
      return ui.TargetImageSize(
          width: max(1, (width * scale).round()),
          height: max(1, (height * scale).round()));
    });
    late final ui.Image frame;
    try {
      frame = (await codec.getNextFrame()).image;
    } finally {
      codec.dispose();
    }
    try {
      final rgba = await frame.toByteData(format: ui.ImageByteFormat.rawRgba);
      if (rgba == null) throw const FormatException(_openError);
      return compute(_encode, (frame.width, frame.height, rgba));
    } finally {
      frame.dispose();
    }
  }

  static PrivacyScreenImage _encode((int, int, ByteData) frame) {
    final (width, height, rgba) = frame;
    // rawRgba is premultiplied. Drop alpha without blending a second time,
    // and only carry fresh RGB pixels (never source metadata) into the JPEG.
    var image = img.Image(width: width, height: height);
    final src = Uint8List.sublistView(rgba);
    final rgb = image.buffer.asUint8List();
    for (int i = 0, j = 0; i < src.length; i += 4) {
      rgb[j++] = src[i];
      rgb[j++] = src[i + 1];
      rgb[j++] = src[i + 2];
    }
    // Animated codecs may return the original first frame despite a target size.
    var scale = min(1.0, _maxSide / max(width, height));
    while (true) {
      if (scale < 1) {
        image = img.copyResize(image,
            width: max(1, (image.width * scale).round()),
            height: max(1, (image.height * scale).round()),
            interpolation: img.Interpolation.average);
      }
      final jpeg =
          img.encodeJpg(image, quality: 88, chroma: img.JpegChroma.yuv420);
      if (jpeg.length <= _maxJpegBytes) {
        return PrivacyScreenImage.fromData(
            Uint8List(jpeg.length + 1)..setAll(1, jpeg));
      }
      scale = 0.9 * sqrt(_maxJpegBytes / jpeg.length);
    }
  }
}

Future<void> _checkLinuxEntry(String name, FileSystemEntityType expected) async {
  final type = await FileSystemEntity.type(name, followLinks: false);
  if (type == FileSystemEntityType.notFound) return;
  // Never read or publish a preview through a link or a group/other-writable path.
  if (type != expected || (await FileStat.stat(name)).mode & 0x12 != 0) {
    throw FileSystemException('Unsafe privacy screen path', name);
  }
}

Future<File> linuxPrivacyScreenFile(String? home,
    {bool createDirectory = false}) async {
  if (home == null || !path.isAbsolute(home) || path.split(home).contains('..')) {
    throw const FileSystemException('HOME unavailable');
  }
  var directory = home;
  await _checkLinuxEntry(directory, FileSystemEntityType.directory);
  for (final part in const ['.local', 'share', 'RustDesk']) {
    directory = path.join(directory, part);
    if (createDirectory) await Directory(directory).create();
    await _checkLinuxEntry(directory, FileSystemEntityType.directory);
  }
  final file = File(path.join(directory, 'privacy-screen.bin'));
  await _checkLinuxEntry(file.path, FileSystemEntityType.file);
  return file;
}

Future<File> _imageFile(String? peerId, {bool createDirectory = false}) async {
  if (peerId == null) {
    if (isLinux) {
      return linuxPrivacyScreenFile(Platform.environment['HOME'],
          createDirectory: createDirectory);
    }
    final root = getWindowsLocalAppData_();
    if (root == null || !path.isAbsolute(root)) {
      throw const FileSystemException('LocalAppData unavailable');
    }
    return File(path.join(root, 'RustDesk', 'privacy-screen.bin'));
  }
  final support = await getApplicationSupportDirectory();
  final name = const Uuid().v5(Uuid.NAMESPACE_URL, Uri.encodeComponent(peerId));
  return File(path.join(support.path, 'privacy-screens', '$name.bin'));
}

Future<PrivacyScreenImage?> _readImage(String? peerId) async {
  final file = await _imageFile(peerId);
  if (!await file.exists()) return null;
  final data = BytesBuilder(copy: false);
  await for (final chunk in file.openRead(0, _maxJpegBytes + 2)) {
    data.add(chunk);
  }
  return PrivacyScreenImage._checked(data.takeBytes());
}

Future<void> _saveImage(String? peerId, PrivacyScreenImage? image) async {
  final file = await _imageFile(peerId, createDirectory: image != null);
  if (image == null) {
    if (await file.exists()) await file.delete();
    return;
  }
  final linuxHost = peerId == null && isLinux;
  if (!linuxHost) await file.parent.create(recursive: true);
  final pending = File('${file.path}.${const Uuid().v4()}.tmp');
  if (linuxHost) await pending.create(exclusive: true);
  try {
    if (linuxHost) await _checkLinuxEntry(pending.path, FileSystemEntityType.file);
    await pending.writeAsBytes(image.data, flush: true);
    await pending.rename(file.path);
  } finally {
    if (await pending.exists()) await pending.delete();
  }
}

// Mobile reuses the FFI and session ID. PeerInfo is replaced on close.
class _PrivacySession {
  final FFI ffi;
  final SessionID sessionId;
  final String id;
  final PeerInfo peer;
  final int? round;

  _PrivacySession(this.ffi, [String? peerId])
      : sessionId = ffi.sessionId,
        id = peerId ?? ffi.id,
        peer = ffi.ffiModel.pi,
        // Only the startup hint can precede the first connection round.
        round = peerId != null && ffi.ffiModel.recovery.round == 0
            ? null
            : ffi.ffiModel.recovery.round;

  bool get current =>
      !ffi.closed &&
      ffi.id == id &&
      ffi.sessionId == sessionId &&
      identical(ffi.ffiModel.pi, peer) &&
      (round == null || ffi.ffiModel.recovery.round == round);

  bool get canEdit => current && canSetPrivacyScreenImage(ffi);

  bool get canPreview =>
      canEdit &&
      (peer.platform == kPeerPlatformWindows || peer.platform == kPeerPlatformLinux) &&
      peer.platformAdditions['privacy_screen_preview'] == true &&
      peer.isSet.value &&
      !ffi.ffiModel.waitForFirstImage.value &&
      ffi.ffiModel.secure == true;

  Future<void> updateImageHint({bool? saved}) async {
    try {
      if (saved == null) {
        if (await _readImage(id) == null) return;
        saved = true;
      }
      if (!current) return;
      await bind.sessionSetFlutterOption(
          sessionId: sessionId,
          k: 'privacy-screen-image-saved',
          v: saved ? 'Y' : '');
    } catch (e) {
      debugPrint('Privacy screen image hint unavailable: $e');
    }
  }

  Future<void> apply(PrivacyScreenImage? image, {bool restoring = false}) async {
    if (!current || !canSetPrivacyScreenImage(ffi, restoring: restoring)) {
      throw StateError(_applyError);
    }
    if (!isPrivacyScreenImageImpl(PrivacyModeState.find(id).value)) {
      return;
    }
    final error = await bind
        .sessionSetPrivacyScreenImage(
            sessionId: sessionId, data: image?.data ?? Uint8List(0))
        .first
        .timeout(const Duration(seconds: 35));
    if (error.isNotEmpty || !current) throw StateError(_applyError);
  }
}

// Probe in parallel with connection setup. A late hint leaves normal restore intact.
Future<void> preparePrivacyScreenImage(FFI ffi, String peerId) =>
    _PrivacySession(ffi, peerId).updateImageHint();

Future<void> restorePrivacyScreenImage(FFI ffi, String peerId) async {
  if (ffi.id != peerId || !canSetPrivacyScreenImage(ffi, restoring: true)) return;
  final session = _PrivacySession(ffi);
  var failure = _openError;
  try {
    final saved = await _readImage(peerId);
    if (saved == null || !session.current) return;
    failure = _applyError;
    await session.apply(saved, restoring: true);
  } catch (e) {
    if (session.current) showToast(translate(failure));
  }
}

void showPrivacyScreenImageDialog({FFI? ffi}) {
  if (ffi != null && !canSetPrivacyScreenImage(ffi)) {
    showToast(translate('Not available'));
    return;
  }
  final session = ffi == null ? null : _PrivacySession(ffi);
  (ffi ?? gFFI).dialogManager.show<void>(
      (_, close, __) => CustomAlertDialog(
          title: Text(translate('Privacy screen image')),
          content: _PrivacyScreenEditor(session: session, close: close),
          onCancel: close),
      backDismiss: true);
}

enum _Source { saved, file, gallery }

class _PrivacyScreenEditor extends StatefulWidget {
  final _PrivacySession? session;
  final VoidCallback close;

  const _PrivacyScreenEditor({required this.session, required this.close});

  @override
  State<_PrivacyScreenEditor> createState() => _PrivacyScreenEditorState();
}

class _PrivacyScreenEditorState extends State<_PrivacyScreenEditor> {
  // Only _image is saved or uploaded. A null override also means reset.
  PrivacyScreenImage? _image;
  PrivacyScreenImage? _preview;
  StreamSubscription<PrivacyScreenImage>? _request;
  bool _busy = false;
  bool _changed = false;
  bool _canReset = false;
  String? _error;

  @override
  void initState() {
    super.initState();
    widget.session?.ffi.ffiModel.addListener(_sessionChanged);
    _load(_Source.saved);
  }

  @override
  void dispose() {
    widget.session?.ffi.ffiModel.removeListener(_sessionChanged);
    _clearPreview();
    super.dispose();
  }

  void _sessionChanged() {
    final session = widget.session!;
    if (!session.canEdit) {
      widget.close();
    } else if ((_request != null || _preview != null) && !session.canPreview) {
      setState(_clearPreview);
    }
  }

  void _clearPreview() {
    unawaited(_request?.cancel());
    _request = null;
    final preview = _preview;
    if (preview != null) {
      // Image.memory otherwise keeps the peer's bytes in the global cache.
      unawaited(MemoryImage(preview.jpeg).evict());
      _preview = null;
    }
  }

  void _loadPreview() {
    _clearPreview();
    final session = widget.session;
    if (session == null || !session.canPreview || _image != null) return;

    void done() {
      if (mounted) setState(() => _request = null);
    }

    // Don't block the picker, reset or cancel while the peer replies.
    try {
      _request = bind
          .sessionGetPrivacyScreenImage(sessionId: session.sessionId)
          .timeout(const Duration(seconds: 35))
          .take(1)
          .where((data) => data.isNotEmpty && session.canPreview)
          .asyncMap(PrivacyScreenImage._checked)
          .listen((image) {
        if (mounted && session.canPreview && _image == null) _preview = image;
      }, onError: (Object _) => done(), onDone: done, cancelOnError: true);
    } catch (_) {
      // An unavailable preview always falls back to the built-in default.
      _request = null;
    }
  }

  Future<void> _load(_Source source) async {
    final session = widget.session;
    setState(() {
      _busy = true;
      _error = null;
    });
    try {
      if (source == _Source.saved) {
        final saved = await _readImage(session?.id);
        if (!mounted || session?.canEdit == false) return;
        _image = saved;
      } else {
        final model = session?.ffi.ffiModel;
        String? selected;
        model?.beginAndroidDocumentPicker();
        try {
          if (source == _Source.gallery) {
            selected =
                (await ImagePicker().pickImage(source: ImageSource.gallery))
                    ?.path;
          } else {
            final result = await FilePicker.platform.pickFiles();
            if (result == null) return;
            selected = result.files.single.path;
            if (selected == null) throw const FormatException(_openError);
          }
        } finally {
          if (session?.current == true) model?.endAndroidDocumentPicker();
        }
        if (selected == null || !mounted || session?.canEdit == false) return;
        final image = await PrivacyScreenImage.prepare(
            await ui.ImmutableBuffer.fromFilePath(selected));
        if (!mounted || session?.canEdit == false) return;
        _clearPreview();
        _image = image;
        _changed = true;
      }
      _canReset = _image != null;
    } catch (e) {
      if (source == _Source.saved) _canReset = true;
      if (source != _Source.saved || session == null) _error = _openError;
    } finally {
      if (mounted && source == _Source.saved && _image == null) _loadPreview();
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _save() async {
    final session = widget.session;
    if (_busy || !_changed || session?.canEdit == false) return;
    setState(() {
      _busy = true;
      _error = null;
    });
    var failure = _applyError;
    try {
      if (session != null) await session.apply(_image);
      if (!mounted || session?.canEdit == false) return;
      failure = 'Could not save the image.';
      await _saveImage(session?.id, _image);
      unawaited(session?.updateImageHint(saved: _image != null));
      if (!mounted || session?.canEdit == false) return;
      widget.close();
      showToast(translate('Successful'));
    } catch (e) {
      if (session?.current == false) return;
      if (mounted) {
        setState(() {
          _busy = false;
          _error = failure;
        });
      } else {
        showToast(translate(failure));
      }
    }
  }

  String get _description {
    final session = widget.session;
    if (session == null) {
      return isLinux
          ? 'This computer will use the image the next time privacy mode starts.'
          : 'This computer will use the image the next time Mode 1 starts.';
    }
    if (_preview != null) {
      return "Using the remote computer's image. Changes are saved on this device only.";
    }
    return session.peer.platform == kPeerPlatformLinux
        ? 'Saved on this device for this peer. The image is sent only when privacy mode is on.'
        : 'Saved on this device for this peer. The image is sent only when Mode 1 is on.';
  }

  @override
  Widget build(BuildContext context) {
    final image = _image ?? _preview;
    final linuxScreen = widget.session == null
        ? isLinux
        : widget.session!.peer.platform == kPeerPlatformLinux;
    final newExitKeys = widget.session == null ||
        widget.session!.peer.platformAdditions['privacy_status'] == true;
    final exitKeys = newExitKeys ? 'Ctrl+Shift+P' : 'Ctrl+P';
    final display = widget.session?.peer.tryGetDisplay();
    final ratio = display != null && display.width > 0 && display.height > 0
        ? display.width / display.height
        : View.of(context).display.size.aspectRatio;
    return SizedBox(
      width: 420,
      child: Column(mainAxisSize: MainAxisSize.min, children: [
        ConstrainedBox(
          constraints: const BoxConstraints(maxHeight: 240),
          child: AspectRatio(
            aspectRatio: ratio.isFinite && ratio > 0 ? ratio : 16 / 9,
            child: ClipRRect(
              borderRadius: BorderRadius.circular(6),
              child: ColoredBox(
                color: Colors.black,
                child: Stack(fit: StackFit.expand, children: [
                  if (image != null)
                    Image.memory(image.jpeg,
                        fit: image.fit.boxFit,
                        errorBuilder: (_, __, ___) => Center(
                            child: Text(translate(_openError),
                                style: const TextStyle(color: Colors.white)))),
                  if (image != null || linuxScreen || newExitKeys)
                    Positioned(
                      bottom: 6,
                      left: 8,
                      right: 8,
                      child: FittedBox(
                          fit: BoxFit.scaleDown,
                          child: Container(
                            color: Colors.black,
                            padding: const EdgeInsets.symmetric(
                                horizontal: 6, vertical: 2),
                            child: Text(
                                'RustDesk  ·  ${translate('Exit privacy mode')}  ·  $exitKeys',
                                style: const TextStyle(
                                    color: Colors.white, fontSize: 10)),
                          )),
                    ),
                  if (image == null && !_busy && _request == null)
                    Center(
                        child: Text(translate('Default'),
                            style: const TextStyle(color: Colors.white))),
                  if (_busy || _request != null)
                    const Align(
                        alignment: Alignment.bottomCenter,
                        child: LinearProgressIndicator()),
                ]),
              ),
            ),
          ),
        ),
        const SizedBox(height: 12),
        if (image != null)
          Wrap(alignment: WrapAlignment.center, spacing: 8, children: [
            for (final fit in PrivacyScreenFit.values)
              ChoiceChip(
                label: Text(translate(fit.label)),
                selected: image.fit == fit,
                onSelected: _busy
                    ? null
                    : (selected) {
                        if (!selected || widget.session?.canEdit == false) return;
                        setState(() {
                          _image ??= PrivacyScreenImage.fromData(
                              Uint8List.fromList(image.data));
                          _clearPreview();
                          _image!.fit = fit;
                          _canReset = true;
                          _changed = true;
                        });
                      },
              ),
          ]),
        Wrap(alignment: WrapAlignment.center, spacing: 8, children: [
          OutlinedButton(
              onPressed: _busy ? null : () => _load(_Source.file),
              child: Text(translate('Choose file'))),
          if (isMobile)
            OutlinedButton(
                onPressed: _busy ? null : () => _load(_Source.gallery),
                child: Text(translate('Choose from gallery'))),
          if (_canReset)
            TextButton(
                onPressed: _busy
                    ? null
                    : () => setState(() {
                          _image = null;
                          _canReset = false;
                          _changed = true;
                          _error = null;
                          _loadPreview();
                        }),
                child: Text(translate('Restore default'))),
        ]),
        const SizedBox(height: 8),
        if (widget.session == null || image != null)
          Text(translate(_description),
              style: Theme.of(context).textTheme.bodySmall),
        if (_error != null)
          Text(translate(_error!),
              style: TextStyle(color: Theme.of(context).colorScheme.error)),
        const SizedBox(height: 16),
        OverflowBar(alignment: MainAxisAlignment.end, spacing: 8, children: [
          dialogButton('Cancel',
              onPressed: _busy ? null : widget.close, isOutline: true),
          dialogButton('Save', onPressed: _busy || !_changed ? null : _save),
        ]),
      ]),
    );
  }
}
