import 'dart:io';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/privacy_screen.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/generated_bridge.dart' show RustdeskImpl;
import 'package:flutter_hbb/models/connection_recovery.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:image/image.dart' as img;

class _Binding extends Fake implements RustdeskImpl {
  @override
  String translate(
          {required String name, required String locale, dynamic hint}) =>
      name;
  @override
  String mainGetLocalOption({required String key, dynamic hint}) => '';
  @override
  String getLocalFlutterOption({required String k, dynamic hint}) => '';
  @override
  bool isDisableAb({dynamic hint}) => true;
  @override
  bool isDisableGroupPanel({dynamic hint}) => true;
}

class _Model extends Fake implements FfiModel {
  @override
  final recovery = ConnectionRecovery();
  @override
  final pi = PeerInfo();
  @override
  final permissions = <String, bool>{};
  @override
  bool keyboard = true, viewOnly = false;
}

class _Session extends Fake implements FFI {
  @override
  final _Model ffiModel = _Model();
  @override
  String id = 'peer';
  @override
  bool closed = false;
  @override
  ConnType connType = ConnType.defaultConn;
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  testWidgets('Settings preview stays visible when the display size is zero',
      (tester) async {
    isTest = true;
    platformFFI.setBindingForTesting(_Binding());
    await initGlobalFFI();
    tester.view.display.size = ui.Size.zero;
    addTearDown(tester.view.display.resetSize);
    await tester.pumpWidget(
        MaterialApp(navigatorKey: globalKey, home: const Scaffold()));
    showPrivacyScreenImageDialog();
    addTearDown(gFFI.dialogManager.dismissAll);
    await tester.pump();
    await tester.pump(Duration.zero);

    final preview = tester.getSize(find.byType(AspectRatio));
    expect(preview.aspectRatio, closeTo(16 / 9, 0.001));
    if (Platform.isLinux) {
      expect(find.textContaining('Ctrl+Shift+P'), findsOneWidget);
      expect(find.textContaining('next time privacy mode starts'), findsOneWidget);
    }
  });

  test('Linux uses the fixed home path and refuses linked images and folders',
      () async {
    final home = await Directory.systemTemp.createTemp('privacy-home-');
    addTearDown(() => home.delete(recursive: true));
    final file = await linuxPrivacyScreenFile(home.path, createDirectory: true);
    expect(file.path, '${home.path}/.local/share/RustDesk/privacy-screen.bin');
    expect(await file.parent.exists(), isTrue);
    final unsafe = throwsA(isA<FileSystemException>());
    await expectLater(linuxPrivacyScreenFile('relative'), unsafe);
    await Link(file.path).create('${home.path}/other');
    await expectLater(linuxPrivacyScreenFile(home.path), unsafe);
    await file.parent.rename('${home.path}/other');
    await Link(file.parent.path).create('${home.path}/other');
    await expectLater(linuxPrivacyScreenFile(home.path, createDirectory: true), unsafe);
  }, skip: !Platform.isLinux);

  test('Supported image modes still require control and file rights on peers',
      () {
    for (final key in [
      kPrivacyModeImplMag,
      kPrivacyModeImplExcludeFromCapture,
      kPrivacyModeImplLinux,
    ]) {
      expect(
          supportsPrivacyScreenImage([
            [key, 'Privacy mode']
          ]),
          isTrue);
    }
    expect(
        supportsPrivacyScreenImage([
          ['virtual', 'Mode 2']
        ]),
        isFalse);
    final ffi = _Session();
    final model = ffi.ffiModel;
    model.pi.features.privacyMode = true;
    expect(canSetPrivacyScreenImage(ffi), isFalse);
    model.pi.platformAdditions['privacy_screen_image'] = true;
    expect(canSetPrivacyScreenImage(ffi), isTrue);
    for (final key in ['privacy_mode', 'file']) {
      model.permissions[key] = false;
      expect(canSetPrivacyScreenImage(ffi), isFalse);
      model.permissions.clear();
    }
    model.viewOnly = true;
    expect(canSetPrivacyScreenImage(ffi), isFalse);
    model.viewOnly = false;
    model.keyboard = false;
    expect(canSetPrivacyScreenImage(ffi), isFalse);
    model.recovery.phase = 'image';
    expect(canSetPrivacyScreenImage(ffi), isFalse);
    expect(canSetPrivacyScreenImage(ffi, restoring: true), isTrue);
    model.permissions['keyboard'] = false;
    expect(canSetPrivacyScreenImage(ffi, restoring: true), isFalse);
    model.permissions.clear();
    model.keyboard = true;
    ffi.closed = true;
    expect(canSetPrivacyScreenImage(ffi), isFalse);
  });

  test(
      'large transparent PNG becomes a bounded, black-backed JPEG with fit byte',
      () async {
    final source = img.Image(width: 6144, height: 48, numChannels: 4)
      ..clear(img.ColorRgba8(255, 0, 0, 128));
    final image = await PrivacyScreenImage.prepare(
        await ui.ImmutableBuffer.fromUint8List(img.encodePng(source)));
    expect(image.data.length, lessThanOrEqualTo(1 + 4 * 1024 * 1024));
    expect(image.data.first, 0);
    final output = img.decodeJpg(image.jpeg)!;
    expect((output.width, output.height), (4096, 32));
    final pixel = output.getPixel(16, 16);
    expect(pixel.r, closeTo(128, 4));
    expect(pixel.g, lessThan(4));
    expect(pixel.b, lessThan(4));
    image.fit = PrivacyScreenFit.contain;
    expect(image.data.first, 1);
    image.fit = PrivacyScreenFit.stretch;
    expect(image.data.first, 2);
    expect(
        PrivacyScreenImage.fromData(image.data).fit, PrivacyScreenFit.stretch);
    image.data.first = 3;
    expect(
        () => PrivacyScreenImage.fromData(image.data), throwsFormatException);
  });

  test('JPEG rotation is baked in, and only the first GIF frame survives',
      () async {
    final portrait = img.Image(width: 32, height: 16)
      ..exif.imageIfd.orientation = 6;
    final original = img.encodeJpg(portrait);
    expect(img.decodeJpgExif(original)?.imageIfd.orientation, 6);
    final photo = await PrivacyScreenImage.prepare(
        await ui.ImmutableBuffer.fromUint8List(original));
    final upright = img.decodeJpg(photo.jpeg)!;
    expect((upright.width, upright.height), (16, 32));
    expect(img.decodeJpgExif(photo.jpeg), isNull);

    final frames = img.Image(width: 32, height: 16)
      ..clear(img.ColorRgb8(255, 0, 0));
    frames.addFrame().clear(img.ColorRgb8(0, 0, 255));
    final still = await PrivacyScreenImage.prepare(
        await ui.ImmutableBuffer.fromUint8List(img.encodeGif(frames)));
    final pixel = img.decodeJpg(still.jpeg)!.getPixel(8, 8);
    expect(pixel.r, greaterThan(240));
    expect(pixel.b, lessThan(16));
  });
}
