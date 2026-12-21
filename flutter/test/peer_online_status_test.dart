import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/autocomplete.dart';
import 'package:flutter_hbb/common/widgets/peer_card.dart';
import 'package:flutter_hbb/generated_bridge.dart' show RustdeskImpl;
import 'package:flutter_hbb/models/peer_model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _Binding extends Fake implements RustdeskImpl {
  @override
  String translate({required String name, required String locale, dynamic hint}) => name;
}

void main() {
  testWidgets('a timed-out batch is unknown, not offline, until a new result',
      (tester) async {
    platformFFI.setBindingForTesting(_Binding());
    final loader = AllPeersLoader(
      queryOnlines: (_) async {},
      queryOnlineDebounce: Duration.zero,
    )..peers = [
        Peer.fromJson({'id': '1'})..online = true,
        Peer.fromJson({'id': '2'}),
        Peer.fromJson({'id': '3'})..online = true,
      ];
    final options = mergeAutocompletePeers(recentPeers: loader.peers);
    loader.queryOnlines(options);
    await tester.pump(Duration.zero);
    loader.updateOnlineStateForTesting({
      'onlines': '', 'offlines': '', 'unknown': '1,2',
    });
    Future<void> badges() => tester.pumpWidget(MaterialApp(
          home: Material(child: Row(children: [
            for (final peer in options) getOnline(8, peer.onlineStatus),
          ])),
        ));
    await badges();
    expect(find.byTooltip('Status unknown'), findsNWidgets(2));
    expect(find.byTooltip('Offline'), findsNothing);
    expect(find.byTooltip('Online'), findsOneWidget);
    expect(Peer.copy(loader.peers.first).onlineStatus, isNull);

    loader.updateOnlineStateForTesting({'onlines': '2', 'offlines': '1'});
    await badges();
    expect(find.byTooltip('Offline'), findsOneWidget);
    expect(find.byTooltip('Online'), findsNWidgets(2));
    expect(find.byTooltip('Status unknown'), findsNothing);
    expect(loader.peers.map((p) => p.onlineStatus), [false, true, true]);
  });
}
