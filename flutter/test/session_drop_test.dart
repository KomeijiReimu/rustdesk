import 'dart:convert';
import 'dart:math';

import 'package:bot_toast/bot_toast.dart';
import 'package:file_picker/file_picker.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/remote_input.dart';
import 'package:flutter_hbb/desktop/widgets/session_drop.dart';
import 'package:flutter_hbb/desktop/widgets/windows_file_drop.dart';
import 'package:flutter_hbb/generated_bridge.dart' show RustdeskImpl;
import 'package:flutter_hbb/models/input_model.dart' show InputModel;
import 'package:flutter_hbb/models/model.dart'
    show CanvasModel, Display, FFI, FfiModel;
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/models/server_model.dart' show Client, ServerModel;
import 'package:flutter_hbb/models/state_model.dart' show stateGlobal;
import 'package:flutter_test/flutter_test.dart' hide isLinux;
import 'package:path/path.dart' as path;

class _Binding extends Fake implements RustdeskImpl {
  double inputTime = 0;

  @override
  String mainGetLocalOption({required String key, dynamic hint}) => 'Y';
  @override
  Future<double> cmDropInputTime({required int connId, dynamic hint}) async =>
      connId == 7 ? inputTime : -1.0;

  @override
  String translate(
          {required String name, required String locale, dynamic hint}) =>
      name.replaceAll(RegExp('[{}]'), '');
}

class _RemotePeer extends FfiModel {
  _RemotePeer(super.parent);
  @override
  bool get secure => true;
  @override
  Rect? get rect => displaysRect();
}

class _Connection extends Fake implements FFI {
  @override
  final sessionId = SessionID('00000000-0000-0000-0000-000000000000');
  @override
  final dialogManager = OverlayDialogManager();
  @override
  late final serverModel = ServerModel(WeakReference<FFI>(this));
  @override
  late final ffiModel = _RemotePeer(WeakReference<FFI>(this));
  @override
  late final canvasModel = CanvasModel(WeakReference<FFI>(this));
  @override
  late final inputModel = InputModel(WeakReference<FFI>(this));
}

const _offer = {
  'name': 'session_drop',
  'id': '7',
  'offer': '18446744073709551614',
  'state': 'offer',
  'count': '2',
  'bytes': '2048',
  'file': 'shared/report.pdf',
};

Future<void> _drop(WidgetTester tester, Offset point, List<String> files,
    {VoidCallback? onHover}) async {
  const channel = MethodChannel('desktop_drop');
  Future<void> event(String name, List args) async {
    await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
        channel.name,
        channel.codec.encodeMethodCall(MethodCall(name, args)),
        null);
  }

  final xy = [point.dx, point.dy];
  await event('entered', xy);
  await event('updated', xy);
  onHover?.call();
  if (isLinux) {
    await event('exited', []);
    final uris = files.map((file) => '${Uri.file(file)}\r\n').join();
    await event('performOperation_linux', [uris, xy]);
  } else {
    await event('performOperation', files);
  }
}

Future<void> _lifecycle(WidgetTester tester, AppLifecycleState state) async {
  await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
      SystemChannels.lifecycle.name,
      SystemChannels.lifecycle.codec.encodeMessage(state.toString()),
      null);
  expect(tester.binding.lifecycleState, state);
}

void main() {
  late _Binding bridge;
  setUp(() {
    isTest = true;
    bridge = _Binding();
    platformFFI.setBindingForTesting(bridge);
  });

  testWidgets(
      'visible image accepts an external drag without OS focus; covered or blocked surfaces do not',
      (tester) async {
    final sent = <List>[];
    final remote = _Connection();
    final model = remote.ffiModel;
    model.pi.platform = 'Linux';
    model.pi.displays.add(Display());
    model.pi.isSet.value = true;
    model.pi.platformAdditions['session_drop'] = true;
    bool selected = true;
    var blocked = false;
    var checking = false;
    final session = SessionDrop(
      peer: '123456789',
      dialogs: OverlayDialogManager(),
      enabled: () => selected,
      checkGesture: (start) {
        checking = true;
        return checkCmDropGesture(7, start, blocked: () => blocked);
      },
      onAction: (action, offer, paths) async =>
          sent.add([action, offer, paths]),
    );
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetDevicePixelRatio);
    await tester.pumpWidget(MaterialApp(
      theme: MyTheme.lightTheme,
      navigatorKey: globalKey,
      home: Scaffold(
          body: Stack(fit: StackFit.expand, children: [
        SessionDropTarget(
          session: SessionDrop(
            peer: 'canvas',
            dialogs: OverlayDialogManager(),
            enabled: () => model.acceptsSessionDrop,
            onAction: (_, __, paths) async => sent.add(['canvas', paths]),
          ),
          isCanvasPoint: (p) =>
              remote.inputModel.windowsFileDropPoint(p) != null,
          canvas: RawTouchGestureDetectorRegion(
            ffi: remote,
            child: RawPointerMouseRegion(
              inputModel: remote.inputModel,
              child: const SizedBox.expand(),
            ),
          ),
        ),
        Center(
            child: SizedBox(
                width: 260, child: SessionDropTarget(session: session))),
      ])),
    ));
    final center =
        tester.getCenter(find.text('Drop files to send to 123456789'));
    final file = path.absolute('local file.txt');
    Future<void> release(Offset point) async {
      checking = false;
      await _drop(tester, point, [file],
          onHover: () => expect(checking, isFalse));
    }

    await release(const Offset(120, 120)); // Still waiting for the first frame.
    model.waitForFirstImage.value = false;
    await release(center);
    expect(sent, isEmpty);
    selected = false;
    await tester.pump(const Duration(milliseconds: 120));
    expect(sent, isEmpty);
    selected = true;
    await release(center);
    blocked = true;
    await tester.pump(const Duration(milliseconds: 120));
    expect(sent, isEmpty);
    expect(session.dialogs.hasOpenDialogs.value, isFalse);
    blocked = false;
    await release(center);
    bridge.inputTime = -1; // The CM pipe stopped responding during the guard.
    await tester.pump(const Duration(milliseconds: 120));
    expect(sent, isEmpty);
    bridge.inputTime = 0;
    await release(center);
    await tester.pump(const Duration(milliseconds: 120));
    await tester.pumpAndSettle();
    expect(sent, isEmpty);
    expect(find.text('local file.txt'), findsOneWidget);
    await _lifecycle(tester, AppLifecycleState.resumed);
    await tester.tap(find.text('Send'));
    await tester.pump(const Duration(milliseconds: 120));
    await tester.pumpAndSettle();
    await _lifecycle(tester, AppLifecycleState.inactive);
    await release(const Offset(10, 10)); // Outside the image (title bar).
    expect(sent, [
      [
        'send',
        '',
        [file]
      ]
    ]);
    expect(stateGlobal.isFocused.value, isFalse);
    await release(const Offset(120, 120));
    expect(sent.last, [
      'canvas',
      [file]
    ]);
  });

  testWidgets(
      'CM drop requires a separate local click for exactly this request',
      (tester) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(300, 490);
    addTearDown(tester.view.resetDevicePixelRatio);
    addTearDown(tester.view.resetPhysicalSize);
    const guard = Duration(milliseconds: 120);
    final sent = <List>[];
    final checks = <int>[];
    final files =
        List.generate(12, (i) => path.absolute('private dir', 'item $i'));
    var client = Object();
    var allowed = true;
    final session = SessionDrop(
      peer: '987654321',
      dialogs: OverlayDialogManager(),
      enabled: () => true,
      sendAllowed: () => allowed,
      checkGesture: (start) {
        checks.add(start);
        return checkCmDropGesture(7, start, blocked: () => false);
      },
      onAction: (action, offer, paths) async =>
          sent.add([action, offer, paths]),
    );
    Future<void> render() => tester.pumpWidget(MaterialApp(
          navigatorKey: globalKey,
          theme: MyTheme.lightTheme,
          home: Scaffold(
              body: Center(
            child: SessionDropTarget(key: ObjectKey(client), session: session),
          )),
        ));
    await render();
    await _lifecycle(tester, AppLifecycleState.resumed);
    final center =
        tester.getCenter(find.text('Drop files to send to 987654321'));
    final send = find.text('Send');
    Future<void> request({double? input}) async {
      await _drop(tester, center, files);
      bridge.inputTime =
          input ?? DateTime.now().millisecondsSinceEpoch.toDouble();
      await tester.pump(guard);
      await tester.pumpAndSettle();
      expect(sent, isEmpty);
      expect(send, input == null ? findsOneWidget : findsNothing);
      bridge.inputTime = 0;
    }

    for (final time in [-1.0, double.nan, double.infinity, double.maxFinite]) {
      await request(input: time);
    }
    await request();
    expect(find.text('Send files to 987654321?'), findsOneWidget);
    expect(find.textContaining('private dir'), findsNothing);
    await tester.ensureVisible(find.text('item 11'));
    await tester.sendKeyEvent(LogicalKeyboardKey.enter);
    await tester.pump(guard);
    expect(sent, isEmpty);
    final stale = tester
        .widget<ElevatedButton>(find.widgetWithText(ElevatedButton, 'Send'))
        .onPressed!;
    await tester.tap(send);
    await tester.tap(find.text('Cancel'));
    await tester.pump(guard);
    await tester.pumpAndSettle();
    expect(send, findsNothing);

    await request();
    stale(); // A previous request had the same peer and names.
    await tester.pump(guard);
    expect(sent, isEmpty);
    await tester.pump(const Duration(minutes: 1));
    await tester.pumpAndSettle();
    expect(send, findsNothing);

    await request();
    await tester.tap(send);
    client = Object(); // The selected connection changed during the IPC check.
    await render();
    await tester.pump(guard);
    await tester.pumpAndSettle();
    expect(send, findsNothing);

    await request();
    await tester.tap(send);
    allowed = false;
    await tester.pump(guard);
    await tester.pumpAndSettle();
    allowed = true;
    await request();
    final shownAt = DateTime.now().millisecondsSinceEpoch;
    await tester.tap(send);
    bridge.inputTime = -1;
    await tester.pump(guard);
    expect(send, findsOneWidget);
    expect(sent, isEmpty);
    final cutoff = checks.last;

    // The input is after the dialog appeared but older than the guard when
    // the click callback runs. pump() alone does not advance DateTime.now().
    bridge.inputTime = (DateTime.now().millisecondsSinceEpoch + 1).toDouble();
    await tester.runAsync(
        () => Future<void>.delayed(const Duration(milliseconds: 200)));
    expect(bridge.inputTime, greaterThan(shownAt));
    expect(DateTime.now().millisecondsSinceEpoch - bridge.inputTime,
        greaterThan(guard.inMilliseconds));
    await tester.tap(send);
    await tester.pump(guard);
    await tester.pumpAndSettle();
    expect(sent.length, 0, reason: 'Delayed remote click must not send');
    expect(checks.last, cutoff);
    expect(cutoff, lessThanOrEqualTo(shownAt));
    expect(send, findsNothing);

    for (final state in [
      AppLifecycleState.inactive,
      AppLifecycleState.hidden
    ]) {
      await request();
      await tester.tap(send);
      await _lifecycle(tester, state);
      await tester.pump(guard);
      await _lifecycle(tester, AppLifecycleState.resumed);
      await tester.pumpAndSettle();
      expect(sent, isEmpty);
      expect(send, findsNothing);
    }

    await request();
    await tester.tap(send);
    await tester.tap(send);
    await tester.pump(guard);
    await tester.pumpAndSettle();
    expect(sent, [
      ['send', '', files]
    ]);
    expect(send, findsNothing);
  });

  testWidgets(
      'CM checks fresh input against the original file and folder gestures',
      (tester) async {
    await tester.pumpWidget(
        MaterialApp(navigatorKey: globalKey, home: const Scaffold()));
    final sent = <String>[];
    final starts = <int>[];
    int picks = 0;
    final session = SessionDrop(
      peer: '123',
      dialogs: OverlayDialogManager(),
      enabled: () => true,
      checkGesture: (start) {
        starts.add(start);
        return checkCmDropGesture(7, start, blocked: () => false);
      },
      chooseFiles: () async {
        picks++;
        return FilePickerResult(
            [PlatformFile(name: 'a', path: path.absolute('a'), size: 1)]);
      },
      chooseDirectory: () async {
        picks++;
        return path.absolute('folder');
      },
      onAction: (action, _, __) async => sent.add(action),
    );
    Future<void> checkInput() async {
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 120));
    }

    for (final time in [-1.0, double.nan, double.infinity, double.maxFinite]) {
      bridge.inputTime = time;
      session.pickFiles();
      await checkInput();
    }
    expect(picks, 0);
    for (final noReply in [false, true]) {
      bridge.inputTime = 0;
      starts.clear();
      session.pickFiles();
      await checkInput();
      // Exactly at the cutoff is not old enough, even after the picker.
      bridge.inputTime = noReply ? -1.0 : starts.first.toDouble() - 120;
      await checkInput();
      expect(starts, [starts.first, starts.first]);
      expect(sent, isEmpty);
    }
    expect(picks, 2);

    session.update(_offer);
    await tester.pumpAndSettle();
    bridge.inputTime = -1;
    for (final choice in ['Decline', 'Accept']) {
      await tester.tap(find.text(choice));
      await checkInput();
      expect(sent, isEmpty);
    }
    expect(picks, 2);
    for (final noReply in [false, true]) {
      bridge.inputTime = 0;
      starts.clear();
      await tester.tap(find.text('Accept'));
      await checkInput();
      bridge.inputTime = noReply ? -1.0 : starts.first.toDouble();
      await checkInput();
      expect(starts, [starts.first, starts.first]);
      expect(sent, isEmpty);
    }
    bridge.inputTime = 0;
    await tester.tap(find.text('Accept'));
    await checkInput();
    await checkInput();
    await tester.pumpAndSettle();
    expect(sent, ['accept']);
    expect(find.text('Accept'), findsNothing);
  });

  testWidgets(
      'one-way CM receives after a later login without resetting local permissions',
      (tester) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(300, 490);
    addTearDown(tester.view.resetDevicePixelRatio);
    addTearDown(tester.view.resetPhysicalSize);
    await tester.pumpWidget(MaterialApp(
      theme: MyTheme.lightTheme,
      builder: BotToastInit(),
      navigatorKey: globalKey,
      home: const Scaffold(),
    ));
    final sent = <List>[];
    final folder = path.absolute('chosen');
    var picks = 0;
    final cm = _Connection();
    final model = FfiModel(WeakReference<FFI>(cm));
    final handle = model.startEventListener(cm.sessionId, '');
    final client =
        Client(7, true, false, false, 'A', '987654321', true, false, false)
          ..file = true;
    cm.serverModel.clients.add(client);
    for (final reverse in [true, false]) {
      await handle({
        'name': 'add_connection',
        'client': jsonEncode({
          ...client.toJson(),
          'file': false,
          'keyboard': false,
          'session_drop': true,
          'session_drop_send': reverse,
        }),
      });
      expect(client.sessionDropSend, reverse);
    }
    final session = SessionDrop(
      peer: client.peerId,
      dialogs: cm.dialogManager,
      enabled: () => client.sessionDrop && client.file && client.keyboard,
      sendAllowed: () => client.sessionDropSend,
      chooseDirectory: () async => ++picks == 1 ? null : folder,
      onAction: (action, offer, paths) async =>
          sent.add([action, offer, paths]),
    );
    model.onSessionDrop = session.update;
    session.send([folder]);
    expect(sent, isEmpty);
    for (final choice in ['Decline', 'Accept', 'Accept']) {
      await handle(_offer);
      await tester.pumpAndSettle();
      expect(find.text('Accept files from 987654321?'), findsOneWidget);
      expect(find.text('shared/report.pdf'), findsOneWidget);
      expect(find.text('Total: 2 · 2.00 KB'), findsOneWidget);
      await tester.tap(find.text(choice));
      await tester.pumpAndSettle();
      if (choice == 'Decline') expect(picks, 0);
    }
    final saved = path.join(folder, 'RustDesk-unique');
    await handle({..._offer, 'state': 'done', 'folder': saved});
    await tester.pumpAndSettle();
    expect(find.textContaining(saved), findsOneWidget);
    expect(sent, [
      ['cancel', _offer['offer'], []],
      ['cancel', _offer['offer'], []],
      [
        'accept',
        _offer['offer'],
        [folder]
      ],
    ]);
    await tester.pump(const Duration(seconds: 7));
    await tester.pumpAndSettle();
  });

  testWidgets('neither local picker can submit into a reconnected session',
      (tester) async {
    await tester.pumpWidget(
        MaterialApp(navigatorKey: globalKey, home: const Scaffold()));
    var round = 1;
    final sent = <String>[];
    final session = SessionDrop(
      peer: '123',
      dialogs: OverlayDialogManager(),
      enabled: () => true,
      recoveryRound: () => round,
      chooseFiles: () async {
        round++;
        return FilePickerResult(
            [PlatformFile(name: 'a', path: path.absolute('a'), size: 1)]);
      },
      chooseDirectory: () async {
        round++;
        return path.absolute('folder');
      },
      onAction: (action, _, __) async => sent.add(action),
    );
    session.pickFiles();
    await tester.pump();
    session.update({..._offer, 'id': ''});
    await tester.pumpAndSettle();
    await tester.tap(find.text('Accept'));
    await tester.pumpAndSettle();
    expect(round, 3);
    expect(sent, isEmpty);
  });

  testWidgets(
      'Windows to Linux keeps hover local and commits once to the original tab only',
      (tester) async {
    const channel = MethodChannel('rustdesk/remote-file-drop');
    const files = [r'C:\chosen.txt'];
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(channel, (_) async => null);
    final sent = <List>[];
    var selected = 0;
    final tabs = List.generate(
        2,
        (i) => WindowsFileDrop(
              enabled: () => false,
              sessionDropEnabled: () => selected == i,
              sendSessionDrop: (paths) => sent.add([i, paths]),
              mapPoint: (p) => Point(p.dx, p.dy),
              send: (_, __, ___, ____, _____) =>
                  fail('Unexpected Explorer offer'),
              showError: fail,
            )..attach());
    addTearDown(() {
      for (final tab in tabs) {
        tab.dispose();
      }
      messenger.setMockMethodCallHandler(channel, null);
    });
    Future<void> showTab(int index) {
      selected = index;
      return tester.pumpWidget(MaterialApp(
        home: Listener(
            key: tabs[index].canvasKey, behavior: HitTestBehavior.opaque),
      ));
    }

    Future<bool> event(String action, int gesture, int point) async {
      final reply = await messenger.handlePlatformMessage(
          channel.name,
          channel.codec.encodeMethodCall(MethodCall(action, [
            gesture,
            point,
            20,
            20,
            if (action == 'enter') files,
          ])),
          null);
      return channel.codec.decodeEnvelope(reply!) as bool;
    }

    await showTab(0);
    expect(await event('enter', 1, 1), isTrue);
    await showTab(1);
    expect(await event('probe', 1, 2), isFalse);
    await event('commit', 1, 2);
    expect(await event('enter', 3, 3), isTrue);
    expect(await event('over', 3, 4), isTrue);
    expect(await event('probe', 3, 5), isTrue);
    expect(sent, isEmpty);
    await event('commit', 3, 5);
    await event('commit', 3, 5);
    expect(sent, [
      [1, files]
    ]);
  });
}
