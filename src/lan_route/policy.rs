use hbb_common::{
    anyhow::{anyhow, ensure},
    config::{self, Config},
    sha2::{Digest, Sha256},
    socket_client::split_host_port,
    sodiumoxide::crypto::sign,
    tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
    },
    ResultType,
};
use std::time::{SystemTime, UNIX_EPOCH};

const CERT_LEN: usize = 112;
const GRANT_LEN: usize = CERT_LEN + 64;

// Unlike a NAT classification, this is a statement by the operator of the
// configured rendezvous server. Only a domain-separated digest leaves the session.
fn challenge(root: &sign::PublicKey, client: &[u8], host: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"RustDesk/LAN/request/v1\0")
        .chain_update(root.0)
        .chain_update(client)
        .chain_update(host)
        .finalize()
        .into()
}

fn delegation(root: &sign::PublicKey, cert: &[u8]) -> ResultType<sign::PublicKey> {
    ensure!(
        cert.len() == CERT_LEN && &cert[..8] == b"RDLP0001",
        "Missing LAN policy certificate"
    );
    let signed = [&cert[48..], b"RustDesk/LAN/cert/v1\0", &cert[8..48]].concat();
    ensure!(
        sign::verify(&signed, root).is_ok(),
        "Invalid LAN delegation"
    );
    let expiry = u64::from_be_bytes(cert[40..48].try_into()?);
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    ensure!(
        expiry > now && expiry - now <= 43200 + 60,
        "Expired or invalid LAN delegation"
    );
    Ok(sign::PublicKey(cert[8..40].try_into()?))
}

pub(super) fn verify(
    root: &sign::PublicKey,
    client: &[u8],
    host: &[u8],
    grant: &[u8],
) -> ResultType<()> {
    ensure!(
        client.len() == 32 && host.len() == 32 && grant.len() == GRANT_LEN,
        "Invalid LAN grant size"
    );
    let key = delegation(root, &grant[..CERT_LEN])?;
    let signed = [
        &grant[CERT_LEN..],
        b"RustDesk/LAN/allow/v1\0",
        &challenge(root, client, host),
    ]
    .concat();
    ensure!(sign::verify(&signed, &key).is_ok(), "Invalid LAN grant");
    Ok(())
}

pub(super) fn permitted() -> bool {
    !Config::is_proxy()
        && !config::use_ws()
        && !crate::is_udp_disabled()
        && Config::get_option("force-always-relay") != "Y"
}

pub(super) async fn root() -> Option<sign::PublicKey> {
    let key = crate::get_key(true).await;
    if key.is_empty() || key == config::RS_PUB_KEY {
        return None;
    }
    crate::get_rs_pk(&key)
}

async fn connect(server: &str, root: &sign::PublicKey) -> ResultType<(TcpStream, [u8; GRANT_LEN])> {
    let (name, port) =
        split_host_port(server).ok_or_else(|| anyhow!("Invalid rendezvous endpoint"))?;
    ensure!((1..=65530).contains(&port), "Invalid LAN policy port");
    let mut socket = TcpStream::connect(format!("{name}:{}", port + 5)).await?;
    let mut grant = [0; GRANT_LEN];
    socket.read_exact(&mut grant[..CERT_LEN]).await?;
    let _signer = delegation(root, &grant[..CERT_LEN])?;
    Ok((socket, grant))
}

pub(crate) async fn advertised(server: &str) -> bool {
    if crate::is_public(server) || !permitted() {
        return false;
    }
    let Some(root) = root().await else {
        return false;
    };
    matches!(
        hbb_common::timeout(480, connect(server, &root)).await,
        Ok(Ok(_))
    )
}

pub(super) async fn request(
    server: &str,
    root: &sign::PublicKey,
    client: &[u8],
    host: &[u8],
) -> ResultType<Vec<u8>> {
    let (mut socket, mut grant) = connect(server, root).await?;
    socket.write_all(&challenge(root, client, host)).await?;
    socket.read_exact(&mut grant[CERT_LEN..]).await?;
    verify(root, client, host, &grant)?;
    Ok(grant.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_grant_is_bound_to_both_challenges_and_this_operator() {
        let (root, issuer) = sign::gen_keypair();
        let (key, signer) = sign::gen_keypair();
        let (client, host) = ([1; 32], [2; 32]);
        let expiry = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 300;
        let mut grant = b"RDLP0001".to_vec();
        grant.extend(key.0);
        grant.extend(expiry.to_be_bytes());
        let cert = [b"RustDesk/LAN/cert/v1\0".as_slice(), &grant[8..]].concat();
        grant.extend_from_slice(&sign::sign(&cert, &issuer)[..64]);
        let allow = [
            b"RustDesk/LAN/allow/v1\0".as_slice(),
            &challenge(&root, &client, &host),
        ]
        .concat();
        grant.extend_from_slice(&sign::sign(&allow, &signer)[..64]);
        assert!(verify(&root, &client, &host, &grant).is_ok());
        assert!(verify(&root, &[3; 32], &host, &grant).is_err());
        assert!(verify(&root, &client, &[4; 32], &grant).is_err());
        assert!(verify(&key, &client, &host, &grant).is_err());
        grant[GRANT_LEN - 1] ^= 1;
        assert!(verify(&root, &client, &host, &grant).is_err());
    }
}
