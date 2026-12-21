import 'dart:convert';

enum ConnectionRoute {
  lanWebrtc('lan_webrtc', 'LAN direct', 'WebRTC'),
  lanTcp('lan_tcp', 'LAN direct', 'TCP'),
  relayTcp('relay_tcp', 'Relay', 'TCP'),
  relayWs('relay_ws', 'Relay', 'WebSocket'),
  relayWebrtc('relay_webrtc', 'Relay', 'WebRTC'),
  directTcp('direct_tcp', 'Direct Connection', 'TCP'),
  directUdp('direct_udp', 'Direct Connection', 'UDP/KCP'),
  directIpv6('direct_ipv6', 'Direct Connection', 'UDP/KCP (IPv6)'),
  directWebrtc('direct_webrtc', 'Direct Connection', 'WebRTC'),
  relay('relay', 'Relay'),
  direct('direct', 'Direct Connection');

  const ConnectionRoute(this.kind, this.label, [this.protocol]);
  final String kind;
  final String label;
  final String? protocol;

  // WebRTC is also a relay transport. Only the native direct flag and an
  // explicit LAN label can establish that the connection is local.
  static ConnectionRoute fromTransport(bool isDirect, String type) {
    if (!isDirect) {
      return switch (type) {
        'TCP' || 'Relay/TCP' => relayTcp,
        'WebSocket' || 'Relay/WebSocket' => relayWs,
        'WebRTC' || 'WebRTC/IPv6' || 'Relay/WebRTC' => relayWebrtc,
        _ => relay,
      };
    }
    return switch (type) {
      'LAN/WebRTC' => lanWebrtc,
      'LAN/TCP' => lanTcp,
      'TCP' || 'WAN/TCP' => directTcp,
      'UDP' || 'WAN/KCP4' => directUdp,
      'IPv6' || 'WAN/KCP6' => directIpv6,
      'WebRTC' || 'WebRTC/IPv6' || 'WAN/WebRTC' => directWebrtc,
      _ => direct,
    };
  }
}

enum ConnectionRouteState {
  current('In use'),
  connected('Connected, not selected'),
  failed('Did not connect'),
  skipped('Not attempted'),
  unknown('No result yet');

  const ConnectionRouteState(this.label);
  final String label;
}

Map<ConnectionRoute, ConnectionRouteState>? decodeConnectionRoutes(Object? raw) {
  try {
    final entries = raw is String ? jsonDecode(raw) : raw;
    if (entries is! List) return null;
    final kinds = {for (final route in ConnectionRoute.values) route.kind: route};
    final states = ConnectionRouteState.values.asNameMap();
    final results = <ConnectionRoute, ConnectionRouteState>{};
    for (final entry in entries) {
      if (entry is! Map) continue;
      final route = kinds[entry['kind']];
      if (route != null) {
        results[route] = states[entry['state']] ?? ConnectionRouteState.unknown;
      }
    }
    return Map.unmodifiable(results);
  } on FormatException {
    return null;
  }
}
