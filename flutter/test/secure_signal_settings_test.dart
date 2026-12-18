import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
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
    if (name == 'secure-signal-enable-tip') return 'Save the key for {}.';
    if (name == 'secure-signal-disable-tip') return 'Forget the key for {}?';
    return name;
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
      expect(signal.hint, 'Save the key for $scope.');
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
    expect(signal.hint, contains('Check it'));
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
      expect(tester.widget<SelectableText>(find.byType(SelectableText)).data,
          'Forget the key for $scope?');
      expect(binding.writes, isEmpty);
      if (changeDuringDialog) binding.options[contextKey] = first;
      await tester.tap(find.text('OK'));
      await tester.pump();
      await response;
      await tester.pump(const Duration(seconds: 4));
    }
    expect(binding.writes, [(kOptionSecureSignalEnrolled, '$tokenA|')]);
    binding.fixed.add(kOptionSecureSignalEnrolled);
    expect(SecureSignalSettings().canForget, isFalse);
  });
}
