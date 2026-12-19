//! A dedicated connection and a TCP punch can both finish the identity
//! handshake. Only the chosen connection's challenge reaches the login UI.
use super::{
    race_transports_prefer_webrtc,
    wan_route::{self, Route},
};
use crate::lan_route::quality::{prefer_candidate, Samples, SIZES};
use base::message_proto::{message, Message, TestDelay};
use hbb_common::{
    anyhow::ensure,
    bytes::BytesMut,
    futures::future::{BoxFuture, FusedFuture, FutureExt},
    protobuf::Message as _,
    rand::{self, RngCore},
    secure_signal::{KCP4, KCP6, WEBRTC},
    tokio::{
        self,
        time::{timeout, timeout_at, Duration, Instant},
    },
    ResultType, Stream,
};
use std::{collections::VecDeque, io};

pub(super) type Prelude = VecDeque<BytesMut>;

fn method(route: &Route) -> u32 {
    match &route.0 {
        (Stream::WebRTC(rtc), true, _, None, _) if rtc.is_dedicated() => WEBRTC,
        (_, true, _, Some(_), "UDP") => KCP4,
        (_, true, _, Some(_), "IPv6") => KCP6,
        _ => 0,
    }
}

fn allowed(route: &Route, server: &str, key: &str) -> bool {
    let bit = method(route);
    (bit != 0
        || matches!(&route.0, (Stream::Tcp(socket), true, _, None, "TCP")
        if socket.0.get_ref().0.as_ref().tcp_socket().is_some()))
        && permitted(bit, server, key)
}

fn permitted(bit: u32, server: &str, key: &str) -> bool {
    if !wan_route::protected(server) || wan_route::check_root(server, key).is_err() {
        return false;
    }
    if bit != 0 {
        wan_route::transports(server) & bit != 0
    } else {
        crate::get_tcp_punch_enabled()
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Choice {
    First,
    FasterSecond,
    OnlySecond,
}

pub(super) async fn select<'a>(
    pilot: BoxFuture<'a, ResultType<Route>>,
    classic: BoxFuture<'a, ResultType<Route>>,
    window: u64,
    server: &str,
    key: &str,
    prelude: &mut Prelude,
) -> ResultType<Route> {
    let mut pilot = pilot.fuse();
    let mut classic = classic.fuse();
    let mut first = race_transports_prefer_webrtc(
        (&mut pilot).boxed(),
        vec![(&mut classic).boxed()],
        window,
        |route| route.0 .1,
    )
    .await?;
    if !first.0 .1 || first.1 .1 != server || (pilot.is_terminated() && classic.is_terminated()) {
        return Ok(first);
    }
    let remaining = if pilot.is_terminated() {
        classic
    } else {
        pilot
    };
    let other = timeout(Duration::from_millis(window.min(700)), remaining).await;
    ensure!(
        allowed(&first, server, key),
        "Direct authorization withdrawn"
    );
    let Ok(Ok(mut second)) = other else {
        return Ok(first);
    };
    if !second.0 .1
        || second.1 .1 != server
        || !allowed(&second, server, key)
        || first.0 .2.is_none()
        || first.0 .2 != second.0 .2
        || !first.0 .0.is_secured()
        || !second.0 .0.is_secured()
    {
        return Ok(first);
    }
    let mut alternate = Prelude::new();
    first.0 .0.set_max_packet_length(64 * 1024);
    second.0 .0.set_max_packet_length(64 * 1024);
    let methods = [method(&first), method(&second)];
    let choice = compare(
        &mut first.0 .0,
        &mut second.0 .0,
        prelude,
        &mut alternate,
        || methods.iter().all(|&bit| permitted(bit, server, key)),
    )
    .await?;
    if choice != Choice::First && allowed(&second, server, key) {
        second.0 .0.set_max_packet_length(usize::MAX);
        *prelude = alternate;
        return Ok(second);
    }
    ensure!(
        choice != Choice::OnlySecond && allowed(&first, server, key),
        "Direct authorization withdrawn"
    );
    first.0 .0.set_max_packet_length(usize::MAX);
    Ok(first)
}

async fn compare(
    first: &mut Stream,
    second: &mut Stream,
    current: &mut Prelude,
    other: &mut Prelude,
    may_probe: impl FnOnce() -> bool,
) -> ResultType<Choice> {
    let deadline = Instant::now() + Duration::from_millis(700);
    let (a, b) = tokio::join!(
        challenge(first, current, deadline),
        challenge(second, other, deadline)
    );
    if !a? || !matches!(b, Ok(true)) || !may_probe() {
        return Ok(Choice::First);
    }
    let (a, b) = tokio::join!(
        measure(first, current, deadline),
        measure(second, other, deadline)
    );
    match (a, b) {
        (Ok(Some(old)), Ok(Some(new))) if prefer_candidate(old, new) => Ok(Choice::FasterSecond),
        (Err(err), Ok(Some(_))) if transport_lost(&err, first) => Ok(Choice::OnlySecond),
        (Err(err), _) => Err(err),
        _ => Ok(Choice::First),
    }
}

fn transport_lost(err: &hbb_common::anyhow::Error, peer: &Stream) -> bool {
    use io::ErrorKind::*;
    err.is::<tokio::time::error::Elapsed>()
        || err.downcast_ref::<io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                TimedOut
                    | ConnectionReset
                    | ConnectionAborted
                    | BrokenPipe
                    | NotConnected
                    | UnexpectedEof
            ) || (peer.is_webrtc() && e.kind() == Other)
        })
}

fn eof() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "Unexpected EOF before login")
}

async fn challenge(
    peer: &mut Stream,
    pending: &mut Prelude,
    deadline: Instant,
) -> ResultType<bool> {
    let Ok(frame) = timeout_at(deadline, peer.next()).await else {
        return Ok(false);
    };
    let frame = frame.ok_or_else(eof)??;
    let ready = Message::parse_from_bytes(&frame)?.hash().direct_quality;
    pending.push_back(frame);
    Ok(ready)
}

async fn measure(
    peer: &mut Stream,
    pending: &mut Prelude,
    deadline: Instant,
) -> ResultType<Option<Samples>> {
    let mut times = [Duration::ZERO; SIZES.len()];
    for (time, size) in times.iter_mut().zip(SIZES) {
        let mut probe = Message::new();
        let mut data = vec![0; size];
        rand::thread_rng().fill_bytes(&mut data);
        probe.set_test_delay(TestDelay {
            from_client: true,
            direct_probe: data.into(),
            ..Default::default()
        });
        let start = Instant::now();
        if start >= deadline {
            return Ok(None);
        }
        // A cancelled write invalidates this stream. Only reads may time out
        // and keep the original connection, with at most one late echo.
        timeout_at(deadline, crate::lan_route::send_control(peer, &probe)).await??;
        loop {
            let Ok(frame) = timeout_at(deadline, peer.next()).await else {
                return Ok(None);
            };
            let frame = frame.ok_or_else(eof)??;
            let reply = Message::parse_from_bytes(&frame)?;
            if reply == probe {
                *time = start.elapsed();
                break;
            }
            let startup = reply.misc().has_permission_info()
                || matches!(reply.union, Some(message::Union::TestDelay(t)) if !t.from_client);
            pending.push_back(frame);
            if !startup || pending.len() >= 12 {
                return Ok(None);
            }
        }
    }
    Ok((Instant::now() <= deadline).then_some(times))
}

#[cfg(all(test, not(target_os = "ios")))]
mod tests {
    use super::*;
    use crate::lan_route::tests::pair;
    use hbb_common::anyhow::Context;

    async fn echo(mut host: Stream, name: &str, delay: Duration) -> ResultType<()> {
        let mut hash = Message::new();
        hash.mut_hash().direct_quality = true;
        hash.mut_hash().challenge = name.into();
        host.send(&hash).await?;
        let mut permission = Message::new();
        permission.mut_misc().mut_permission_info().enabled = false;
        host.send(&permission).await?;
        for size in SIZES {
            let frame = host.next().await.context("Missing probe")??;
            let probe = Message::parse_from_bytes(&frame)?;
            assert!(probe.test_delay().from_client);
            assert_eq!(probe.test_delay().direct_probe.len(), size);
            tokio::time::sleep(delay).await;
            host.send(&probe).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn later_fast_path_keeps_its_own_login_and_permissions() -> ResultType<()> {
        let (a, mut first) = pair().await?;
        let (b, mut second) = pair().await?;
        let (mut current, mut other) = (Prelude::new(), Prelude::new());
        let (replace, _, _) = tokio::try_join!(
            compare(&mut first, &mut second, &mut current, &mut other, || true),
            echo(a, "first", Duration::from_millis(35)),
            echo(b, "second", Duration::ZERO),
        )?;
        assert_eq!(replace, Choice::FasterSecond);
        for (queue, expected) in [(current, "first"), (other, "second")] {
            assert_eq!(queue.len(), 2);
            assert_eq!(
                Message::parse_from_bytes(&queue[0])?.hash().challenge,
                expected
            );
            assert!(Message::parse_from_bytes(&queue[1])?
                .misc()
                .has_permission_info());
        }
        Ok(())
    }

    #[tokio::test]
    async fn use_a_complete_second_path_only_after_transport_loss() -> ResultType<()> {
        for reject in [false, true] {
            let (mut a, mut first) = pair().await?;
            let (b, mut second) = pair().await?;
            let (mut current, mut other) = (Prelude::new(), Prelude::new());
            let interrupt = async move {
                let mut hash = Message::new();
                hash.mut_hash().direct_quality = true;
                a.send(&hash).await?;
                a.next().await.context("Missing probe")??;
                if reject {
                    let mut msg = Message::new();
                    msg.mut_misc().set_close_reason("Denied".into());
                    a.send(&msg).await?;
                }
                Ok(())
            };
            let (choice, _, _) = tokio::try_join!(
                compare(&mut first, &mut second, &mut current, &mut other, || true),
                interrupt,
                echo(b, "second", Duration::ZERO),
            )?;
            if reject {
                assert_eq!(choice, Choice::First);
                assert_eq!(
                    Message::parse_from_bytes(&current[1])?
                        .misc()
                        .close_reason(),
                    "Denied"
                );
            } else {
                assert_eq!(choice, Choice::OnlySecond);
                assert_eq!(
                    Message::parse_from_bytes(&other[0])?.hash().challenge,
                    "second"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn revoked_authorization_after_challenge_sends_no_probes() -> ResultType<()> {
        let (mut a, mut first) = pair().await?;
        let (mut b, mut second) = pair().await?;
        let mut msg = Message::new();
        msg.mut_hash().direct_quality = true;
        a.send(&msg).await?;
        b.send(&msg).await?;
        assert_eq!(
            compare(
                &mut first,
                &mut second,
                &mut Prelude::new(),
                &mut Prelude::new(),
                || false
            )
            .await?,
            Choice::First
        );
        for (client, host) in [(&mut first, &mut a), (&mut second, &mut b)] {
            client.send(&Message::new()).await?;
            assert!(host.next().await.context("Missing message")??.is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_legacy_challenge_preserves_first_connection_without_probes() -> ResultType<()> {
        let (mut a, mut first) = pair().await?;
        let (mut b, mut second) = pair().await?;
        let mut msg = Message::new();
        msg.mut_hash().challenge = "legacy".into();
        a.send(&msg).await?;
        msg.mut_hash().direct_quality = true;
        b.send(&msg).await?;
        let mut queue = Prelude::new();
        assert_eq!(
            compare(
                &mut first,
                &mut second,
                &mut queue,
                &mut Prelude::new(),
                || true
            )
            .await?,
            Choice::First
        );
        assert_eq!(
            Message::parse_from_bytes(&queue[0])?.hash().challenge,
            "legacy"
        );
        first.send(&Message::new()).await?;
        assert!(a.next().await.unwrap()?.is_empty());
        Ok(())
    }
}
