import 'dart:async';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/shared_state.dart';
import 'package:flutter_hbb/common/widgets/privacy_screen.dart';
import 'package:flutter_hbb/common/widgets/toolbar.dart'
    show toolbarPrivacyMode, toolbarPrivacyStatus;
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/generated_bridge.dart' show RustdeskImpl;
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:image/image.dart' as img;

class _Binding extends Fake implements RustdeskImpl {
  final requests = <SessionID>[];
  final uploads = <Uint8List>[];
  final hints = <String>[];
  bool privacyOn = true;
  late Stream<Uint8List> Function() preview;

  @override
  Stream<Uint8List> sessionGetPrivacyScreenImage(
      {required SessionID sessionId, dynamic hint}) {
    requests.add(sessionId);
    return preview();
  }

  @override
  Stream<String> sessionSetPrivacyScreenImage(
      {required SessionID sessionId, required Uint8List data, dynamic hint}) {
    uploads.add(data);
    return Stream.value('');
  }

  @override
  Future<void> sessionSetFlutterOption(
      {required SessionID sessionId,
      required String k,
      required String v,
      dynamic hint}) async {
    if (k == 'privacy-screen-image-saved') hints.add(v);
  }

  @override
  bool sessionGetToggleOptionSync(
          {required SessionID sessionId, required String arg, dynamic hint}) =>
      arg == 'privacy-mode' && privacyOn;

  @override
  int versionToNumber({required String v, dynamic hint}) =>
      v == '1.1.9' ? 1 : 2;

  @override
  String translate(
          {required String name, required String locale, dynamic hint}) =>
      name;
}

class _Peer extends FfiModel {
  _Peer(super.parent);

  @override
  bool get secure => true;
}

class _Window extends Fake implements FFI {
  @override
  final id = 'peer';
  @override
  final sessionId = SessionID('00000000-0000-4000-8000-000000000001');
  @override
  final dialogManager = OverlayDialogManager();
  @override
  final closed = false;
  @override
  final connType = ConnType.defaultConn;
  @override
  late final ffiModel = _Peer(WeakReference(this))
    ..waitForFirstImage.value = false
    ..pi.platform = kPeerPlatformWindows
    ..pi.isSet.value = true
    ..pi.features.privacyMode = true
    ..pi.platformAdditions['privacy_screen_image'] = true
    ..pi.platformAdditions['privacy_screen_preview'] = true;
}

void main() {
  const remote =
      "Using the remote computer's image. Changes are saved on this device only.";
  final data = Uint8List.fromList([
    PrivacyScreenFit.contain.index,
    ...img.encodeJpg(img.Image(width: 16, height: 8)),
  ]);
  late _Window window;
  late _Binding bridge;
  late Directory support;

  Future<void> mount(WidgetTester tester) async {
    tester.view.physicalSize = const Size(1200, 900);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    bridge = _Binding()..preview = () => Stream.value(data);
    platformFFI.setBindingForTesting(bridge);
    window = _Window();
    PrivacyModeState.init(window.id);
    PrivacyModeState.find(window.id).value = kPrivacyModeImplMag;
    KeyboardEnabledState.init(window.id);
    support = Directory.systemTemp.createTempSync('rustdesk-privacy-');
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
        const MethodChannel('plugins.flutter.io/path_provider'),
        (_) async => support.path);
    addTearDown(() {
      window.dialogManager.dismissAll();
      PrivacyModeState.delete(window.id);
      KeyboardEnabledState.delete(window.id);
      support.deleteSync(recursive: true);
    });
    await tester.pumpWidget(MaterialApp(
        navigatorKey: globalKey,
        theme: MyTheme.lightTheme,
        home: const Scaffold()));
  }

  // File I/O and the native JPEG decoder complete outside the fake clock.
  Future<void> settle(WidgetTester tester, {bool Function()? ready}) async {
    ready ??= () => find.byType(LinearProgressIndicator).evaluate().isEmpty;
    final timer = Stopwatch()..start();
    while (timer.elapsed < const Duration(seconds: 15)) {
      await tester.pump(const Duration(milliseconds: 16));
      if (ready()) return;
      await tester.runAsync(
          () => Future<void>.delayed(const Duration(milliseconds: 5)));
    }
    fail('Privacy screen did not settle within 15 seconds');
  }

  testWidgets('remote preview stays transient until edited; reset reloads it',
      (tester) async {
    await mount(tester);
    showPrivacyScreenImageDialog(ffi: window);
    await settle(tester);
    expect(find.text(remote), findsOneWidget);
    expect(find.textContaining('Ctrl+P'), findsOneWidget);
    expect(find.text('Restore default'), findsNothing);
    await tester.tap(find.text('Contain'));
    await tester.pump();
    expect(tester.widget<ElevatedButton>(find.byType(ElevatedButton)).enabled,
        isFalse);
    await tester.runAsync(() => restorePrivacyScreenImage(window, window.id));
    expect(bridge.uploads, isEmpty);
    expect(bridge.hints, isEmpty);
    expect(support.listSync(), isEmpty);

    bool dialogClosed() => find.text('Privacy screen image').evaluate().isEmpty;
    await tester.tap(find.text('Stretch'));
    await tester.pump();
    await tester.tap(find.text('Save'));
    await settle(tester, ready: dialogClosed);
    expect(bridge.uploads.single, [2, ...data.skip(1)]);
    expect(bridge.hints, ['Y']);
    showPrivacyScreenImageDialog(ffi: window);
    await settle(tester);
    expect(bridge.requests, [window.sessionId]);
    expect(tester.widget<Image>(find.byType(Image)).fit, BoxFit.fill);

    await tester.tap(find.text('Restore default'));
    await settle(tester);
    expect(bridge.requests, [window.sessionId, window.sessionId]);
    expect(find.text(remote), findsOneWidget);
    await tester.tap(find.text('Save'));
    await settle(tester, ready: dialogClosed);
    expect(bridge.uploads.last, isEmpty);
    expect(bridge.hints, ['Y', '']);
    expect(support.listSync(recursive: true).whereType<File>(), isEmpty);
    await tester.pump(const Duration(seconds: 4));
  });

  testWidgets('Wayland reports only an explicit lack of privacy support',
      (tester) async {
    await mount(tester);
    final context = tester.element(find.byType(Scaffold));
    Widget? status() => toolbarPrivacyStatus(context, window);
    final model = window.ffiModel;
    PrivacyModeState.find(window.id).value = '';
    model.pi
      ..platform = kPeerPlatformLinux
      ..version = '1.2.0'
      ..platformAdditions[kPlatformAdditionsIsWayland] = true;
    model.permissions['privacy_mode'] = false;
    model.cachedPeerData.peerInfo['features'] = '{"privacy_mode":true}';
    expect(status(), isNull);

    model.permissions.clear();
    model.pi.features.privacyMode = false;
    model.cachedPeerData.peerInfo['features'] = '{}';
    expect(status(), isNull);
    model.cachedPeerData.peerInfo['features'] = '{"privacy_mode":false}';
    model.pi.version = '1.1.9';
    expect(status(), isNull);
    model.pi.version = '1.2.0';
    await tester.pumpWidget(MaterialApp(home: Scaffold(body: status())));
    expect(find.text('The remote device does not support privacy mode (Wayland)'),
        findsOneWidget);
  });

  testWidgets('Linux: save before enabling, restore on enable, reset to host',
      (tester) async {
    await mount(tester);
    final wasMobile = isMobile;
    addTearDown(() => isMobile = wasMobile);
    isMobile = true;
    tester.view.physicalSize = const Size(412, 892);
    window.ffiModel.pi
      ..platform = kPeerPlatformLinux
      ..platformAdditions['privacy_status'] = true
      ..platformAdditions[kPlatformAdditionsSupportedPrivacyModeImpl] = const [
        [kPrivacyModeImplLinux, 'Privacy mode']
      ];
    final state = PrivacyModeState.find(window.id)..value = '';
    bridge.privacyOn = false;
    final context = tester.element(find.byType(Scaffold));
    expect(toolbarPrivacyMode(state, context, window.id, window).single.value,
        isFalse);
    showPrivacyScreenImageDialog(ffi: window);
    await settle(tester);
    expect(find.text(remote), findsOneWidget);
    expect(find.textContaining('Ctrl+Shift+P'), findsOneWidget);
    expect(find.text('Choose from gallery'), findsOneWidget);
    await tester.tap(find.text('Stretch'));
    await tester.pump();
    expect(find.textContaining('only when privacy mode is on'), findsOneWidget);
    bool dialogClosed() => find.text('Privacy screen image').evaluate().isEmpty;
    await tester.tap(find.text('Save'));
    await settle(tester, ready: dialogClosed);
    expect(bridge.uploads, isEmpty);
    expect(bridge.hints, ['Y']);

    // An inherited live mode may be on without changing this device's preference.
    state.value = kPrivacyModeImplLinux;
    await tester.runAsync(() => restorePrivacyScreenImage(window, window.id));
    expect(bridge.uploads.single, [2, ...data.skip(1)]);
    showPrivacyScreenImageDialog(ffi: window);
    await settle(tester);
    expect(bridge.requests, [window.sessionId]);
    expect(tester.widget<Image>(find.byType(Image)).fit, BoxFit.fill);
    await tester.tap(find.text('Restore default'));
    await settle(tester);
    expect(find.text(remote), findsOneWidget);
    await tester.tap(find.text('Save'));
    await settle(tester, ready: dialogClosed);
    expect(bridge.uploads.last, isEmpty);
    expect(bridge.hints, ['Y', '']);
    expect(support.listSync(recursive: true).whereType<File>(), isEmpty);
    await tester.pump(const Duration(seconds: 4));
  });

  testWidgets('old peers and missing or invalid previews use the default',
      (tester) async {
    await mount(tester);
    final additions = window.ffiModel.pi.platformAdditions;
    additions.remove('privacy_screen_preview');
    for (final bytes in [
      null,
      Uint8List(0),
      Uint8List.fromList([0, 255, 216, 255, 217])
    ]) {
      if (bytes != null) {
        additions['privacy_screen_preview'] = true;
        bridge.preview = () => Stream.value(bytes);
      }
      showPrivacyScreenImageDialog(ffi: window);
      await settle(tester);
      expect(find.text('Default'), findsOneWidget);
      expect(find.text('Could not open the image.'), findsNothing);
      await tester.tap(find.text('Cancel'));
      await tester.pump();
    }
    expect(bridge.requests.length, 2);
  });

  testWidgets('a revoked file permission invalidates an in-flight preview',
      (tester) async {
    await mount(tester);
    final pending = StreamController<Uint8List>();
    bridge.preview = () => pending.stream;
    showPrivacyScreenImageDialog(ffi: window);
    await settle(tester, ready: () => pending.hasListener);
    window.ffiModel.updatePermission({'file': 'false'}, window.id);
    pending.add(data);
    unawaited(pending.close());
    await tester.pump(const Duration(milliseconds: 16));
    expect(find.text(remote), findsNothing);
    expect(find.text('Privacy screen image'), findsNothing);
    expect(support.listSync(), isEmpty);
  });
}
