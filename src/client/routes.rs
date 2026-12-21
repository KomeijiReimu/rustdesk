//! Transport evidence for one client connection, never a list of enabled options.
use crate::ui_session_interface::{InvokeUiSession, Session};
use hbb_common::{
    secure_signal::{KCP4, KCP6, WEBRTC},
    tokio, ResultType, Stream,
};
use serde::Serialize;
use std::{cell::RefCell, future::Future};

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    LanWebrtc,
    LanTcp,
    RelayTcp,
    RelayWs,
    RelayWebrtc,
    DirectTcp,
    DirectUdp,
    DirectIpv6,
    DirectWebrtc,
    Relay,
    Direct,
}

impl Kind {
    fn transport(stream: &Stream, direct: bool, name: &str) -> Self {
        if !direct {
            return match stream {
                Stream::WebSocket(_) => Self::RelayWs,
                Stream::WebRTC(_) => Self::RelayWebrtc,
                Stream::Tcp(_) => Self::RelayTcp,
            };
        }
        match name {
            "LAN/WebRTC" => Self::LanWebrtc,
            "UDP" | "WAN/KCP4" => Self::DirectUdp,
            "IPv6" | "WAN/KCP6" => Self::DirectIpv6,
            _ if stream.is_webrtc() => Self::DirectWebrtc,
            _ if crate::lan_route::route(stream, true) == "Private/TCP" => Self::LanTcp,
            "TCP" | "WAN/TCP" => Self::DirectTcp,
            _ => Self::Direct,
        }
    }

    pub(crate) fn method(method: u32) -> Self {
        match method {
            KCP4 => Self::DirectUdp,
            KCP6 => Self::DirectIpv6,
            WEBRTC => Self::DirectWebrtc,
            _ => Self::Direct,
        }
    }

    pub(crate) fn outcome(self, connected: bool) {
        self.record(if connected {
            State::Connected
        } else {
            State::Failed
        });
    }

    pub(crate) fn pending(self) {
        self.record(State::Unknown);
    }

    pub(crate) fn skipped(self) {
        self.record(State::Skipped);
    }

    fn record(self, state: State) {
        // Server-side calls and port forwards have no client event scope.
        let _ = ROUND.try_with(|round| round.borrow_mut().record(self, state));
    }
}

// Multiple legs can try the same method. A later miss must not hide a success.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Skipped,
    Unknown,
    Failed,
    Connected,
    Current,
}

#[derive(Serialize)]
struct Entry {
    kind: Kind,
    state: State,
}

#[derive(Default)]
struct Report {
    round: u32,
    entries: Vec<Entry>,
}

impl Report {
    fn clear_current(&mut self) {
        for entry in &mut self.entries {
            if entry.state == State::Current {
                entry.state = State::Connected;
            }
        }
    }

    fn record(&mut self, kind: Kind, state: State) {
        if state == State::Current {
            self.clear_current();
        }
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.kind == kind) {
            entry.state = entry.state.max(state);
        } else {
            self.entries.push(Entry { kind, state });
        }
    }

    fn payload(&self) -> String {
        serde_json::json!(self.entries).to_string()
    }
}

// All racing futures are polled by the same session task. Scope follows that
// future across awaits, but is not inherited by detached workers or a retry.
tokio::task_local! {
    static ROUND: RefCell<Report>;
}

pub(super) async fn observe(round: u32, future: impl Future<Output = ()>) {
    if !cfg!(any(feature = "flutter", target_os = "android", target_os = "ios", test)) {
        return future.await;
    }
    let report = Report {
        round,
        ..Default::default()
    };
    ROUND.scope(RefCell::new(report), future).await;
}

pub(super) fn tcp(result: &ResultType<Stream>) {
    match result {
        Ok(stream) => Kind::transport(stream, true, "TCP").outcome(true),
        Err(_) => Kind::DirectTcp.outcome(false),
    }
}

pub(super) fn relay_only(policy: bool) {
    Kind::DirectUdp.skipped();
    Kind::DirectIpv6.skipped();
    Kind::LanWebrtc.skipped();
    // WebSocket forces the classic relay, but still allows full ICE.
    if policy {
        Kind::DirectWebrtc.skipped();
    }
}

pub(super) fn relay_socket(result: &ResultType<Stream>) {
    match result {
        // Connecting to hbbr alone does not prove a path to the other peer.
        Ok(stream) => Kind::transport(stream, false, "").pending(),
        Err(_) => Kind::Relay.outcome(false),
    }
}

pub(super) fn webrtc_connected(relayed: &bool) {
    let kind = if *relayed {
        Kind::RelayWebrtc
    } else {
        Kind::DirectWebrtc
    };
    kind.outcome(true);
}

pub(super) fn connected(route: &super::wan_route::Route) {
    let (stream, direct, _, _, name) = &route.0;
    Kind::transport(stream, *direct, name).outcome(true);
}

pub(super) fn selected<T: InvokeUiSession>(
    session: &Session<T>,
    stream: &Stream,
    direct: bool,
    name: &str,
) {
    Kind::transport(stream, direct, name).record(State::Current);
    publish(session);
}

pub(super) fn publish<T: InvokeUiSession>(session: &Session<T>) {
    let _ = ROUND.try_with(|report| {
        let report = report.borrow();
        let stale = session.connection_round_state.lock().unwrap().is_round_gt(report.round);
        if !stale {
            session.set_connection_routes(report.payload());
        }
    });
}

pub(super) fn disconnected<T: InvokeUiSession>(session: &Session<T>) {
    if ROUND
        .try_with(|report| report.borrow_mut().clear_current())
        .is_ok()
    {
        publish(session);
    } else {
        // A cancelled io_loop has already dropped its scoped future.
        session.set_connection_routes("[]".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn snapshot() -> Value {
        ROUND.with(|round| serde_json::from_str(&round.borrow().payload()).unwrap())
    }

    #[tokio::test]
    async fn upgrade_replaces_only_the_current_route_and_retry_starts_empty() {
        observe(1, async {
            Kind::RelayWs.record(State::Current);
            Kind::LanWebrtc.outcome(true);
            assert_eq!(snapshot(), json!([
                {"kind":"relay_ws", "state":"current"},
                {"kind":"lan_webrtc", "state":"connected"}
            ]));
            Kind::LanWebrtc.record(State::Current);
            assert_eq!(snapshot(), json!([
                {"kind":"relay_ws", "state":"connected"},
                {"kind":"lan_webrtc", "state":"current"}
            ]));
        }).await;
        observe(2, async { assert_eq!(snapshot(), json!([])) }).await;
    }

    #[tokio::test]
    async fn distinguishes_turn_from_direct_and_does_not_fail_unfinished_legs() {
        observe(1, async {
            webrtc_connected(&true);
            Kind::method(KCP4).pending();
            Kind::method(KCP6).skipped();
            Kind::DirectTcp.outcome(false);
            webrtc_connected(&false);
            Kind::method(WEBRTC).outcome(false);
            assert_eq!(snapshot(), json!([
                {"kind":"relay_webrtc", "state":"connected"},
                {"kind":"direct_udp", "state":"unknown"},
                {"kind":"direct_ipv6", "state":"skipped"},
                {"kind":"direct_tcp", "state":"failed"},
                {"kind":"direct_webrtc", "state":"connected"}
            ]));
        }).await;
    }
}
