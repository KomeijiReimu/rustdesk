use super::{ipc::Data, privacy_mode, AuthConnType, Connection, AUTHED_CONNS};
use base::message_proto::{option_message::BoolOption, session_control::Action, Message, Misc, SessionControl};
use hbb_common::tokio::{sync::{broadcast, mpsc, Semaphore}, time::{timeout, Duration, Instant}};
use std::collections::VecDeque;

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

pub(super) struct Offer {
    ticket: u64,
    audience: Audience,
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
}

impl Connection<'_> {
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
        self.control.as_ref().is_some_and(|o| o.audience.pending)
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
        let mut misc = Misc::new();
        misc.set_session_control(SessionControl {
            action: Action::STATUS.into(), ticket,
            others: audience.others.len() as u32,
            privacy: audience.owner != 0 && audience.owner != self.inner.id,
            pending: audience.pending, allowed: audience.allowed,
            ..Default::default()
        });
        self.control = Some(Offer { ticket, audience });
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
        match request.action.enum_value() {
            Ok(Action::QUERY) => return self.send_control_status(true).await,
            Ok(Action::DECLINE) if pending && request.ticket == offer.ticket => {
                self.send_close_reason_no_retry("").await;
                return false;
            }
            Ok(Action::TAKE_OVER) => {}
            _ => return true,
        }
        let current = self.audience();
        if !offer.confirmed(request.ticket, &current) {
            return self.send_control_status(true).await;
        }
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
            self.inner.id, current.owner, &current.implementation, &current.others, ready,
        ) else {
            return self.send_control_status(true).await;
        };
        self.control = None;
        // Only preparation can be cancelled. Once ownership moves, a slow
        // final write to the former controller must not reject the successor.
        let prepared = timeout(Duration::from_secs(5), async {
            let mut held = Vec::new();
            for _ in &closing {
                held.push(drained.recv().await?);
            }
            Some(held)
        }).await;
        drop(drained);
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
        if pending {
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            if self.requires_lock_aware_client() {
                drop(held);
                self.send_login_error_before_close("Please update the controlling device to connect to this locked desktop.").await;
                return false;
            }
            if !privacy_mode::transfer_private_display(current.owner, &current.implementation, self.inner.id) {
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
    use hbb_common::tokio;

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
        let offer = Offer { ticket: 42, audience: audience() };
        assert!(offer.confirmed(42, &audience()));
        assert!(!offer.confirmed(43, &audience()));
        assert!(!offer.confirmed(42, &Audience { owner: 9, ..audience() }));
        assert!(!offer.confirmed(42, &Audience { implementation: "different".into(), ..audience() }));
        assert!(!offer.confirmed(42, &Audience { others: vec![7, 10], ..audience() }));
        assert!(!offer.confirmed(42, &Audience { allowed: false, ..audience() }));
        assert!(!offer.confirmed(42, &Audience { pending: false, ..audience() }));
    }
}
