use super::{ipc::Data, privacy_mode, AuthConnType, AuthedConn, Connection, SessionKey, AUTHED_CONNS};
use base::message_proto::{
    option_message::BoolOption, session_control::Action, LoginResponse, Message, Misc, SessionControl, SessionMember,
};
use hbb_common::{
    bytes::BytesMut, protobuf::Message as _, Stream,
    tokio::{sync::{broadcast, mpsc, watch, Semaphore}, time::{sleep_until, timeout, Duration, Instant}},
};
use std::collections::{HashSet, VecDeque};

// Two simultaneous disconnect-all requests must not each close the other requester.
static HANDOFF: Semaphore = Semaphore::const_new(1);

// Use the loop's original subscription and deadline: a fresh receiver would
// miss decisions already queued while the old controllers drained input.
pub(super) struct CloseSignals {
    pub(super) started: Instant,
    pub(super) hbbs_rx: broadcast::Receiver<Vec<i32>>,
    pub(super) manual: bool,
}

impl CloseSignals {
    fn web_disconnect_requested(&mut self, id: i32) -> Result<bool, broadcast::error::TryRecvError> {
        loop {
            match self.hbbs_rx.try_recv() {
                Ok(ids) if ids.contains(&id) => return Ok(true),
                Ok(_) => continue,
                Err(broadcast::error::TryRecvError::Empty) => return Ok(false),
                Err(err) => return Err(err),
            }
        }
    }
}

// During a handoff the connection loop cannot dispatch CM events. Inspect the
// queued decisions without losing or reordering unrelated notifications.
pub(super) struct CmInbox {
    rx: mpsc::UnboundedReceiver<Data>,
    pending: VecDeque<Data>,
}

impl CmInbox {
    pub(super) fn new(rx: mpsc::UnboundedReceiver<Data>) -> Self {
        Self { rx, pending: VecDeque::new() }
    }

    pub(super) async fn recv(&mut self) -> Option<Data> {
        if let Some(data) = self.pending.pop_front() {
            return Some(data);
        }
        self.rx.recv().await
    }

    fn blocks_handoff(&mut self) -> bool {
        for _ in 0..self.rx.len() {
            let Ok(data) = self.rx.try_recv() else { return true };
            self.pending.push_back(data);
        }
        self.pending.iter().any(|data| match data {
            Data::Close | Data::PrivacyModeState(_) => true,
            #[cfg(target_os = "linux")]
            Data::CmWindowClosed => true,
            Data::CmErr(reason) => reason != "expected",
            Data::SwitchPermission { name, enabled: false } => {
                matches!(name.as_str(), "keyboard" | "privacy_mode")
            }
            _ => false,
        })
    }
}

#[derive(PartialEq, Eq)]
struct Audience {
    owner: i32,
    implementation: String,
    others: Vec<i32>,
    allowed: bool,
    pending: bool,
}

impl Audience {
    fn members(
        &self,
        id: i32,
        sender: &mpsc::UnboundedSender<Data>,
        connections: &[AuthedConn],
    ) -> Vec<SessionMember> {
        if !self.allowed || self.pending || self.owner != 0 || !(1..=128).contains(&self.others.len()) {
            return Vec::new();
        }
        // The registry can change between issuing the audience snapshot and building the reply.
        let remotes = connections.iter().filter(|c| c.conn_type == AuthConnType::Remote);
        let others = remotes.clone().filter(|c| c.conn_id != id);
        let mut seen = HashSet::new();
        if !remotes.clone().any(|c| c.conn_id == id && c.sender.same_channel(sender))
            || !others.clone().map(|c| c.conn_id).eq(self.others.iter().copied())
            || remotes.clone().any(|c| c.conn_id == 0 || !seen.insert(c.conn_id) || c.sender.is_closed())
        {
            return Vec::new();
        }
        others
            .enumerate()
            .map(|(i, c)| {
                let key = &c.session_key;
                // Cross-server IDs carry the rendezvous address after '@'.
                let peer_id = key.peer_id.split('@').next().filter(|id| {
                    id.len() <= 512 && id.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
                }).unwrap_or_default();
                let name: String = key.name.chars().take(128).filter(|&c| {
                    !c.is_control() && !matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}'
                        | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                }).collect();
                SessionMember {
                    slot: i as u32 + 1,
                    peer_id: peer_id.into(),
                    name: name.trim().into(),
                    ..Default::default()
                }
            })
            .collect()
    }
}

pub(super) struct Offer {
    ticket: u64,
    audience: Audience,
    listed: bool,
}

pub(super) struct Inherited {
    pub(super) implementation: String,
    pub(super) lock_on_failure: bool,
}

impl Offer {
    fn confirmed(&self, ticket: u64, current: &Audience) -> bool {
        ticket != 0 && ticket == self.ticket && current.allowed && !current.others.is_empty()
            && self.audience == *current
    }

    fn selected(&self, slot: u32) -> Option<i32> {
        if !self.listed || self.audience.pending || !self.audience.allowed || self.audience.owner != 0 {
            return None;
        }
        self.audience.others.get(slot.checked_sub(1)? as usize).copied()
    }
}

pub(super) struct Recovery {
    hint: [u8; 32],
    last_rx: watch::Sender<Instant>,
}

fn retiring_owner(conns: &[AuthedConn], owner: i32, id: i32, key: &SessionKey, hint: &[u8]) -> Option<Retirement> {
    let previous = conns.iter().find(|c| c.conn_id == owner && owner != 0 && owner < id
        && c.conn_type == AuthConnType::Remote && key.session_id != 0 && &c.session_key == key)?;
    let started = Instant::now();
    let (activity, limit) = if previous.retiring {
        // Already leaving: preserve the original host lock + cleanup allowance.
        (None, Duration::from_secs(4))
    } else {
        // Neither the key nor the hint authorizes anything. Only defer the
        // prompt for the sole owner; never ask it to close or transfer control.
        let recovery = previous.recovery.as_ref()?;
        if recovery.hint.as_slice() != hint || conns.iter().filter(|c| c.conn_type == AuthConnType::Remote).count() != 1 {
            return None;
        }
        let rx = recovery.last_rx.subscribe();
        // A network change can precede the first missed 1 s heartbeat. Allow
        // up to two ticks for a real reply, then one bounded silent slice.
        let grace = Duration::from_secs(2).saturating_sub(rx.borrow().elapsed());
        (Some(rx), Duration::from_secs(6) + grace)
    };
    Some(Retirement { owner, started, limit, activity, sender: previous.sender.clone() })
}

pub(super) struct Retirement {
    owner: i32,
    started: Instant,
    limit: Duration,
    activity: Option<watch::Receiver<Instant>>,
    sender: mpsc::UnboundedSender<Data>,
}

#[derive(Debug, PartialEq)]
pub(super) enum OwnerState { Left, Responded, TimedOut }

pub(super) enum Incoming {
    Packet(Option<std::io::Result<BytesMut>>),
    Retired(OwnerState),
}

pub(super) async fn incoming(stream: &mut Stream, retiring: Option<&Retirement>) -> Incoming {
    let Some(wait) = retiring else { return Incoming::Packet(stream.next().await) };
    // Cloning the original subscription retains unseen owner packets across
    // select cancellation. A retry's own keepalives never extend its deadline.
    let mut activity = wait.activity.clone();
    let deadline = wait.started + wait.limit;
    hbb_common::tokio::select! {
        biased;
        Some(packet) = async {
            let packet = stream.next().await;
            // EOF and CloseReason always win. A continuously readable retry
            // must not starve the owner/deadline branches after its slice.
            if let Some(Ok(bytes)) = &packet {
                if wait.activity.is_some() && Instant::now() >= deadline
                    && !Message::parse_from_bytes(bytes).is_ok_and(|m| m.misc().has_close_reason()) {
                    return None;
                }
            }
            Some(packet)
        } => Incoming::Packet(packet),
        _ = wait.sender.closed() => Incoming::Retired(OwnerState::Left),
        Ok(()) = async {
            match &mut activity {
                Some(rx) => rx.changed().await,
                None => std::future::pending().await,
            }
        } => Incoming::Retired(OwnerState::Responded),
        _ = sleep_until(deadline) => Incoming::Retired(OwnerState::TimedOut),
    }
}

impl Connection<'_> {
    pub(super) fn issue_recovery_hint(&self, res: &mut LoginResponse) {
        if self.lr.session_id == 0 { return; }
        let hint = hbb_common::rand::random::<[u8; 32]>();
        let mut conns = AUTHED_CONNS.lock().unwrap();
        if let Some(conn) = conns.iter_mut().find(|c| c.conn_id == self.inner.id
            && !c.retiring && c.sender.same_channel(&self.tx_from_authed)) {
            conn.recovery = Some(Recovery { hint, last_rx: watch::channel(Instant::now()).0 });
            res.recovery_hint = hint.to_vec().into();
        }
    }

    // Cache only this transport's activity sender, not the hint or the shared
    // SESSIONS timestamp (another login with the same key can update that).
    pub(super) fn recovery_rx(&self) -> Option<watch::Sender<Instant>> {
        let conns = AUTHED_CONNS.lock().unwrap();
        let conn = conns.iter().find(|c| c.conn_id == self.inner.id
            && c.sender.same_channel(&self.tx_from_authed))?;
        Some(conn.recovery.as_ref()?.last_rx.clone())
    }

    pub(super) fn mark_retiring(&self) {
        if !self.is_authed_remote_conn() { return; }
        let mut conns = AUTHED_CONNS.lock().unwrap();
        if let Some(conn) = conns.iter_mut().find(|c| c.conn_id == self.inner.id
            && c.sender.same_channel(&self.tx_from_authed)) {
            conn.retiring = true;
        }
    }

    pub(super) fn retiring_privacy_owner(&mut self) -> Option<Retirement> {
        let hint = std::mem::take(&mut self.lr.recovery_hint);
        if !self.supports_control() || self.control.is_some() { return None; }
        let owner = privacy_mode::get_privacy_mode_conn_id()?;
        let key = self.session_key();
        retiring_owner(&AUTHED_CONNS.lock().unwrap(), owner, self.inner.id, &key, &hint)
    }

    pub(super) async fn resume_after_retirement(&mut self, state: OwnerState, close: &mut CloseSignals) -> bool {
        // Let the regular handlers apply all queued permissions and distinguish
        // an explicit disconnect from a CM window disappearing on Linux logout.
        if !self.rx_from_cm.pending.is_empty() || !self.rx_from_cm.rx.is_empty() { return true; }
        let Some(wait) = self.retiring_owner.take() else { return false; };
        let id = self.inner.id;
        hbb_common::throttled_log!(Duration::from_secs(1), info,
            "Remote #{id}: previous owner #{} state={state:?} elapsed={:?}", wait.owner, wait.started.elapsed());
        match close.web_disconnect_requested(id) {
            Ok(false) => {}
            Ok(true) => { self.close_by_web_console(close).await; return false; }
            Err(_) => return false,
        }
        if close.started.elapsed() >= super::LOGIN_GRACE
            || self.unauthorized_id.as_ref().is_some_and(|u| u.is_evicted()) {
            self.on_close("Timeout", true).await;
            return false;
        }
        if state == OwnerState::TimedOut {
            self.send_login_error_before_close(crate::client::LOGIN_MSG_RETIRING).await;
            return false;
        }
        // Repeat the normal trust, lock and ownership checks. This is never
        // a handoff: another live owner still requires explicit confirmation.
        if !self.complete_login_checks().await { return false; }
        self.try_start_cm(self.lr.my_id.clone(), self.lr.my_name.clone(), self.authorized);
        true
    }

    pub(super) async fn close_by_web_console(&mut self, close: &mut CloseSignals) {
        close.manual = true;
        self.send_close_reason_no_retry("Closed manually by web console").await;
        self.on_close("web console", true).await;
    }

    pub(super) fn admit_remote<T>(&mut self, admit: impl FnOnce(&Self) -> T) -> Option<T> {
        let inherited = self.inherited_privacy.as_ref();
        if inherited.is_some() && (self.rx_from_cm.blocks_handoff() || !self.peer_keyboard_enabled() || !self.privacy_mode) {
            return None;
        }
        privacy_mode::with_remote_admission(
            self.inner.id, inherited.map(|p| p.implementation.as_str()), || admit(self),
        )
    }

    pub(super) fn supports_control(&self) -> bool {
        self.lr.session_control_supported && self.lr.union.is_none() && !self.from_switch
            && hbb_common::get_version_number(&self.lr.version) >= hbb_common::get_version_number("1.2.4")
            && self.stream.is_secured()
    }

    pub(super) fn awaiting_control(&self) -> bool {
        self.retiring_owner.is_some() || self.control.as_ref().is_some_and(|o| o.audience.pending)
    }

    fn audience(&self) -> Audience {
        let (owner, implementation) = privacy_mode::active_display();
        let others = AUTHED_CONNS.lock().unwrap().iter()
            .filter(|c| c.conn_type == AuthConnType::Remote && c.conn_id != self.inner.id)
            .map(|c| c.conn_id).collect();
        let viewing = self.options_in_login.as_ref()
            .is_some_and(|o| o.disable_keyboard.enum_value() == Ok(BoolOption::Yes));
        Audience {
            owner, implementation, others,
            allowed: self.peer_keyboard_enabled() && !viewing && (owner == 0 || self.privacy_mode)
                && (!self.authorized || owner == 0 || owner == self.inner.id),
            pending: !self.authorized,
        }
    }

    pub(super) async fn send_control_status(&mut self, force: bool) -> bool {
        let audience = self.audience();
        if audience.pending && !audience.others.contains(&audience.owner) {
            // The privacy owner left while the prompt was open. Do not promote
            // the pending login or reinterpret it as a non-private takeover.
            hbb_common::throttled_log!(Duration::from_secs(1), info,
                "Remote #{}: privacy owner left during takeover", self.inner.id);
            self.send_login_error_before_close("Connection closed").await;
            return false;
        }
        let ticket = match &self.control {
            Some(old) if old.audience == audience => {
                if !force { return true; }
                old.ticket
            }
            _ => hbb_common::rand::random::<u64>().max(1),
        };
        let members = if self.is_authed_remote_conn() && audience.allowed && !audience.others.is_empty()
            && !self.rx_from_cm.blocks_handoff()
        {
            audience.members(self.inner.id, &self.tx_from_authed, &AUTHED_CONNS.lock().unwrap())
        } else {
            Vec::new()
        };
        let listed = !members.is_empty();
        if audience.pending {
            hbb_common::throttled_log!(Duration::from_secs(1), info,
                "Remote #{}: takeover pending, owner=#{}, allowed={}",
                self.inner.id, audience.owner, audience.allowed);
        }
        let mut misc = Misc::new();
        misc.set_session_control(SessionControl {
            action: Action::STATUS.into(), ticket,
            others: audience.others.len() as u32,
            privacy: audience.owner != 0 && audience.owner != self.inner.id,
            pending: audience.pending, allowed: audience.allowed, members,
            ..Default::default()
        });
        self.control = Some(Offer { ticket, audience, listed });
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.stream.send(&msg).await.is_ok()
    }

    pub(super) async fn handle_control(&mut self, request: &SessionControl, close: &mut CloseSignals) -> bool {
        if !self.supports_control() || !(self.awaiting_control() || self.is_authed_remote_conn()) {
            return true;
        }
        let Some(offer) = self.control.as_ref() else { return true };
        let pending = offer.audience.pending;
        let selected = match request.action.enum_value() {
            Ok(Action::QUERY) => return self.send_control_status(true).await,
            Ok(Action::DECLINE) if pending && request.ticket == offer.ticket => {
                self.send_close_reason_no_retry("").await;
                return false;
            }
            Ok(Action::TAKE_OVER) if request.target == 0 => false,
            Ok(Action::DISCONNECT_ONE) => true,
            _ => return true,
        };
        let current = self.audience();
        if !offer.confirmed(request.ticket, &current) {
            return self.send_control_status(true).await;
        }
        let target = if selected {
            let Some(id) = offer.selected(request.target) else {
                return self.send_control_status(true).await;
            };
            Some(id)
        } else {
            None
        };
        if pending && !self.check_trusted_device().await {
            return false;
        }
        if self.rx_from_cm.blocks_handoff() {
            return self.send_control_status(true).await;
        }
        let Ok(_handoff) = HANDOFF.try_acquire() else {
            return self.send_control_status(true).await;
        };
        let (ready, mut drained) = mpsc::unbounded_channel();
        let Some(closing) = privacy_mode::disconnect_other_remotes(
            self.inner.id, current.owner, &current.implementation, &current.others, target, ready,
        ) else {
            return self.send_control_status(true).await;
        };
        self.control = None;
        // Only preparation can be cancelled. Once ownership moves, a slow
        // final write to the former controller must not reject the successor.
        let prepared = timeout(Duration::from_secs(5), async {
            let mut held = Vec::new();
            for _ in &closing {
                // A live STOP can arrive independently of application reads.
                // Dropping the commit senders releases, rather than evicts,
                // any controllers already waiting on our decision.
                let next = if let Some(link) = &self.live {
                    hbb_common::tokio::select! {
                        biased;
                        _ = link.closed() => return None,
                        item = drained.recv() => item,
                    }
                } else {
                    drained.recv().await
                };
                held.push(next?);
            }
            Some(held)
        }).await;
        drop(drained);
        if self.live.as_ref().is_some_and(|link| link.ended()) { return false; }
        let Ok(Some(held)) = prepared else {
            if pending {
                self.send_login_error_before_close("Connection not allowed").await;
                return false;
            }
            return self.send_control_status(true).await;
        };
        if pending && !self.check_trusted_device().await { return false; }
        match close.web_disconnect_requested(self.inner.id) {
            Ok(false) => {}
            Ok(true) => {
                drop(held);
                self.close_by_web_console(close).await;
                return false;
            }
            Err(err) => {
                drop(held);
                hbb_common::log::trace!("Cannot check pending disconnects: {err}");
                return self.send_control_status(true).await;
            }
        }
        if pending && close.started.elapsed() >= super::LOGIN_GRACE {
            drop(held);
            self.on_close("Timeout", true).await;
            return false;
        }
        if self.rx_from_cm.blocks_handoff() || self.audience() != current
            || held.iter().any(|(commit, _)| commit.is_closed())
            || self.unauthorized_id.as_ref().is_some_and(|id| id.is_evicted())
        {
            drop(held);
            return self.send_control_status(true).await;
        }
        // Recheck immediately before the irreversible ownership decision.
        if self.live.as_ref().is_some_and(|link| link.ended()) { return false; }
        if pending {
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            if self.requires_lock_aware_client() {
                drop(held);
                self.send_login_error_before_close("Please update the controlling device to connect to this locked desktop.").await;
                return false;
            }
            if !privacy_mode::transfer_private_display(current.owner, &current.implementation,
                self.inner.id, self.protection.exit_signal()) {
                return false;
            }
            self.inherited_privacy = Some(Inherited {
                implementation: current.implementation,
                lock_on_failure: held.iter().any(|(_, lock)| *lock),
            });
        }
        for (commit, _) in held {
            // A lost receiver has already left its connection loop. Still
            // wait for its registration to disappear along with the others.
            if commit.send(()).is_err() {
                hbb_common::log::trace!("Controller exited while committing handoff");
            }
        }
        for tx in closing {
            tx.closed().await;
        }
        if !pending {
            return self.send_control_status(true).await;
        }
        if !self.check_trusted_device().await { return false; }
        if privacy_mode::get_privacy_mode_conn_id() != Some(self.inner.id)
            || !self.audience().others.is_empty() || self.rx_from_cm.blocks_handoff()
            || self.unauthorized_id.as_ref().is_some_and(|id| id.is_evicted())
        {
            self.send_login_error_before_close("Connection not allowed").await;
            return false;
        }
        // The old session's close can remove its cached 2FA grant. This connection
        // already passed authentication before the offer; resume after that check.
        self.stream.set_max_packet_length(usize::MAX);
        if !self.finish_authorization().await {
            return false;
        }
        self.try_start_cm(self.lr.my_id.clone(), self.lr.my_name.clone(), true);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::{protobuf::Message as _, tokio};

    #[tokio::test]
    async fn reconnect_keeps_listening_for_cancel_until_the_owner_has_left() {
        let (mut server, mut peer, _) = super::super::test::stalled_incoming().await;
        let (sender, old) = mpsc::unbounded_channel();
        let mut wait = Retirement {
            owner: 10, sender, started: Instant::now(), limit: Duration::from_secs(4), activity: None,
        };
        server.set_max_packet_length(super::super::MAX_UNAUTHORIZED_MESSAGE);
        let mut close = Message::new();
        close.mut_misc().set_close_reason(String::new());
        peer.send(&close).await.unwrap();
        let Incoming::Packet(Some(Ok(bytes))) = incoming(&mut server, Some(&wait)).await
            else { panic!("cancel did not reach the connection loop"); };
        assert_eq!(Message::parse_from_bytes(&bytes).unwrap(), close);
        wait.started = Instant::now() - Duration::from_secs(5);
        assert!(matches!(incoming(&mut server, Some(&wait)).await, Incoming::Retired(OwnerState::TimedOut)));
        wait.started = Instant::now();
        drop(old);
        assert!(matches!(incoming(&mut server, Some(&wait)).await, Incoming::Retired(OwnerState::Left)));

        let (mut server, peer, _) = super::super::test::stalled_incoming().await;
        let (sender, _old) = mpsc::unbounded_channel();
        wait.sender = sender;
        drop(peer);
        assert!(matches!(incoming(&mut server, Some(&wait)).await, Incoming::Packet(None | Some(Err(_)))));
    }

    #[tokio::test]
    async fn only_an_exiting_owner_of_the_same_session_can_delay_a_new_login() {
        let (sender, receiver) = mpsc::unbounded_channel();
        let key = SessionKey { peer_id: "peer".into(), name: "name".into(), session_id: 7 };
        let mut conns = [AuthedConn {
            conn_id: 10, conn_type: AuthConnType::Remote, session_key: key.clone(),
            sender, retiring: false, recovery: None, printer: false,
        }];
        assert!(retiring_owner(&conns, 10, 11, &key, &[]).is_none());
        conns[0].retiring = true;
        assert!(retiring_owner(&conns, 12, 13, &key, &[]).is_none());
        assert!(retiring_owner(&conns, 10, 9, &key, &[]).is_none());
        let other = SessionKey { session_id: 8, ..key.clone() };
        assert!(retiring_owner(&conns, 10, 11, &other, &[]).is_none());
        let old = retiring_owner(&conns, 10, 11, &key, &[]).unwrap().sender;
        assert!(!old.is_closed());
        drop(receiver);
        old.closed().await;
    }

    #[tokio::test]
    async fn recovery_only_defers_the_exact_exclusive_owner_until_activity_exit_or_timeout() {
        let (mut server, mut peer, _) = super::super::test::stalled_incoming().await;
        let (sender, mut old) = mpsc::unbounded_channel();
        let key = SessionKey { peer_id: "peer".into(), name: "name".into(), session_id: 7 };
        let hint = [4; 32];
        let (last_rx, _) = watch::channel(Instant::now());
        let conns = [AuthedConn {
            conn_id: 10, conn_type: AuthConnType::Remote, session_key: key.clone(),
            sender, retiring: false, printer: false,
            recovery: Some(Recovery { hint, last_rx: last_rx.clone() }),
        }, AuthedConn {
            conn_id: 9, conn_type: AuthConnType::Remote, session_key: key.clone(),
            sender: mpsc::unbounded_channel().0, retiring: false, printer: false, recovery: None,
        }];
        assert!(retiring_owner(&conns, 10, 11, &key, &hint).is_none());
        let sole = &conns[..1];
        let other = SessionKey { peer_id: "other".into(), ..key.clone() };
        assert!(retiring_owner(sole, 10, 11, &other, &hint).is_none());
        for bad in [&[][..], &hint[..31], &[5; 32][..]] {
            assert!(retiring_owner(sole, 10, 11, &key, bad).is_none());
        }

        // A healthy owner answers during grace. Even if the retry's own
        // keepalive won a select, the reply must still trigger confirmation.
        let wait = retiring_owner(sole, 10, 11, &key, &hint).unwrap();
        last_rx.send_replace(Instant::now());
        assert!(matches!(incoming(&mut server, Some(&wait)).await, Incoming::Retired(OwnerState::Responded)));
        last_rx.send_replace(Instant::now() - Duration::from_secs(5));
        let mut wait = retiring_owner(sole, 10, 11, &key, &hint).unwrap();
        wait.started -= Duration::from_secs(9);
        let mut ping = Message::new();
        ping.set_test_delay(Default::default());
        peer.send(&ping).await.unwrap();
        assert!(matches!(incoming(&mut server, Some(&wait)).await, Incoming::Retired(OwnerState::TimedOut)));
        assert!(matches!(old.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        let (mut server, _peer, _) = super::super::test::stalled_incoming().await;
        wait.started = Instant::now();
        drop(old);
        assert!(matches!(incoming(&mut server, Some(&wait)).await, Incoming::Retired(OwnerState::Left)));
    }

    #[test]
    fn handoff_observes_queued_web_disconnect_for_the_requester_only() {
        let (tx, hbbs_rx) = broadcast::channel(16);
        let mut close = CloseSignals { started: Instant::now(), hbbs_rx, manual: false };
        tx.send(vec![7, 9]).unwrap();
        assert_eq!(close.web_disconnect_requested(42), Ok(false));
        tx.send(vec![7]).unwrap();
        tx.send(vec![9, 42]).unwrap();
        assert_eq!(close.web_disconnect_requested(42), Ok(true));
        for _ in 0..17 { tx.send(vec![7]).unwrap(); }
        assert!(close.web_disconnect_requested(42).is_err());
    }

    #[tokio::test]
    async fn handoff_preserves_cm_messages_but_honors_local_denial() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut inbox = CmInbox::new(rx);
        tx.send(Data::ChatMessage { text: "ok".into() }).unwrap();
        tx.send(Data::SwitchPermission { name: "audio".into(), enabled: false }).unwrap();
        assert!(!inbox.blocks_handoff());
        tx.send(Data::SwitchPermission { name: "keyboard".into(), enabled: false }).unwrap();
        assert!(inbox.blocks_handoff());
        assert!(matches!(inbox.recv().await, Some(Data::ChatMessage { .. })));
        assert!(matches!(inbox.recv().await, Some(Data::SwitchPermission { name, .. }) if name == "audio"));
        assert!(inbox.blocks_handoff());
        assert!(matches!(inbox.recv().await, Some(Data::SwitchPermission { name, .. }) if name == "keyboard"));
        tx.send(Data::Close).unwrap();
        assert!(inbox.blocks_handoff());
    }

    #[test]
    fn takeover_requires_the_same_grant_owner_and_connections() {
        let audience = || Audience { owner: 7, implementation: "active".into(), others: vec![7, 9], allowed: true, pending: true };
        let offer = Offer { ticket: 42, audience: audience(), listed: false };
        assert!(offer.confirmed(42, &audience()));
        assert!(!offer.confirmed(43, &audience()));
        assert!(!offer.confirmed(42, &Audience { owner: 9, ..audience() }));
        assert!(!offer.confirmed(42, &Audience { implementation: "different".into(), ..audience() }));
        assert!(!offer.confirmed(42, &Audience { others: vec![7, 10], ..audience() }));
        assert!(!offer.confirmed(42, &Audience { allowed: false, ..audience() }));
        assert!(!offer.confirmed(42, &Audience { pending: false, ..audience() }));
    }

    #[test]
    fn only_a_complete_authorized_snapshot_exposes_sanitized_slots() {
        let (me, _rx) = mpsc::unbounded_channel();
        let (first, _rx1) = mpsc::unbounded_channel();
        let (second, _rx2) = mpsc::unbounded_channel();
        let conn = |conn_id, sender, peer_id: &str, name: &str| AuthedConn {
            conn_id, sender, conn_type: AuthConnType::Remote, retiring: false, recovery: None, printer: false,
            session_key: super::super::SessionKey {
                peer_id: peer_id.into(), name: name.into(), session_id: 123456,
            },
        };
        let mut connections = [
            conn(91, first, "alice-1@192.0.2.1:21116", " Al\n\u{202e}ice "),
            conn(7, me.clone(), "me", "Self"),
            conn(23, second, "192.0.2.2", &"🌐".repeat(140)),
        ];
        let mut audience = Audience {
            owner: 0, implementation: String::new(), others: vec![91, 23], allowed: true, pending: false,
        };
        let members = audience.members(7, &me, &connections);
        assert_eq!(members.len(), 2);
        assert_eq!((members[0].slot, members[0].peer_id.as_str(), members[0].name.as_str()), (1, "alice-1", "Alice"));
        assert_eq!(members[1].slot, 2);
        assert!(members[1].peer_id.is_empty());
        assert_eq!(members[1].name.len(), 512);
        assert!(audience.members(7, &connections[0].sender, &connections).is_empty());
        audience.pending = true;
        assert!(audience.members(7, &me, &connections).is_empty());
        audience.pending = false;
        audience.allowed = false;
        assert!(audience.members(7, &me, &connections).is_empty());
        audience.allowed = true;
        connections[2].conn_id = 91;
        assert!(audience.members(7, &me, &connections).is_empty());
        audience.others[1] = 91;
        assert!(audience.members(7, &me, &connections).is_empty());
    }

    #[test]
    fn selected_disconnect_is_bound_to_the_listed_audience() {
        let audience = || Audience {
            owner: 0, implementation: String::new(), others: vec![91, 23], allowed: true, pending: false,
        };
        let mut offer = Offer { ticket: 42, audience: audience(), listed: true };
        assert!(offer.confirmed(42, &audience()));
        assert_eq!(offer.selected(2), Some(23));
        assert_eq!(offer.selected(0), None);
        assert_eq!(offer.selected(3), None);
        assert!(!offer.confirmed(41, &audience()));
        assert!(!offer.confirmed(42, &Audience { others: vec![92, 23], ..audience() }));
        offer.audience.owner = 23;
        assert_eq!(offer.selected(2), None);
        offer.audience.owner = 0;
        offer.audience.pending = true;
        assert_eq!(offer.selected(2), None);
        offer.audience.pending = false;
        offer.listed = false;
        assert_eq!(offer.selected(2), None);
    }
}
