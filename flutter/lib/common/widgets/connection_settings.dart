import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../../common.dart';
import '../../consts.dart';
import '../../models/platform_model.dart';

Future<void> showConnectionSettings() async {
  await gFFI.dialogManager.show(
    (_, close, context) => CustomAlertDialog(
      title: Text(translate('Connection method')),
      content: const _ConnectionSettings(),
      actions: [dialogButton('Close', onPressed: close)],
      onCancel: close,
    ),
    backDismiss: true,
  );
}

class ConnectionAddresses extends StatelessWidget {
  const ConnectionAddresses({super.key});

  @override
  Widget build(BuildContext context) {
    final source = bind.mainGetOptionSync(key: 'local-ip-addr').trim();
    final lan = bind.mainGetOptionSync(key: 'lan-ip-addrs')
        .split(',')
        .map((address) => address.trim())
        .where((address) => address.isNotEmpty)
        .toSet();
    final missing = translate('No result yet');
    return Text([
      translate('Connection address: {${source.isEmpty ? missing : source}}'),
      translate('LAN addresses: {${lan.isEmpty ? missing : lan.join(', ')}}'),
    ].join('\n'), style: Theme.of(context).textTheme.bodySmall);
  }
}

class _ConnectionSettings extends StatefulWidget {
  const _ConnectionSettings();

  @override
  State<_ConnectionSettings> createState() => _ConnectionSettingsState();
}

class _ConnectionSettingsState extends State<_ConnectionSettings> {
  static const _stunNotice = 'If you have not configured your own service, '
      'third parties can help find your public IP address. They will see that address.';

  Widget _services(SecureSignalSettings signal) => TextButton(
        onPressed: () {
          final servers = signal.publicStunServers;
          gFFI.dialogManager.show(
            (_, close, context) => CustomAlertDialog(
              title: Text(translate('Public STUN servers')),
              content: SelectableText(servers.isEmpty
                  ? translate('No services listed')
                  : servers.join('\n')),
              actions: [dialogButton('Close', onPressed: close)],
              onCancel: close,
            ),
            backDismiss: true,
          );
        },
        child: Text(translate('View services')),
      );

  Future<void> _change(SecureSignalSettings signal, String title, String key,
      bool enabled) async {
    if (key == kOptionEnableTcpPunch) {
      await mainSetLocalBoolOption(key, enabled);
    } else {
      if (enabled && signal.scope.isNotEmpty) {
        final stun = key == kOptionSecureSignalPublicStun;
        final confirmed = await gFFI.dialogManager.show<bool>(
          (_, close, context) => CustomAlertDialog(
            title: Text(translate(title)),
            content: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                SelectableText(signal.scope),
                const SizedBox(height: 12),
                Text(translate(stun
                    ? _stunNotice
                    : 'Direct connections over the internet require server support '
                        'and approval. The other device may see your public IP address.')),
                if (stun) _services(signal),
                if (!signal.enrolled) ...[
                  const SizedBox(height: 8),
                  Text(translate('This device will remember the current server key. '
                      'Switching to a direct LAN connection will also require WebRTC.')),
                ],
              ],
            ),
            actions: [
              dialogButton('Cancel', onPressed: close, isOutline: true),
              dialogButton('Enable', onPressed: () => close(true)),
            ],
            onCancel: close,
          ),
          backDismiss: true,
        );
        if (confirmed != true || !mounted) return;
      }
      await signal.setOption(key, enabled);
    }
    if (mounted) setState(() {});
  }

  @override
  Widget build(BuildContext context) {
    final signal = SecureSignalSettings();
    final hint = signal.hint;
    Widget option(String title, String key) {
      final tcp = key == kOptionEnableTcpPunch;
      final editable = tcp ? !isOptionFixed(key) : signal.canChange(key);
      return SwitchListTile(
        contentPadding: EdgeInsets.zero,
        title: Text(translate(title)),
        value: tcp ? mainGetLocalBoolOptionSync(key) : signal.getOption(key),
        onChanged: editable ? (v) => _change(signal, title, key, v) : null,
      );
    }

    return SizedBox(
      width: 440,
      child: Column(
        mainAxisSize: MainAxisSize.min,
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(signal.summary, style: Theme.of(context).textTheme.titleMedium),
          if (hint.isNotEmpty) Text(hint),
          if (!isWeb) ...[
            const SizedBox(height: 8),
            const ConnectionAddresses(),
          ],
          const SizedBox(height: 12),
          ExpansionTile(
            title: Text(translate('Advanced settings')),
            tilePadding: EdgeInsets.zero,
            expandedCrossAxisAlignment: CrossAxisAlignment.start,
            children: [
              option('Enable TCP hole punching', kOptionEnableTcpPunch),
              option('Enable UDP hole punching', kOptionEnableUdpPunch),
              option('Enable IPv6 P2P connection', kOptionEnableIpv6Punch),
              option('Enable WebRTC P2P connection', kOptionEnableWebrtc),
              if (isDesktop && signal.getOption(kOptionEnableWebrtc))
                const RelayFallbackDelay(),
              if (signal.scope.isNotEmpty) ...[
                option('Allow public STUN servers', kOptionSecureSignalPublicStun),
                Text(translate(_stunNotice),
                    style: Theme.of(context).textTheme.bodySmall),
                _services(signal),
              ],
              if (signal.enrolled)
                TextButton(
                  onPressed: signal.canForget
                      ? () async {
                          await signal.forgetKey();
                          if (mounted) setState(() {});
                        }
                      : null,
                  child: Text(translate('Forget trusted server key')),
                ),
            ],
          ),
        ],
      ),
    );
  }
}

class RelayFallbackDelay extends StatefulWidget {
  const RelayFallbackDelay({super.key});

  @override
  State<RelayFallbackDelay> createState() => _RelayFallbackDelayState();
}

class _RelayFallbackDelayState extends State<RelayFallbackDelay> {
  String _saved = bind.mainGetLocalOption(key: kOptionRelayFallbackDelay);
  late String _typed = _saved;

  @override
  Widget build(BuildContext context) {
    final fixed = isOptionFixed(kOptionRelayFallbackDelay);
    final valid = !_typed.endsWith('.') && double.tryParse(_typed) != 0;
    return Tooltip(
      message: translate('relay-fallback-delay-tip'),
      child: Wrap(
        crossAxisAlignment: WrapCrossAlignment.center,
        spacing: 12,
        runSpacing: 6,
        children: [
          Text(translate('Relay fallback delay in seconds')),
          SizedBox(
            width: 95,
            child: TextFormField(
              initialValue: _saved,
              enabled: !fixed,
              onChanged: (value) => setState(() => _typed = value),
              inputFormatters: [
                FilteringTextInputFormatter.allow(
                    RegExp(r'^([0-9]|[1-9][0-9])(\.[0-9]?)?$')),
              ],
              decoration: const InputDecoration(
                hintText: '2.5',
                contentPadding: EdgeInsets.all(12),
              ),
            ).workaroundFreezeLinuxMint(),
          ),
          if (_typed != _saved)
            ElevatedButton(
              onPressed: fixed || !valid
                  ? null
                  : () async {
                      final value = _typed;
                      await bind.mainSetLocalOption(
                          key: kOptionRelayFallbackDelay, value: value);
                      if (mounted) setState(() => _saved = value);
                    },
              child: Text(translate('Apply')),
            ),
        ],
      ),
    );
  }
}
