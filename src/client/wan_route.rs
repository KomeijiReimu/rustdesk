mod consent;
pub(crate) use consent::*;

use super::{Client, KcpStream};
use hbb_common::{anyhow::ensure, config::CONNECT_TIMEOUT, timeout, ResultType, Stream};

pub(super) type Route = (
    (
        Stream,
        bool,
        Option<Vec<u8>>,
        Option<KcpStream>,
        &'static str,
    ),
    (i32, String),
    bool,
);

pub(super) fn verified(route: ResultType<Route>) -> ResultType<Route> {
    let route = route?;
    let ((stream, _, pk, _, _), _, _) = &route;
    ensure!(
        pk.is_some() && stream.is_secured(),
        "Unverified peer identity"
    );
    Ok(route)
}

#[derive(Debug)]
pub(super) struct SignalFailed;

impl std::fmt::Display for SignalFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Dedicated signaling unavailable")
    }
}

pub(super) async fn connect(peer: &str, key: &str, server: &str) -> ResultType<Route> {
    timeout(CONNECT_TIMEOUT, async {
        let mut path = crate::secure_signal::connect(server, key, peer, &[], ()).await?;
        let pk = Client::secure_connection(peer, path.signed_id, key, &mut path.stream).await?;
        ensure!(
            transports(server) & path.family != 0,
            "Direct authorization withdrawn"
        );
        verified(Ok((
            (path.stream, true, pk, path.kcp, path.name),
            (0, server.to_owned()),
            false,
        )))
    })
    .await?
}
