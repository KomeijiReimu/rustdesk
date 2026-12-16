import 'dart:async';
import 'dart:io';
import 'dart:math';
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
import '../shared_state.dart';

const _maxSide = 4096;
const _maxJpegBytes = 4 * 1024 * 1024;
const _openError = 'Could not open the image.';
const _applyError = 'Could not apply the privacy screen image.';

bool _mode1(String key) =>
    key == kPrivacyModeImplMag || key == kPrivacyModeImplExcludeFromCapture;

bool supportsPrivacyScreenImage(List<dynamic> impls) => impls.any(
    (impl) => impl is List && impl.isNotEmpty && _mode1(impl.first as String));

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
      (model.keyboard ||
          (restoring && model.recovery.phase == 'image' &&
              model.permissions['keyboard'] != false)) &&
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

Future<File> _imageFile(String? peerId) async {
  if (peerId == null) {
    final root = Platform.environment['LOCALAPPDATA'];
    if (!isWindows || root == null || !path.isAbsolute(root)) {
      throw const FileSystemException('LOCALAPPDATA unavailable');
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
  if (await file.length() > _maxJpegBytes + 1) {
    throw const FormatException(_openError);
  }
  return PrivacyScreenImage.fromData(await file.readAsBytes());
}

Future<void> _saveImage(String? peerId, PrivacyScreenImage? image) async {
  final file = await _imageFile(peerId);
  if (image == null) {
    if (await file.exists()) await file.delete();
    return;
  }
  await file.parent.create(recursive: true);
  final pending = File('${file.path}.${const Uuid().v4()}.tmp');
  try {
    await pending.writeAsBytes(image.data, flush: true);
    await pending.rename(file.path);
  } finally {
    if (await pending.exists()) await pending.delete();
  }
}

// Mobile reuses the FFI and session ID. PeerInfo is replaced on close.
class _PrivacySession {
  final FFI ffi;
  final String id;
  final PeerInfo peer;
  final int round;

  _PrivacySession(this.ffi, [String? peerId])
      : id = peerId ?? ffi.id,
        peer = ffi.ffiModel.pi,
        round = ffi.ffiModel.recovery.round;

  bool get current =>
      !ffi.closed && ffi.id == id && identical(ffi.ffiModel.pi, peer) &&
      (round == 0 || ffi.ffiModel.recovery.round == round);

  Future<void> updateImageHint({bool? saved}) async {
    try {
      if (saved == null) {
        final file = await _imageFile(id);
        if (!await file.exists()) return;
        saved = true;
      }
      if (!current) return;
      await bind.sessionSetFlutterOption(
          sessionId: ffi.sessionId,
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
    if (!_mode1(PrivacyModeState.find(id).value) ||
        !bind.sessionGetToggleOptionSync(
            sessionId: ffi.sessionId, arg: 'privacy-mode')) {
      return;
    }
    final error = await bind
        .sessionSetPrivacyScreenImage(
            sessionId: ffi.sessionId, data: image?.data ?? Uint8List(0))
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
  PrivacyScreenImage? _image;
  bool _busy = false;
  bool _changed = false;
  bool _canReset = false;
  String? _error;

  @override
  void initState() {
    super.initState();
    _load(_Source.saved);
  }

  Future<void> _load(_Source source) async {
    final session = widget.session;
    setState(() {
      _busy = true;
      _error = null;
    });
    try {
      if (source == _Source.saved) {
        _image = await _readImage(session?.id);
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
        if (selected == null || !mounted || session?.current == false) return;
        _image = await PrivacyScreenImage.prepare(
            await ui.ImmutableBuffer.fromFilePath(selected));
        _changed = true;
      }
      _canReset = _image != null;
    } catch (e) {
      _error = _openError;
      if (source == _Source.saved) _canReset = true;
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _save() async {
    final session = widget.session;
    setState(() {
      _busy = true;
      _error = null;
    });
    var failure = _applyError;
    try {
      if (session != null) await session.apply(_image);
      if (session?.current == false) return;
      failure = 'Could not save the image.';
      await _saveImage(session?.id, _image);
      unawaited(session?.updateImageHint(saved: _image != null));
      if (!mounted || session?.current == false) return;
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

  @override
  Widget build(BuildContext context) {
    final image = _image;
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
                  if (image != null) ...[
                    Image.memory(image.jpeg,
                        fit: image.fit.boxFit,
                        errorBuilder: (_, __, ___) => Center(
                            child: Text(translate(_openError),
                                style: const TextStyle(color: Colors.white)))),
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
                                'RustDesk  ·  ${translate('Exit privacy mode')}  ·  Ctrl+P',
                                style: const TextStyle(
                                    color: Colors.white, fontSize: 10)),
                          )),
                    ),
                  ] else if (!_busy)
                    Center(
                        child: Text(translate('Default'),
                            style: const TextStyle(color: Colors.white))),
                  if (_busy)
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
                    : (_) => setState(() {
                          image.fit = fit;
                          _changed = true;
                        }),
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
                        }),
                child: Text(translate('Restore default'))),
        ]),
        const SizedBox(height: 8),
        Text(
            translate(widget.session == null
                ? 'This computer will use the image the next time Mode 1 starts.'
                : 'Saved on this device for this peer. The image is sent only when Mode 1 is on.'),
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
