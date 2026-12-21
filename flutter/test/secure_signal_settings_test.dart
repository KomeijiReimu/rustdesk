import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/connection_settings.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/generated_bridge.dart' show RustdeskImpl;
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _Binding extends Fake implements RustdeskImpl {
  final options = <String, String>{};
  final local = <String, String>{};
  final fixed = <String>{};
  final writes = <(String, String)>[];

  @override
  String mainGetOptionSync({required String key, dynamic hint}) =>
      options[key] ?? '';
  @override
  String mainGetLocalOption({required String key, dynamic hint}) =>
      local[key] ?? '';
  @override
  Future<void> mainSetOption(
      {required String key, required String value, dynamic hint}) async {
    writes.add((key, value));
  }

  @override
  Future<void> mainSetLocalOption(
      {required String key, required String value, dynamic hint}) async {
    local[key] = value;
  }

  @override
  bool isDisableSettings({dynamic hint}) => false;
  @override
  bool isDisableAb({dynamic hint}) => true;
  @override
  bool isDisableAccount({dynamic hint}) => true;
  @override
  bool isDisableGroupPanel({dynamic hint}) => true;
  @override
  String getLocalFlutterOption({required String k, dynamic hint}) => '';
  @override
  String mainGetBuildinOption({required String key, dynamic hint}) => '';
  @override
  bool mainIsOptionFixed({required String key, dynamic hint}) =>
      fixed.contains(key);
  @override
  String translate(
      {required String name, required String locale, dynamic hint}) {
    return name.replaceAll(RegExp('[{}]'), '');
  }
}

void main() {
  late _Binding binding;
  const contextKey = 'secure-signal-context';
  const scope = 'private.example:21116';
  final tokenA = '0a' * 32;
  final tokenB = '1b' * 32;
  final first = '$tokenA|$scope';
  final changed = '$tokenB|$scope';
  const methods = [
    kOptionEnableUdpPunch,
    kOptionEnableIpv6Punch,
    kOptionEnableWebrtc,
  ];

  setUp(() {
    binding = _Binding();
    platformFFI.setBindingForTesting(binding);
  });

  test('Host lock defaults and public connection preferences', () async {
    expect(mainGetBoolOptionSync(kOptionEnableLockOnDisconnect), isTrue);
    expect(mainGetBoolOptionSync(kOptionAllowLockOnConnect), isFalse);
    final signal = SecureSignalSettings();
    expect(signal.hint, isEmpty);
    for (final key in methods) {
      expect(signal.getOption(key), isTrue);
      await signal.setOption(key, false);
      expect(binding.local[key], 'N');
    }
    expect(binding.writes, isEmpty);
  });

  test('Each direct method and public STUN need separate consent', () async {
    for (final key in [...methods, kOptionSecureSignalPublicStun]) {
      final stun = key == kOptionSecureSignalPublicStun;
      final command = stun ? key : 'secure-signal-consent-$key';
      binding.options[contextKey] = first;
      final signal = SecureSignalSettings();
      expect(signal.hint, isEmpty);
      expect(signal.summary, isNot(contains(scope)));
      expect(signal.getOption(key), isFalse);
      expect(binding.writes, isEmpty);
      await signal.setOption(key, true);

      binding.options[contextKey] = changed;
      final values = stun ? binding.options : binding.local;
      values[key] = 'Y';
      await signal.setOption(key, false);
      final refreshed = SecureSignalSettings();
      expect(refreshed.getOption(key), isTrue);
      await refreshed.setOption(key, false);
      expect(binding.writes, [(command, '$tokenA|Y'), (command, '$tokenB|N')]);
      binding.writes.clear();
      values.remove(key);
    }
    await mainSetLocalBoolOption(kOptionEnableTcpPunch, false);
    expect(binding.local, {kOptionEnableTcpPunch: 'N'});
  });

  test('Stale or malformed controls never write local or server preferences',
      () async {
    for (final (displayed, current) in [
      (first, '$tokenB|other.example:21116'),
      (first, changed),
      ('', first),
      (first, ''),
      (first, 'bad|$scope'),
      for (final bad in [
        'bad|$scope',
        '${tokenA.toUpperCase()}|$scope',
        '$tokenA|',
      ])
        (bad, bad),
    ]) {
      binding.options[contextKey] = displayed;
      final signal = SecureSignalSettings();
      binding.options[contextKey] = current;
      for (final key in [...methods, kOptionSecureSignalPublicStun]) {
        await signal.setOption(key, true);
      }
      expect(binding.local, isEmpty);
      expect(binding.writes, isEmpty);
    }
  });

  testWidgets('Forgetting a key checks the context before and after the dialog',
      (tester) async {
    binding.options.addAll({
      contextKey: first,
      kOptionSecureSignalEnrolled: 'Y',
      'secure-signal-key-mismatch': 'Y',
    });
    final signal = SecureSignalSettings();
    expect(signal.hint, contains('Check your server settings first.'));
    expect(signal.canForget, isTrue);
    for (final key in [...methods, kOptionSecureSignalPublicStun]) {
      expect(signal.canChange(key), isFalse);
    }
    binding.options[contextKey] = changed;
    await signal.forgetKey();
    expect(binding.writes, isEmpty);

    isTest = true;
    await initGlobalFFI();
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      theme: MyTheme.lightTheme,
      home: const Scaffold(),
    ));
    addTearDown(gFFI.dialogManager.dismissAll);
    for (final changeDuringDialog in [true, false]) {
      final response = SecureSignalSettings().forgetKey();
      await tester.pumpAndSettle();
      expect(find.text('Forget this server key?'), findsOneWidget);
      expect(tester.widget<SelectableText>(find.byType(SelectableText)).data,
          scope);
      expect(binding.writes, isEmpty);
      if (changeDuringDialog) binding.options[contextKey] = first;
      await tester.tap(find.text('Forget'));
      await tester.pump();
      await response;
      await tester.pump(const Duration(seconds: 4));
    }
    expect(binding.writes, [(kOptionSecureSignalEnrolled, '$tokenA|')]);
    binding.fixed.add(kOptionSecureSignalEnrolled);
    expect(SecureSignalSettings().canForget, isFalse);
  });

  testWidgets('small screens can review services before granting a single method',
      (tester) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(320, 400);
    addTearDown(tester.view.reset);
    binding.options.addAll({
      contextKey: first,
      'local-ip-addr': '198.18.1.23',
      'lan-ip-addrs': '192.168.1.2,10.0.0.8',
    });
    for (final invalid in ['', 'not json', '{}']) {
      binding.options['public-stun-servers'] = invalid;
      expect(SecureSignalSettings().publicStunServers, isEmpty);
    }
    binding.options['public-stun-servers'] = '["stun:one.example:1234"]';
    binding.fixed.add(kOptionEnableIpv6Punch);
    isTest = true;
    await initGlobalFFI();
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      theme: MyTheme.lightTheme,
      home: const Scaffold(),
    ));
    addTearDown(gFFI.dialogManager.dismissAll);
    Future<void> tap(String title) async {
      final target = find.text(title).last;
      await tester.ensureVisible(target);
      await tester.pumpAndSettle();
      await tester.tap(target);
      await tester.pumpAndSettle();
    }

    final dialog = showConnectionSettings();
    await tester.pumpAndSettle();
    expect(find.text('Connection address: 198.18.1.23\nLAN addresses: 192.168.1.2, 10.0.0.8'),
        findsOneWidget);
    expect(find.text('Enable UDP hole punching'), findsNothing);
    await tap('Advanced settings');
    expect(find.textContaining(scope), findsNothing);
    expect(find.textContaining('one.example'), findsNothing);
    final ipv6 = find.widgetWithText(SwitchListTile, 'Enable IPv6 P2P connection');
    expect(tester.widget<SwitchListTile>(ipv6).onChanged, isNull);
    await tap('View services');
    expect(find.text('stun:one.example:1234'), findsOneWidget);
    await tap('Close');
    await tap('Allow public STUN servers');
    expect(find.text(scope), findsOneWidget);
    expect(find.textContaining('will also require WebRTC'), findsOneWidget);
    await tap('Cancel');
    expect(binding.writes, isEmpty);
    await tap('Enable UDP hole punching');
    expect(find.textContaining('may see your public IP address'), findsOneWidget);
    await tap('Enable');
    expect(binding.writes, [('secure-signal-consent-$kOptionEnableUdpPunch', '$tokenA|Y')]);
    await tap('Close');
    await dialog;
    expect(tester.takeException(), isNull);
  });
}
