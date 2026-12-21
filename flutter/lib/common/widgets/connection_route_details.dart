import 'package:flutter/material.dart';
import 'package:get/get.dart' show Obx;

import '../../common.dart';
import '../../models/connection_routes.dart';
import '../../models/model.dart';

String _name(ConnectionRoute route) => [
      translate(route.label),
      if (route.protocol case final protocol?) protocol,
    ].join(' · ');

List<Widget> _attemptRows(BuildContext context,
    Map<ConnectionRoute, ConnectionRouteState> attempts) {
  final theme = Theme.of(context);
  return [
    for (final attempt in attempts.entries)
      Padding(
        padding: const EdgeInsets.only(top: 6),
        child: Row(crossAxisAlignment: CrossAxisAlignment.start, children: [
          Expanded(child: Text(_name(attempt.key))),
          const SizedBox(width: 12),
          Flexible(
            child: Text(translate(attempt.value.label),
                textAlign: TextAlign.end,
                style: attempt.value == ConnectionRouteState.current
                    ? theme.textTheme.labelLarge?.copyWith(
                        color: theme.colorScheme.primary)
                    : theme.textTheme.bodyMedium),
          ),
        ]),
      ),
  ];
}

class LastConnectionAttempt extends StatelessWidget {
  const LastConnectionAttempt({super.key, required this.quality});

  final QualityMonitorModel quality;

  @override
  Widget build(BuildContext context) => ListenableBuilder(
        listenable: quality,
        builder: (context, _) {
          final attempts = quality.routes;
          if (attempts.isEmpty) return const SizedBox.shrink();
          return ListTileTheme.merge(
            dense: true,
            child: ExpansionTile(
              title: Text(translate('This attempt')),
              children: [
                ConstrainedBox(
                  constraints: BoxConstraints(
                      maxHeight: MediaQuery.sizeOf(context).height * .22),
                  child: SingleChildScrollView(
                    primary: false,
                    child: Column(children: _attemptRows(context, attempts)),
                  ),
                ),
              ],
            ),
          );
        },
      );
}

class ConnectionRouteDetails extends StatelessWidget {
  const ConnectionRouteDetails({super.key, required this.ffi});

  final FFI ffi;

  @override
  Widget build(BuildContext context) {
    final model = ffi.ffiModel;
    final quality = ffi.qualityMonitorModel;
    final theme = Theme.of(context);
    return ListenableBuilder(
      listenable: Listenable.merge([quality, model.recovery]),
      builder: (context, _) {
        final current = quality.currentRoute;
        final name = current == null ? translate('No result yet') : _name(current);
        final delay = quality.recentDelay;
        final attempts = quality.routes;
        return Column(
          mainAxisSize: MainAxisSize.min,
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            Text(
              translate('Current connection: {$name}'),
              style: theme.textTheme.titleMedium,
            ),
            if (current != null) ...[
              Obx(() {
                final waiting = model.waitForFirstImage.value ||
                    (model.recovery.round > 0 &&
                        model.recovery.phase != 'ready' &&
                        model.recovery.phase != 'legacy');
                return waiting
                    ? Text(translate('Connected, waiting for the first frame'))
                    : const SizedBox.shrink();
              }),
              if (delay != null) Text(translate('Recent delay: {$delay} ms')),
            ],
            const SizedBox(height: 16),
            Text(translate('This attempt'), style: theme.textTheme.titleSmall),
            if (attempts.isEmpty)
              Text(translate('No result yet'), style: theme.textTheme.bodySmall),
            ..._attemptRows(context, attempts),
            const Divider(height: 24),
          ],
        );
      },
    );
  }
}
