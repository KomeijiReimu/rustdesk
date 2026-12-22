use super::{Action, Phase, State};
use crate::{
    client::{io_loop::Remote, Data},
    flutter::FlutterHandler,
    lan_route::live::{Command, Link},
    ui_session_interface::{InvokeUiSession, Session},
};
use hbb_common::{
    config::{use_ws, Config, LocalConfig},
    tokio::{self, sync::mpsc, time},
};
use std::{
    sync::{atomic::Ordering, Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

type Request = (Action, u32);

pub(crate) struct Controller {
    pub(crate) ui: FlutterHandler,
    can_relay: bool,
    state: Mutex<State>,
    tx: mpsc::UnboundedSender<Request>,
    rx: Mutex<Option<mpsc::UnboundedReceiver<Request>>>,
}

enum Next {
    Start(Option<Action>),
    Stop,
    Close,
    Lost(&'static str),
}

impl Controller {
    pub(crate) fn new(ui: FlutterHandler, id: &str, relay: bool) -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let can_relay = !crate::common::is_direct_ip_access(id);
        Arc::new(Self {
            ui,
            can_relay,
            state: Mutex::new(State {
                android: (cfg!(target_os = "android") && can_relay).then(Default::default),
                ..State::new(relay && can_relay)
            }),
            tx,
            rx: Mutex::new(Some(rx)),
        })
    }

    fn publish(&self, state: &State, changed: bool) {
        let phase = state.phase.name();
        if changed {
            let line = format!(
                "session recovery: round={} phase={} attempt={} relay={}",
                state.round, phase, state.attempt, state.relay
            );
            #[cfg(target_os = "android")]
            let line = if let Some(android) = &state.android {
                let remaining = state
                    .deadline
                    .map(|end| end.saturating_duration_since(Instant::now()));
                format!(
                    "{line} forced={} route={} reason={} remaining={remaining:?} budget={:?}",
                    state.forced_relay, android.route.unwrap_or("pending"), state.reason, state.budget()
                )
            } else {
                line
            };
            // A quick render must not hide the round start, or vice versa.
            const INTERVAL: Duration = Duration::from_millis(100);
            match state.phase {
                Phase::Connecting => hbb_common::throttled_log!(INTERVAL, info, "{line}"),
                Phase::Ready => hbb_common::throttled_log!(INTERVAL, info, "{line}"),
                Phase::Failed => hbb_common::throttled_log!(INTERVAL, info, "{line}"),
                #[cfg(target_os = "android")]
                Phase::Auth => hbb_common::throttled_log!(INTERVAL, info, "{line}"),
                #[cfg(target_os = "android")]
                Phase::Image => hbb_common::throttled_log!(INTERVAL, info, "{line}"),
                _ => hbb_common::throttled_log!(INTERVAL, info, "{line}"),
            }
        }
        let delay = if state.phase == Phase::Waiting {
            state.wake_at().map_or(0, |when| {
                when.saturating_duration_since(Instant::now())
                    .as_secs_f64()
                    .ceil() as u64
            })
        } else {
            0
        };
        let mut event = vec![
            ("phase", phase.to_owned()),
            ("round", state.round.to_string()),
            ("attempt", state.attempt.to_string()),
            ("delay", delay.to_string()),
            ("relay", u8::from(state.relay).to_string()),
            ("can_relay", u8::from(self.can_relay).to_string()),
            ("forced_relay", u8::from(state.forced_relay).to_string()),
            ("reason", state.reason.to_owned()),
        ];
        if state.phase == Phase::Ready {
            let supported = state.accepts_live(state.round) && state.live.link.is_some();
            let mode = if state.pinned_relay { "relay" } else { "auto" };
            event.extend([
                ("live_route", u8::from(supported).to_string()),
                ("route_mode", mode.to_owned()),
                ("link_state", state.live.state.to_owned()),
            ]);
        }
        self.ui.push_event("recovery", &event, &[]);
    }

    // These transitions are synchronous: the event must precede the corresponding
    // dialog, or the first texture event, on every attached window's stream.
    fn phase(&self, phase: Phase) {
        let mut state = self.state.lock().unwrap();
        if state.phase == phase
            || (phase == Phase::Connecting && state.phase != Phase::Auth)
            || (phase == Phase::Image && state.phase == Phase::Ready)
            || matches!(
                state.phase,
                Phase::Waiting | Phase::Paused | Phase::Failed | Phase::Legacy
            )
        {
            return;
        }
        state.transition(phase, Instant::now());
        // Resuming after a prompt is not another connection round.
        self.publish(&state, phase != Phase::Connecting);
        if phase == Phase::Image {
            self.ui.reset_recovery_renderers(state.round);
        }
        let _ = self.tx.send((Action::Changed, state.round));
    }

    pub(crate) fn prompt(&self, ty: &str) {
        if matches!(
            ty,
            "input-password"
                | "re-input-password"
                | "input-2fa"
                | "wait-remote-accept-nook"
                | "insecure-connection-nocancel-hasclose"
        ) && self.state.lock().unwrap().phase == Phase::Connecting
        {
            self.auth();
        }
    }

    pub(crate) fn login_error(&self, error: &str) {
        if crate::client::LOGIN_ERROR_MAP
            .get(error)
            .is_some_and(|entry| entry.try_again)
        {
            self.auth();
        }
    }

    pub(crate) fn image(&self) {
        self.phase(Phase::Image);
    }

    pub(crate) fn legacy(&self) {
        self.phase(Phase::Legacy);
    }

    pub(crate) fn auth(&self) {
        self.phase(Phase::Auth);
    }

    pub(crate) fn submitted(&self) {
        self.phase(Phase::Connecting);
    }

    pub(crate) fn ready(&self) -> bool {
        self.state.lock().unwrap().phase == Phase::Ready
    }

    pub(crate) fn pinned_relay(&self) -> bool {
        self.state.lock().unwrap().pinned_relay
    }

    pub(crate) fn attach_live(&self, link: Link) {
        let mut state = self.state.lock().unwrap();
        if !self.can_relay
            || state.forced_relay
            || state.round == 0
            || state.live.link.is_some()
            || !matches!(
                state.phase,
                Phase::Connecting | Phase::Auth | Phase::Image | Phase::Ready
            )
        {
            return;
        }
        state.live.link = Some(link);
        if state.phase == Phase::Ready {
            state.refresh_link(Instant::now());
            self.publish(&state, false);
        }
    }

    pub(crate) fn link_tick(&self) {
        let mut state = self.state.lock().unwrap();
        if state.phase == Phase::Ready && state.refresh_link(Instant::now()) {
            self.publish(&state, false);
        }
    }

    pub(crate) fn video_recovering(&self) {
        let mut state = self.state.lock().unwrap();
        if state.phase == Phase::Ready {
            let now = Instant::now();
            state.live.video_until = Some(now + super::VIDEO_NOTICE);
            if state.refresh_link(now) {
                self.publish(&state, false);
            }
        }
    }

    fn live_action(&self, round: u32, command: Command) {
        let state = self.state.lock().unwrap();
        if state.accepts_live(round) {
            Self::send_live(&state, command);
        }
    }

    fn send_live(state: &State, command: Command) {
        if let Some(link) = &state.live.link {
            if !link.request(command) {
                hbb_common::log::trace!("Live route command queue unavailable");
            }
        }
    }

    pub(crate) fn allow_os_login(&self, wake_only: bool) -> bool {
        let phase = self.state.lock().unwrap().phase;
        phase == Phase::Ready || (wake_only && phase == Phase::Image)
    }

    pub(crate) fn suggest_route(&self) {
        let state = self.state.lock().unwrap();
        if self.can_relay && !state.forced_relay && state.phase == Phase::Ready {
            self.ui.push_event::<&str>("route_hint", &[], &[]);
        }
    }

    // A blocked inline send also blocks io_loop's normal peer watchdogs.
    pub(crate) fn io_progress(&self) {
        self.state.lock().unwrap().last_tick = Some(Instant::now());
    }

    #[cfg(target_os = "android")]
    pub(crate) fn transport_connected(&self, round: u32, route: &'static str) {
        let mut state = self.state.lock().unwrap();
        if !state.transport_connected(round, route) {
            return;
        }
        hbb_common::throttled_log!(
            Duration::from_millis(100), info,
            "session recovery: round={round} phase=transport route={route} elapsed={:?} round_limit={:?}",
            state.since.elapsed(), super::BUDGET
        );
        let _ = self.tx.send((Action::Changed, round));
    }

    #[cfg(target_os = "android")]
    pub(crate) fn route_upgraded(&self, route: &'static str) {
        if let Some(android) = &mut self.state.lock().unwrap().android {
            android.route = Some(route);
        }
    }

    #[cfg(target_os = "android")]
    pub(crate) fn network_restored(&self) {
        let mut state = self.state.lock().unwrap();
        if state.network_restored(Instant::now()) && state.phase == Phase::Waiting {
            let _ = self.tx.send((Action::Sync, state.round));
        }
    }

    #[cfg(target_os = "android")]
    pub(crate) fn network_changed(&self) {
        let mut state = self.state.lock().unwrap();
        if state.live.link.is_some() && state.network_changed(Instant::now()) {
            Self::send_live(&state, Command::Network);
        }
    }

    pub(crate) fn allow_lan(&self) -> bool {
        self.state.lock().unwrap().allow_lan
    }

    pub(crate) fn can_retry(&self) -> bool {
        matches!(
            self.state.lock().unwrap().phase,
            Phase::Connecting | Phase::Image | Phase::Ready
        )
    }

    pub(crate) fn close(&self) {
        let _ = self.tx.send((Action::Close, 0));
    }

    pub(crate) fn reconnect(&self, relay: bool) {
        let round = self.state.lock().unwrap().round;
        let _ = self.tx.send((
            if relay && self.can_relay {
                Action::Relay
            } else {
                Action::Retry
            },
            round,
        ));
    }

    #[cfg(target_os = "android")]
    fn log_interruption(state: &State, reason: &'static str) {
        if let Some(android) = &state.android {
            let stage = match state.phase {
                Phase::Connecting if android.route.is_none() => "rendezvous_or_transport",
                Phase::Connecting => "login",
                phase => phase.name(),
            };
            hbb_common::throttled_log!(
                Duration::from_millis(100), info,
                "session recovery: round={} interrupted={stage} elapsed={:?} reason={reason} route={}",
                state.round, state.since.elapsed(),
                android.route.unwrap_or("pending")
            );
        }
    }

    fn interrupted<T: InvokeUiSession>(&self, session: &Session<T>, reason: &'static str) -> Next {
        let lc = session.lc.read().unwrap();
        // Waiting for a host to finish closing isn't a fault on the current route.
        let fallback = reason != "session_closing" && self.can_relay && lc.direct == Some(true) && !lc.policy_relay;
        drop(lc);
        let mut state = self.state.lock().unwrap();
        #[cfg(target_os = "android")]
        Self::log_interruption(&state, reason);
        state.interrupted(reason, fallback, Instant::now());
        if state.delay == 0 {
            Next::Start(None)
        } else {
            self.publish(&state, true);
            Next::Stop
        }
    }

    async fn next<T: InvokeUiSession>(
        &self,
        session: &Session<T>,
        rx: &mut mpsc::UnboundedReceiver<Request>,
    ) -> Next {
        loop {
            let wake = self.state.lock().unwrap().wake_at();
            let request = tokio::select! {
                biased;
                request = rx.recv() => request,
                _ = async { if let Some(at) = wake { time::sleep_until(at.into()).await } }, if wake.is_some() => None,
            };
            let mut state = self.state.lock().unwrap();
            let now = Instant::now();
            if let Some((action, round)) = request {
                if !state.accepts(action, round) {
                    continue;
                }
                match action {
                    Action::Close => {
                        if let Some(link) = &state.live.link { drop(link.interrupt("")); }
                        state.end_live();
                        return Next::Close;
                    }
                    Action::Changed => continue,
                    Action::Sync => self.publish(&state, false),
                    Action::Frame => {
                        state.transition(Phase::Ready, now);
                        state.refresh_link(now);
                        self.publish(&state, true);
                    }
                    Action::Cancel => {
                        if let Some(link) = &state.live.link { drop(link.interrupt("")); }
                        if state.phase != Phase::Paused {
                            state.transition(Phase::Paused, now);
                            self.publish(&state, true);
                        }
                        return Next::Stop;
                    }
                    Action::Auto | Action::Retry | Action::Relay => {
                        if let Some(link) = &state.live.link { drop(link.interrupt("")); }
                        return Next::Start(Some(action))
                    }
                }
            } else if state.wake_at() != wake {
                continue;
            } else if state.phase == Phase::Auth {
                #[cfg(target_os = "android")]
                Self::log_interruption(&state, "io_stalled");
                state.transition(Phase::Legacy, now);
                self.publish(&state, true);
                self.ui
                    .msgbox("error", "Connection Error", "Timeout", "", false);
                return Next::Stop;
            } else if state.deadline.is_some_and(|end| end <= now) {
                #[cfg(target_os = "android")]
                Self::log_interruption(&state, "budget_exhausted");
                if state.phase == Phase::Image {
                    state.reason = "no_image";
                } else if state.phase == Phase::Connecting {
                    state.reason = "timeout";
                }
                state.transition(Phase::Failed, now);
                self.publish(&state, true);
                return Next::Stop;
            } else if state.phase == Phase::Waiting {
                return Next::Start(None);
            } else if matches!(state.phase, Phase::Connecting | Phase::Ready) {
                return Next::Lost("timeout");
            } else if state.phase == Phase::Image {
                if state.refreshed {
                    // Count graceful shutdown against the backoff and the same budget.
                    drop(state);
                    return self.interrupted(session, "no_image");
                }
                state.refreshed = true;
                drop(state);
                let display = session
                    .lc
                    .read()
                    .unwrap()
                    .peer_info
                    .as_ref()
                    .map_or(0, |pi| pi.current_display);
                session.refresh_video(display);
            }
        }
    }

    pub(crate) async fn run<T: InvokeUiSession>(&self, session: &Session<T>, first: u32) {
        let Some(mut rx) = self.rx.lock().unwrap().take() else {
            return;
        };
        let mut next = Next::Start(None);
        let mut round = first;
        loop {
            let manual = match next {
                Next::Close => return,
                Next::Stop => {
                    next = self.next(session, &mut rx).await;
                    continue;
                }
                Next::Lost(reason) => {
                    next = self.interrupted(session, reason);
                    continue;
                }
                Next::Start(manual) => manual,
            };
            if self.state.lock().unwrap().round != 0 {
                round = session.connection_round_state.lock().unwrap().new_round();
                session.reconnect_count.fetch_add(1, Ordering::SeqCst);
                // On open the peer normally sends only denials, before PeerInfo.
                *session.server_keyboard_enabled.write().unwrap() = true;
                *session.server_file_transfer_enabled.write().unwrap() = true;
                *session.server_clipboard_enabled.write().unwrap() = true;
                session.lc.write().unwrap().record_permission = true;
            }
            let restarting = session.is_restarting_remote_device();
            let forced_relay = session.lc.read().unwrap().peer_relay || Config::is_proxy();
            let relay = {
                let mut state = self.state.lock().unwrap();
                state.begin(round, manual, restarting, Instant::now());
                state.forced_relay = forced_relay;
                self.publish(&state, true);
                state.relay
            };
            {
                let mut lc = session.lc.write().unwrap();
                lc.peer_info = None;
                lc.temporary_relay = relay;
                lc.policy_relay = forced_relay || relay;
                lc.force_relay = lc.policy_relay || use_ws();
            }
            // Never give detached decoders, clipboard or auto-login workers the
            // UI's replaceable sender. A worker may only talk to its own round.
            let (sender, receiver) = mpsc::unbounded_channel();
            *session.sender.write().unwrap() = Some(sender.clone());
            let mut handler = session.clone();
            handler.sender = Arc::new(RwLock::new(Some(sender.clone())));
            let workers = handler.sender.clone();
            let mut remote = Remote::new(handler, receiver, sender);
            let mut finished = false;
            let control = {
                let io = async {
                    let token = LocalConfig::get_option("access_token");
                    let key = crate::get_key(false).await;
                    remote.io_loop(&key, &token, round).await;
                };
                tokio::pin!(io);
                tokio::select! {
                    biased;
                    command = self.next(session, &mut rx) => {
                        if !matches!(command, Next::Lost(_))
                            && session.connection_round_state.lock().unwrap().is_connected()
                        {
                            workers.write().unwrap().take();
                            if let Some(sender) = session.sender.write().unwrap().take() {
                                let request = if matches!(command, Next::Start(Some(_))) {
                                    Data::CloseForReconnect
                                } else {
                                    Data::Close
                                };
                                let _ = sender.send(request);
                            }
                            // Keep paused/failed and existing backoff visible while
                            // the previous transport delivers the close to the host.
                            if matches!(command, Next::Start(Some(_))) {
                                let mut state = self.state.lock().unwrap();
                                state.transition(Phase::Waiting, Instant::now());
                                state.deadline = None;
                                state.attempt = 1;
                                self.publish(&state, true);
                            }
                            tokio::select! {
                                biased;
                                result = time::timeout(Duration::from_millis(1500), &mut io) => {
                                    finished = result.is_ok();
                                    Some(command)
                                }
                                other = self.next(session, &mut rx), if !matches!(command, Next::Close) => Some(other),
                            }
                        } else {
                            Some(command)
                        }
                    }
                    _ = &mut io => {
                        finished = true;
                        None
                    }
                }
            };
            self.state.lock().unwrap().end_live();
            session.sender.write().unwrap().take();
            remote.end_recovery_round(round, finished).await;
            next = if let Some(command) = control {
                command
            } else if let Some(reason) = remote.recovery_reason {
                Next::Lost(reason)
            } else {
                self.legacy();
                Next::Stop
            };
        }
    }
}

impl<T: InvokeUiSession> Session<T> {
    pub fn recovery_action(&self, action: &str, round: u32) {
        let Some(control) = &self.recovery else {
            return;
        };
        let action = match action {
            "live_auto" => return control.live_action(round, Command::Auto),
            "live_relay" => return control.live_action(round, Command::Relay),
            "auto" => Action::Auto,
            "retry" => Action::Retry,
            "relay" if control.can_relay => Action::Relay,
            "cancel" => Action::Cancel,
            "frame" => Action::Frame,
            "sync" => Action::Sync,
            _ => return,
        };
        let _ = control.tx.send((action, round));
    }
}
