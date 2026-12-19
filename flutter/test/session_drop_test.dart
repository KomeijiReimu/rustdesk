import 'dart:async';
import 'dart:convert';
import 'dart:math';

import 'package:bot_toast/bot_toast.dart';
import 'package:file_picker/file_picker.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/remote_input.dart';
import 'package:flutter_hbb/desktop/pages/server_page.dart' show CmDropSurface;
import 'package:flutter_hbb/desktop/widgets/session_drop.dart';
import 'package:flutter_hbb/desktop/widgets/windows_file_drop.dart';
import 'package:flutter_hbb/generated_bridge.dart' show RustdeskImpl;
import 'package:flutter_hbb/main.dart' show hideCmWindow, showCmWindow;
import 'package:flutter_hbb/models/chat_model.dart' show ChatModel;
import 'package:flutter_hbb/models/input_model.dart' show InputModel;
import 'package:flutter_hbb/models/model.dart'
    show CanvasModel, Display, FFI, FfiModel;
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/models/server_model.dart' show Client, ServerModel;
import 'package:flutter_test/flutter_test.dart' hide isLinux;
import 'package:path/path.dart' as path;
import 'package:provider/provider.dart';

class _Binding extends Fake implements RustdeskImpl {
  double inputTime = 0;
  final cmDrops = <List>[];
  final fileDrags = <List>[];
  VoidCallback? onFileDrag;

  @override
  void sessionWindowsFileDrag({
    required SessionID sessionId,
    required int offerId,
    required String action,
    required int x,
    required int y,
    required List<String> paths,
    dynamic hint,
  }) {
    fileDrags.add([sessionId, action, offerId, x, y, paths]);
    onFileDrag?.call();
  }

  @override
  Future<void> cmDrop({
    required int connId,
    required String action,
    required String offer,
    required List<String> paths,
    dynamic hint,
  }) async => cmDrops.add([connId, action, offer, paths]);

  @override
  String mainGetLocalOption({required String key, dynamic hint}) => 'Y';
  @override
  String getLocalFlutterOption({required String k, dynamic hint}) => '';
  @override
  bool isDisableAb({dynamic hint}) => true;
  @override
  bool isDisableGroupPanel({dynamic hint}) => true;
  @override
  bool mainHideDock({dynamic hint}) => true;
  @override
  bool isIncomingOnly({dynamic hint}) => false;
  @override
  bool isOutgoingOnly({dynamic hint}) => false;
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
  bool closed = false;
  @override
  late final chatModel = ChatModel(WeakReference<FFI>(this));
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

void main() {
  late _Binding bridge;
  setUp(() {
    isTest = true;
    bridge = _Binding();
    platformFFI.setBindingForTesting(bridge);
  });

  testWidgets('only a visible canvas forwards the global drop point and paths',
      (tester) async {
    final sent = <List>[];
    final remote = _Connection();
    final model = remote.ffiModel;
    model.pi.platform = 'Linux';
    model.pi.displays.add(Display());
    model.pi.isSet.value = true;
    model.pi.platformAdditions['session_drop'] = true;
    final files = [path.absolute('local file.txt')];
    final session = SessionDrop(
      peer: 'canvas',
      dialogs: OverlayDialogManager(),
      enabled: () => model.acceptsSessionDrop,
      chooseFiles: () async => FilePickerResult(
          [PlatformFile(name: 'local file.txt', path: files.single, size: 1)]),
      onAction: (action, _, paths) async => sent.add([action, paths]),
    );
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetDevicePixelRatio);
    Future<void> render(bool forward) => tester.pumpWidget(MaterialApp(
          builder: BotToastInit(),
          home: Scaffold(body: Stack(fit: StackFit.expand, children: [
            SessionDropTarget(
              session: session,
              canvasDropAllowed: () => model.acceptsSessionCanvasDrop,
              onCanvasDrop: forward ? (p, paths) => sent.add([p, paths]) : null,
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
            const Center(
              child: SizedBox.square(
                  dimension: 100,
                  child: Listener(behavior: HitTestBehavior.opaque)),
            ),
          ])),
        ));
    const point = Offset(120, 120);
    await render(true);
    await _drop(tester, point, files);
    model.waitForFirstImage.value = false;
    await _drop(tester, const Offset(10, 10), files);
    await _drop(tester, tester.getCenter(find.byType(Center).last), files);
    expect(sent, isEmpty);
    model.pi.platformAdditions['desktop_drop'] = true;
    await _drop(tester, point, files);
    await tester.pumpAndSettle();
    expect(sent, isEmpty);
    expect(find.textContaining('This location does not accept file drops.'),
        findsOneWidget);
    session.pickFiles();
    await tester.pump(const Duration(seconds: 4));
    await tester.pumpAndSettle();
    expect(sent.single, ['send', files]);
    sent.clear();
    model.pi.platformAdditions['desktop_drop_target'] = true;
    await _drop(tester, point, files, onHover: () => expect(sent, isEmpty));
    model.pi.platformAdditions.remove('desktop_drop_target');
    model.pi.platform = 'Windows';
    model.pi.platformAdditions['windows_file_drop_v1'] = true;
    expect(model.acceptsSessionCanvasDrop, isTrue);
    model.pi.platform = 'Linux';
    model.pi.platformAdditions.remove('desktop_drop');
    await render(false);
    await _drop(tester, point, files);
    expect(sent, [
      [point, files],
      ['send', files],
    ]);
  });

  testWidgets('only an active drag replaces the CM and sends to its own client',
      (tester) async {
    const native = MethodChannel('rustdesk/cm-drop-bar');
    const wm = MethodChannel('window_manager');
    final messenger = tester.binding.defaultBinaryMessenger;
    final previous = desktopType;
    desktopType = DesktopType.cm;
    final calls = <String>[];
    messenger.setMockMethodCallHandler(wm, (call) async {
      calls.add(call.method);
      return null;
    });
    messenger.setMockMethodCallHandler(native, (call) async {
      calls.add('${call.method}:${call.arguments}');
      return true;
    });
    final cm = _Connection();
    final model = cm.serverModel;
    addTearDown(() {
      model.dispose();
      desktopType = previous;
      messenger.setMockMethodCallHandler(wm, null);
      messenger.setMockMethodCallHandler(native, null);
    });
    void connect(int id, {bool ready = false}) {
      final client = Client(
          id, true, false, false, 'A', 'peer$id', true, false, false)
        ..file = true
        ..sessionDrop = ready
        ..sessionDropSend = ready;
      model.addConnection({'client': jsonEncode(client.toJson())});
    }

    connect(7);
    connect(8);
    await tester.pump();
    model.hideCm = false;
    connect(7, ready: true);
    connect(8, ready: true);
    await tester.pump(const Duration(seconds: 4));
    expect(calls, ['minimize']);
    final selected = model.clients.last;
    expect(model.canUseSessionDrop(selected), isTrue);
    await tester.pumpWidget(MaterialApp(
      home: Scaffold(
        body: ChangeNotifierProvider.value(
          value: model,
          child: const CmDropSurface(child: Text('Connection controls')),
        ),
      ),
    ));
    expect(find.byType(SessionDropTarget), findsNothing);
    final drag = {..._offer, 'state': 'drag'};
    model.onSessionDrag(drag);
    await tester.pump();
    expect(find.text('Connection controls'), findsNothing);
    expect(model.canUseSessionDrop(selected), isTrue);
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(360, 64);
    addTearDown(tester.view.resetDevicePixelRatio);
    addTearDown(tester.view.resetPhysicalSize);
    await tester.pump();
    final bar = find.text('Drop files to send to peer7');
    await tester.tap(bar);
    expect(bridge.cmDrops, isEmpty);
    expect(cm.dialogManager.hasOpenDialogs.value, isFalse);
    final files = [path.absolute('local file.txt'), path.absolute('folder')];
    final point = tester.getCenter(bar);
    await _drop(tester, point, files, onHover: () => expect(bridge.cmDrops, isEmpty));
    await _drop(tester, point, files);
    await tester.pump();
    expect(bridge.cmDrops, [
      [7, 'drag', _offer['offer'], files]
    ]);
    expect(calls, ['minimize', 'show:${_offer['offer']}', 'hide:${_offer['offer']}']);
    tester.view.physicalSize = const Size(300, 490);
    await tester.pump();
    expect(find.text('Connection controls'), findsOneWidget);
    expect(find.byType(SessionDropTarget), findsNothing);
  });

  testWidgets('legacy show restores the CM and requires a separate local Send',
      (tester) async {
    const wm = MethodChannel('window_manager');
    final messenger = tester.binding.defaultBinaryMessenger;
    final previous = desktopType;
    desktopType = DesktopType.cm;
    final cm = _Connection();
    final model = cm.serverModel;
    var minimized = true;
    var visible = true;
    messenger.setMockMethodCallHandler(wm, (call) async {
      if (call.method == 'isMinimized') return minimized;
      if (call.method == 'restore') minimized = false;
      if (call.method == 'isVisible') return visible;
      if (call.method == 'getOpacity') return 1.0;
      return null;
    });
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(300, 490);
    addTearDown(() {
      model.dispose();
      desktopType = previous;
      messenger.setMockMethodCallHandler(wm, null);
      tester.view.reset();
    });
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      home: const Scaffold(),
    ));
    for (final id in [7, 8]) {
      final client = Client(id, true, false, false, 'A', 'peer$id', true, false, false)
        ..file = true
        ..sessionDrop = true
        ..sessionDropSend = true;
      model.addConnection({'client': jsonEncode(client.toJson())});
    }
    await tester.pump();
    Future<void> show() => model.showLegacySendBar(7, (client, tag) => SessionDrop(
          peer: client.peerId,
          dialogs: cm.dialogManager,
          enabled: () => model.canUseSessionDrop(client),
          sendAllowed: () => client.sessionDropSend,
          checkGesture: (start) => checkCmDropGesture(client.id, start,
              blocked: () => false),
          onAction: (action, offer, paths) => bridge.cmDrop(
              connId: client.id, action: action, offer: offer, paths: paths),
        ).showLegacyBar(tag));
    await show();
    expect(bridge.cmDrops.single, [7, 'unavailable', '', []]);
    expect(minimized, isTrue);
    model.hideCm = false;
    visible = false;
    await show();
    expect(bridge.cmDrops.last, [7, 'unavailable', '', []]);
    expect(bridge.cmDrops, hasLength(2));
    bridge.cmDrops.clear();
    visible = true;
    minimized = true;
    final files = [path.absolute('report.txt')];
    for (final (local, state) in const [
      (false, AppLifecycleState.resumed),
      (true, AppLifecycleState.inactive),
      (true, AppLifecycleState.resumed),
    ]) {
      unawaited(show());
      await tester.pumpAndSettle();
      expect(minimized, isFalse);
      final bar = find.text('Drop files to send to peer7');
      expect(bar, findsOneWidget);
      bridge.inputTime = DateTime.now().millisecondsSinceEpoch.toDouble();
      await _drop(tester, tester.getCenter(bar), files);
      await tester.pump(const Duration(milliseconds: 120));
      await tester.pump(const Duration(milliseconds: 121));
      await tester.pumpAndSettle();
      expect(find.text('Send files to peer7?'), findsOneWidget);
      expect(find.text('report.txt'), findsOneWidget);
      expect(bridge.cmDrops, isEmpty);
      await messenger.handlePlatformMessage(SystemChannels.lifecycle.name,
          SystemChannels.lifecycle.codec.encodeMessage(state.toString()), null);
      expect(tester.binding.lifecycleState, state);
      bridge.inputTime = local ? 0 : DateTime.now().millisecondsSinceEpoch.toDouble();
      await tester.tap(find.text('Send'));
      await tester.pump(const Duration(milliseconds: 120));
      await tester.pumpAndSettle();
      if (!local || state != AppLifecycleState.resumed) {
        expect(bridge.cmDrops, isEmpty);
      }
    }
    expect(bridge.cmDrops.single, [7, 'send', '', files]);
  });

  testWidgets('late native replies and stale drag ends cannot rebind a drop',
      (tester) async {
    const channel = MethodChannel('rustdesk/cm-drop-bar');
    final messenger = tester.binding.defaultBinaryMessenger;
    final previous = desktopType;
    desktopType = DesktopType.cm;
    final cm = _Connection();
    final model = cm.serverModel;
    final client = Client(7, true, false, false, 'A', 'peer', true, false, false)
      ..file = true
      ..sessionDrop = true
      ..sessionDropSend = true;
    model.clients.add(client);
    final firstShow = Completer<bool>();
    final calls = <String>[];
    messenger.setMockMethodCallHandler(channel, (call) async {
      calls.add('${call.method}:${call.arguments}');
      if (call.method == 'show' && call.arguments == '1') return firstShow.future;
      return call.arguments != '4';
    });
    addTearDown(() {
      model.dispose();
      desktopType = previous;
      messenger.setMockMethodCallHandler(channel, null);
    });
    void drag(String token, {String state = 'drag', String id = '7'}) =>
        model.onSessionDrag({'id': id, 'offer': token, 'state': state});
    drag('1');
    model.hideCm = false;
    drag('0');
    drag('1', id: '8');
    client.keyboard = false;
    drag('1');
    client.keyboard = true;
    expect(model.sessionDropBarActive, isFalse);
    drag('1');
    await tester.pump();
    final first = model.sessionDropBar!;
    expect(model.canDropOnBar(first), isFalse);
    drag('2');
    drag('1', state: 'drag_end');
    firstShow.complete(true);
    await tester.pump();
    expect(calls, ['show:1', 'hide:1', 'show:2']);
    expect(model.canDropOnBar(first), isFalse);
    expect(model.canDropOnBar(model.sessionDropBar!), isTrue);
    cm.dialogManager.hasOpenDialogs.value = true;
    await tester.pump();
    expect(calls.last, 'hide:2');
    cm.dialogManager.hasOpenDialogs.value = false;
    drag('3');
    await tester.pump();
    model.clients[0] = Client.fromJson(client.toJson());
    expect(model.canDropOnBar(model.sessionDropBar!), isFalse);
    drag('3', state: 'drag_end');
    await tester.pump();
    expect(calls.last, 'hide:3');
    drag('4');
    await tester.pump();
    expect(model.sessionDropBarActive, isFalse);
  });

  testWidgets('controller offers open one folder picker and save directly',
      (tester) async {
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      builder: BotToastInit(),
      home: const Scaffold(),
    ));
    final sent = <List>[];
    final folder = path.absolute('chosen');
    var choice = Completer<String?>();
    int picks = 0;
    int round = 1;
    var enabled = true;
    final session = SessionDrop(
      peer: 'A',
      dialogs: OverlayDialogManager(),
      enabled: () => enabled,
      recoveryRound: () => round,
      chooseFiles: () async {
        round++;
        return FilePickerResult(
            [PlatformFile(name: 'a', path: path.absolute('a'), size: 1)]);
      },
      chooseDirectory: () {
        picks++;
        return choice.future;
      },
      onAction: (action, offer, paths) async => sent.add([action, offer, paths]),
    );
    session.update(_offer);
    session.update(_offer);
    expect(picks, 1);
    expect(session.dialogs.hasOpenDialogs.value, isFalse);
    choice.complete(folder);
    await tester.pump();
    session.update(_offer);
    expect(picks, 1);
    for (final answer in [null, 'relative']) {
      choice = Completer<String?>();
      session.update({..._offer, 'offer': '$picks'});
      choice.complete(answer);
      await tester.pump();
    }
    choice = Completer<String?>();
    session.update({..._offer, 'offer': '3'});
    await tester.pump(const Duration(minutes: 2));
    choice.complete(folder);
    await tester.pump();
    choice = Completer<String?>();
    session.update({..._offer, 'offer': '4'});
    session.update({..._offer, 'offer': '4', 'state': 'cancelled'});
    choice.complete(folder);
    await tester.pumpAndSettle();
    expect(find.textContaining('File transfer cancelled'), findsOneWidget);
    choice = Completer<String?>();
    session.update({..._offer, 'offer': '5'});
    round++;
    choice.complete(folder);
    await tester.pump(const Duration(seconds: 4));
    await tester.pumpAndSettle();
    choice = Completer<String?>();
    session.update({..._offer, 'offer': '6'});
    enabled = false;
    session.update({..._offer, 'offer': '7'});
    enabled = true;
    choice.complete(folder);
    await tester.pump();
    session.pickFiles();
    await tester.pump();
    expect(sent, [
      ['save', _offer['offer'], [folder]],
      ['cancel', '1', []],
      ['cancel', '2', []],
      ['cancel', '3', []],
      ['cancel', '7', []],
    ]);
    session.dispose();
  });

  testWidgets('progress and cancel stay bound to the active transfer',
      (tester) async {
    final sent = <List>[];
    final session = SessionDrop(
      peer: 'A',
      dialogs: OverlayDialogManager(),
      enabled: () => true,
      onAction: (action, offer, paths) async => sent.add([action, offer, paths]),
    );
    await tester.pumpWidget(MaterialApp(
      home: Scaffold(body: session.buildProgress()),
    ));
    session.update({..._offer, 'state': 'receiving'});
    session.update({..._offer, 'state': 'progress', 'transferred': '1024'});
    session.update({..._offer, 'state': 'progress', 'offer': '1', 'transferred': '0'});
    await tester.pump();
    final progress = find.byType(LinearProgressIndicator);
    expect(tester.widget<LinearProgressIndicator>(progress).value, 0.5);
    expect(find.text('1.00 KB / 2.00 KB'), findsOneWidget);
    await tester.tap(find.text('Cancel'));
    await tester.pump();
    expect(progress, findsNothing);
    expect(sent, [
      ['cancel', _offer['offer'], []]
    ]);
    session.update({..._offer, 'state': 'sending', 'offer': '2'});
    await tester.pump();
    expect(progress, findsOneWidget);
    session.dispose();
    await tester.pump();
    expect(progress, findsNothing);
  });

  testWidgets('a refused target clears only its own transfer, even off tab',
      (tester) async {
    var active = true;
    final session = SessionDrop(
      peer: 'A',
      dialogs: OverlayDialogManager(),
      enabled: () => active,
      onAction: (_, __, ___) async => fail('Unexpected session action'),
    );
    await tester.pumpWidget(MaterialApp(
      builder: BotToastInit(),
      home: Scaffold(body: session.buildProgress()),
    ));
    final progress = find.byType(LinearProgressIndicator);
    final message = find.textContaining(dropTargetUnavailable);
    final sending = {..._offer, 'state': 'sending', 'transferred': '0'};
    final refused = {..._offer, 'state': 'target_unavailable'};
    session.update(sending);
    session.update({...refused, 'offer': '1'});
    session.update({...refused, 'id': '8'});
    await tester.pumpAndSettle();
    expect(progress, findsOneWidget);
    expect(message, findsNothing);
    session.update({...refused, 'offer': '0'});
    await tester.pumpAndSettle();
    expect(progress, findsOneWidget);
    expect(message, findsOneWidget);
    await tester.pump(const Duration(seconds: 4));
    active = false;
    session.update(refused);
    await tester.pumpAndSettle();
    expect(progress, findsNothing);
    expect(message, findsNothing);
    active = true;
    session.update(sending);
    session.update(refused);
    await tester.pumpAndSettle();
    expect(progress, findsNothing);
    expect(message, findsOneWidget);
    expect(find.textContaining('File transfer cancelled'), findsNothing);
    await tester.pump(const Duration(seconds: 4));
    await tester.pumpAndSettle();
    session.dispose();
  });

  testWidgets('OLE hover and early end stay separate from transfer progress',
      (tester) async {
    final remote = _Connection();
    final model = remote.ffiModel;
    final feedback = <List>[];
    final session = SessionDrop(
      peer: 'A',
      dialogs: remote.dialogManager,
      enabled: () => true,
      onAction: (_, __, ___) async => fail('Unexpected session action'),
    );
    await tester.pumpWidget(MaterialApp(
      home: Scaffold(body: session.buildProgress()),
    ));
    model.onWindowsFileDrag =
        (id, state, error) => feedback.add([id, state, error]);
    model.onWindowsFileProgress = session.updateWindowsFileDrag;
    final handle = model.startEventListener(remote.sessionId, 'A');
    const drag = {'name': 'file_drag', 'offer_id': '42'};
    for (final state in ['copy', 'none']) {
      await handle({...drag, 'state': state});
    }
    await handle({...drag, 'state': 'end', 'error': 'Rejected'});
    await handle({...drag, 'state': 'progress', 'bytes': '4', 'transferred': '1'});
    final other = model.startEventListener(
        SessionID('00000000-0000-4000-8000-000000000001'), 'A');
    await other({...drag, 'state': 'sending'});
    await tester.pump();
    final progress = find.byType(LinearProgressIndicator);
    expect(progress, findsNothing);
    await handle({...drag, 'state': 'sending'});
    await tester.pump();
    expect(tester.widget<LinearProgressIndicator>(progress).value, isNull);
    for (final counters in [
      {'bytes': '0', 'transferred': '0'},
      {'bytes': '4', 'transferred': '1', 'indeterminate': 'true'},
    ]) {
      await handle({...drag, 'state': 'progress', ...counters});
      await tester.pump();
      expect(tester.widget<LinearProgressIndicator>(progress).value, isNull);
      expect(find.textContaining(' / '), findsNothing);
    }
    await handle({...drag, 'state': 'end', 'error': 'Interrupted'});
    await tester.pump();
    expect(progress, findsNothing);
    expect(feedback, [
      [42, 'copy', ''],
      [42, 'none', ''],
      [42, 'end', 'Rejected'],
      [42, 'end', 'Interrupted'],
    ]);
    session.dispose();
  });

  testWidgets('OLE cancel targets its owner alongside a reverse session drop',
      (tester) async {
    final remote = _Connection();
    final model = remote.ffiModel;
    final sent = <List>[];
    var selected = true;
    final session = SessionDrop(
      peer: 'A',
      dialogs: remote.dialogManager,
      enabled: () => true,
      windowsDropEnabled: () => selected,
      onAction: (action, offer, paths) async => sent.add([action, offer, paths]),
    );
    await tester.pumpWidget(MaterialApp(
      home: Scaffold(body: session.buildProgress()),
    ));
    model.onWindowsFileProgress = session.updateWindowsFileDrag;
    model.onSessionDrop = session.update;
    final handle = model.startEventListener(remote.sessionId, 'A');
    const drag = {'name': 'file_drag', 'offer_id': '42', 'bytes': '4096'};
    final reverse = {..._offer, 'offer': '42'};
    await handle({...reverse, 'state': 'receiving'});
    await handle({...reverse, 'state': 'progress', 'transferred': '1024'});
    await handle({...drag, 'state': 'sending', 'transferred': '0'});
    await handle({...drag, 'state': 'progress', 'transferred': '1024'});
    await handle({...drag, 'state': 'end', 'offer_id': '41'});
    await tester.pump();
    final progress = find.byType(LinearProgressIndicator);
    expect(tester.widgetList<LinearProgressIndicator>(progress).map((p) => p.value),
        [0.25, 0.5]);
    final cancel = find.widgetWithText(TextButton, 'Cancel');
    final stale = tester.widget<TextButton>(cancel.first).onPressed!;
    selected = false;
    stale();
    expect(bridge.fileDrags, isEmpty);
    selected = true;
    bridge.onFileDrag = () {
      unawaited(handle({...drag, 'state': 'end'}));
      unawaited(handle({...drag, 'state': 'sending', 'offer_id': '43'}));
    };
    await tester.tap(cancel.first);
    await tester.pump();
    stale();
    expect(progress, findsNWidgets(2));
    expect(bridge.fileDrags, [
      [remote.sessionId, 'cancel', 42, 0, 0, []]
    ]);
    expect(sent, isEmpty);
    await tester.tap(cancel.last);
    await tester.pump();
    expect(sent, [
      ['cancel', '42', []]
    ]);
    bridge.onFileDrag = session.dispose;
    await tester.tap(cancel);
    await handle({...drag, 'state': 'sending'});
    await tester.pump();
    expect(progress, findsNothing);
    expect(bridge.fileDrags.last, [remote.sessionId, 'cancel', 43, 0, 0, []]);
  });

  testWidgets('send bar guidance and requests match the remote capability',
      (tester) async {
    await tester.pumpWidget(MaterialApp(
      builder: BotToastInit(),
      navigatorKey: globalKey,
      home: const Scaffold(),
    ));
    final sent = <List>[];
    final session = SessionDrop(
      peer: 'A',
      dialogs: OverlayDialogManager(),
      enabled: () => true,
      onAction: (action, offer, paths) async => sent.add([action, offer, paths]),
    );
    const automaticTip = 'Drag files on the remote desktop. Drop them on the '
        'send bar that appears, then choose a folder on this device.';
    expect(remoteSendBarTooltip(automatic: true),
        'How to receive files\n$automaticTip');
    await session.showRemoteSendBar(automatic: true);
    await tester.pumpAndSettle();
    expect(sent, isEmpty);
    expect(find.textContaining(automaticTip), findsOneWidget);
    expect(find.textContaining('Someone there must confirm'), findsNothing);
    expect(remoteSendBarTooltip(automatic: false),
        startsWith('Show remote send bar\nDrop files on the send bar'));
    await session.showRemoteSendBar();
    await tester.pumpAndSettle();
    expect(find.textContaining('Someone there must confirm'), findsOneWidget);
    expect(sent, [
      ['show', '', []]
    ]);
    session.update({'id': '7', 'state': 'unavailable', 'offer': '0'});
    await tester.pumpAndSettle();
    expect(find.textContaining('The remote send bar is unavailable.'),
        findsOneWidget);
    await tester.pump(const Duration(seconds: 7));
    await tester.pumpAndSettle();
  });

  testWidgets(
      'CM checks fresh input against the original file and folder gestures',
      (tester) async {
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
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      builder: BotToastInit(),
      home: const Scaffold(),
    ));
    Future<void> checkInput() async {
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 120));
    }

    bridge.inputTime = DateTime.now().millisecondsSinceEpoch.toDouble();
    session.pickFiles();
    await checkInput();
    expect(picks, 0);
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
      checkGesture: (_) async => CmDropGesture.local,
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

  testWidgets(
      'Windows to Linux keeps hover local and commits once to the original tab only',
      (tester) async {
    const channel = MethodChannel('rustdesk/remote-file-drop');
    const files = [r'C:\chosen.txt'];
    tester.view.devicePixelRatio = 2;
    addTearDown(tester.view.resetDevicePixelRatio);
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(channel, (_) async => null);
    final sent = <List>[];
    var selected = 0;
    var targetAvailable = false;
    final tabs = List.generate(
        2,
        (i) => WindowsFileDrop(
              enabled: () => false,
              sessionDropEnabled: () => selected == i,
              canvasDropAllowed: () => targetAvailable,
              sendSessionDrop: (x, y, paths) => sent.add([i, x, y, paths]),
              mapPoint: (p) => Point(p.dx + 100, p.dy + 200),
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
        home: Scaffold(body: Stack(fit: StackFit.expand, children: [
          Listener(key: tabs[index].canvasKey, behavior: HitTestBehavior.opaque),
          tabs[index].buildAdvisory(dropTargetUnavailable),
        ])),
      ));
    }

    Future<bool> event(String action, int gesture, int point) async {
      final reply = await messenger.handlePlatformMessage(
          channel.name,
          channel.codec.encodeMethodCall(MethodCall(action, [
            gesture,
            point,
            point == 5 ? 44 : 20,
            point == 5 ? 62 : 20,
            if (action == 'enter') files,
          ])),
          null);
      return channel.codec.decodeEnvelope(reply!) as bool;
    }

    await showTab(0);
    expect(await event('enter', 10, 10), isFalse);
    await tester.pump();
    expect(find.text(dropTargetUnavailable), findsOneWidget);
    expect(await event('probe', 10, 11), isFalse);
    await event('commit', 10, 11);
    await tester.pump();
    expect(find.text(dropTargetUnavailable), findsNothing);
    expect(sent, isEmpty);
    targetAvailable = true;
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
      [1, 122, 231, files]
    ]);
  });

  testWidgets('Linux CM refresh tolerates only a destroyed window', (tester) async {
    const channel = MethodChannel('window_manager');
    final messenger = tester.binding.defaultBinaryMessenger;
    final previous = desktopType;
    desktopType = DesktopType.cm;
    addTearDown(() {
      desktopType = previous;
      messenger.setMockMethodCallHandler(channel, null);
    });
    await initGlobalFFI();
    var failAt = '';
    var code = 'window_destroyed';
    messenger.setMockMethodCallHandler(channel, (call) async {
      if (call.method == failAt) throw PlatformException(code: code);
      if (call.method == 'getOpacity') return 1.0;
      return false;
    });
    await hideCmWindow(isStartup: true);
    failAt = 'getOpacity';
    await showCmWindow();
    await hideCmWindow();
    failAt = 'setOpacity';
    await hideCmWindow();
    code = 'other_error';
    await expectLater(hideCmWindow(), throwsA(isA<PlatformException>()));
  }, skip: !isLinux);
}
