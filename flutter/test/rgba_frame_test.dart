import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/generated_bridge.dart' show RustdeskImpl;
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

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
  bool isDisableAb({dynamic hint}) => false;
  @override
  bool isDisableAccount({dynamic hint}) => false;
  @override
  bool isDisableGroupPanel({dynamic hint}) => false;
  @override
  Future<String?> sessionGetViewStyle(
          {required SessionID sessionId, dynamic hint}) async =>
      null;
  @override
  Future<String?> sessionGetScrollStyle(
          {required SessionID sessionId, dynamic hint}) async =>
      null;
  @override
  Future<int?> sessionGetEdgeScrollEdgeThickness(
          {required SessionID sessionId, dynamic hint}) async =>
      null;
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  const size = ui.Size(2, 1);
  late Display display;
  late ImageModel images;

  setUpAll(() async {
    isTest = true;
    platformFFI.setBindingForTesting(_Binding());
    await initGlobalFFI();
    gFFI.cursorModel.hostPointerFeedback.value = true;
    gFFI.ffiModel.recovery.round = 1;
    images = gFFI.imageModel;
  });
  setUp(() {
    gFFI.closed = false;
    display = Display()
      ..width = 2
      ..height = 1;
    gFFI.ffiModel.pi.displays
      ..clear()
      ..add(display);
  });
  tearDown(() {
    images.image?.dispose();
    images.clearImage();
  });

  test('only matching packed Android frames replace the displayed image',
      () async {
    await images.onRgba(0, Uint8List(8), round: 1, androidFrameSize: size);
    final original = images.image!;
    expect((original.width, original.height), (2, 1));
    await images.decodeAndUpdate(0, Uint8List(4), androidFrameSize: size);
    await images.decodeAndUpdate(0, Uint8List(12), androidFrameSize: size);
    await images.decodeAndUpdate(0, Uint8List(8),
        androidFrameSize: const ui.Size(1, 2));
    await images.decodeAndUpdate(1, Uint8List(8), androidFrameSize: size);
    expect(images.image, same(original));
    expect(original.debugDisposed, isFalse);
    await images.decodeAndUpdate(0, Uint8List(8), androidFrameSize: size);
    expect(images.image, isNot(same(original)));
    expect(original.debugDisposed, isTrue);
  });

  test('resizing or closing while decoding discards the stale frame', () async {
    final resizing =
        images.decodeAndUpdate(0, Uint8List(8), androidFrameSize: size);
    display.width = 3;
    await resizing;
    expect(images.image, isNull);
    display.width = 2;
    final closing =
        images.decodeAndUpdate(0, Uint8List(8), androidFrameSize: size);
    gFFI.closed = true;
    await closing;
    expect(images.image, isNull);
  });
}
