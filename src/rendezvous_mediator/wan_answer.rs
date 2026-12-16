use super::{AnswererSlot, RendezvousMediator, ServerPtr};
use crate::{client::wan_route, secure_signal};
use base::config::keys;
use hbb_common::{
    config::{Config, CONNECT_TIMEOUT},
    log,
    rendezvous_proto::{secure_signal::Kind, SecureSignal},
    timeout, tokio,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

impl RendezvousMediator {
    pub(super) fn wake_answerer(
        &self,
        wake: SecureSignal,
        server: &ServerPtr,
        last: &mut Option<Instant>,
    ) {
        let expected = SecureSignal {
            kind: Kind::WAKE.into(),
            ticket: wake.ticket.clone(),
            ..Default::default()
        };
        if wake != expected
            || wake.ticket.len() != 32
            || last.is_some_and(|at| at.elapsed() < Duration::from_millis(250))
            || !can_answer(&self.host)
        {
            return;
        }
        let Some(slot) = AnswererSlot::take() else {
            return;
        };
        *last = Some(Instant::now());
        let host = self.host.clone();
        let server = server.clone();
        tokio::spawn(async move {
            let key = crate::get_key(true).await;
            let result = timeout(
                CONNECT_TIMEOUT,
                secure_signal::connect(&host, &key, "", &wake.ticket, slot),
            )
            .await;
            let Ok(Ok(path)) = result else {
                log::trace!("Authenticated direct answer unavailable");
                return;
            };
            if !can_answer(&host) {
                return;
            }
            let meta = crate::server::ConnectionMeta {
                is_kcp: path.kcp.is_some(),
                wan_kcp: path.kcp.map(Arc::new),
                require_verified_direct: true,
                lan_rendezvous: wan_route::allowed(&host).then(|| crate::lan_route::Scope::new(&host)),
                ..Default::default()
            };
            if let Err(err) =
                crate::server::create_tcp_connection(server, path.stream, path.address, true, meta)
                    .await
            {
                log::trace!("Authenticated direct session ended: {err}");
            }
        });
    }
}

fn can_answer(host: &str) -> bool {
    wan_route::transports(host) != 0
        && !Config::get_option(keys::OPTION_WHITELIST)
            .split(',')
            .any(|ip| !ip.trim().is_empty())
}
