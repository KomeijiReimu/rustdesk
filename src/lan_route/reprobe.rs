//! Rebuild only the candidate. The live relay and route selection stay with the caller.
use super::{policy, sample, stage, Candidate, Scope, PROBE};
use base::{
    config::keys,
    message_proto::{lan_route::Stage, LanRoute},
};
use hbb_common::{
    anyhow::{anyhow, ensure},
    bytes::Bytes,
    config::{Config, LocalConfig},
    rand,
    sodiumoxide::crypto::sign,
    tokio::{sync::mpsc, time::timeout},
    ResultType, Stream,
};
use std::time::Duration;

const POLICY_TIMEOUT: Duration = Duration::from_millis(700);

pub(super) fn permitted(scope: &Scope, host: bool) -> bool {
    if !policy::permitted() || !scope.allowed() {
        return false;
    }
    if host {
        Config::get_option(keys::OPTION_WHITELIST)
            .split(',')
            .all(|s| s.trim().is_empty())
    } else {
        super::wan_route::protected(&scope.server)
            || LocalConfig::get_option(keys::OPTION_ENABLE_WEBRTC) != "N"
    }
}

async fn check_policy(scope: &Scope, root: &sign::PublicKey, host: bool) -> ResultType<()> {
    ensure!(
        policy::root().await.as_ref() == Some(root) && permitted(scope, host),
        "LAN policy changed"
    );
    Ok(())
}

async fn receive(incoming: &mut mpsc::Receiver<LanRoute>, wait: Duration) -> ResultType<LanRoute> {
    timeout(wait, incoming.recv())
        .await?
        .ok_or_else(|| anyhow!("LAN reprobe closed"))
}

fn challenge(mut ready: LanRoute) -> ResultType<Bytes> {
    let nonce = std::mem::take(&mut ready.sample);
    ensure!(
        nonce.len() == 32 && ready == stage(Stage::READY),
        "Invalid LAN reprobe challenge"
    );
    Ok(nonce)
}

pub(super) async fn run(
    scope: Scope,
    root: sign::PublicKey,
    host: bool,
    mut incoming: mpsc::Receiver<LanRoute>,
    outgoing: mpsc::Sender<LanRoute>,
) -> ResultType<Stream> {
    let check = || check_policy(&scope, &root, host);
    let send = |route| timeout(PROBE, outgoing.send(route));
    let local = Bytes::from(rand::random::<[u8; 32]>().to_vec());
    let (client, server, grant, remote) = if host {
        let client = challenge(receive(&mut incoming, PROBE).await?)?;
        check().await?;
        let grant = timeout(
            POLICY_TIMEOUT,
            policy::request(&scope.server, &root, &client, &local),
        )
        .await??;
        (client, local, Bytes::from(grant), String::new())
    } else {
        check().await?;
        send(sample(Stage::READY, local.clone())).await??;
        let offer = receive(&mut incoming, POLICY_TIMEOUT + PROBE).await?;
        ensure!(
            offer.stage.enum_value() == Ok(Stage::OFFER)
                && offer.compare
                && !offer.endpoint.is_empty()
                && offer.sample.is_empty(),
            "Invalid LAN reprobe offer"
        );
        policy::verify(&root, &local, &offer.host_challenge, &offer.grant)?;
        (local, offer.host_challenge, offer.grant, offer.endpoint)
    };

    check().await?;
    let (mut lan, endpoint) = timeout(PROBE, Candidate::open(&remote)).await??;
    check().await?;
    if host {
        send(LanRoute {
            endpoint,
            host_challenge: server.clone(),
            grant: grant.clone(),
            compare: true,
            ..stage(Stage::OFFER)
        })
        .await??;
        let mut answer = receive(&mut incoming, PROBE).await?;
        let endpoint = std::mem::take(&mut answer.endpoint);
        ensure!(
            !endpoint.is_empty() && answer == stage(Stage::ANSWER),
            "Invalid LAN reprobe answer"
        );
        check().await?;
        timeout(PROBE, lan.webrtc()?.set_lan_answer(&endpoint)).await??;
    } else {
        send(LanRoute {
            endpoint,
            ..stage(Stage::ANSWER)
        })
        .await??;
    }

    timeout(PROBE, lan.prove(host, &client, &server)).await??;
    check().await?;
    // Empty READY confirms the peer also verified the binding, not just that it
    // sent a proof. The initial READY with a nonce cannot serve as confirmation.
    send(stage(Stage::READY)).await??;
    ensure!(
        receive(&mut incoming, PROBE).await? == stage(Stage::READY),
        "Missing LAN reprobe confirmation"
    );
    check().await?;
    policy::verify(&root, &client, &server, &grant)?;
    lan.channel.set_max_packet_length(usize::MAX);
    Ok(lan.channel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_nonce_bearing_ready_can_start_a_reprobe() {
        let nonce = Bytes::from(vec![1; 32]);
        assert_eq!(challenge(sample(Stage::READY, nonce.clone())).unwrap(), nonce);
        assert!(challenge(stage(Stage::READY)).is_err());
        assert!(challenge(sample(Stage::READY, Bytes::from(vec![1; 31]))).is_err());
        assert!(challenge(sample(Stage::PROBE, nonce)).is_err());
    }
}
