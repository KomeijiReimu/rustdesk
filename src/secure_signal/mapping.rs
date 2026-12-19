use super::{kcp, wan_route};
use hbb_common::{
    anyhow::ensure,
    bail,
    secure_signal::{public_ip, KCP4, KCP6, WEBRTC},
    sha2::{Digest, Sha256},
    timeout,
    tokio::net::UdpSocket,
    webrtc::WebRTCStream,
    ResultType,
};
use std::{net::SocketAddr, sync::Arc};

fn binding_request(ticket: &[u8; 102], host: bool, method: u32) -> [u8; 32] {
    let digest = Sha256::new()
        .chain_update(b"RustDesk/session/stun/v1\0")
        .chain_update(ticket)
        .chain_update([u8::from(host), method as u8])
        .finalize();
    let mut request = [0; 32];
    request[..8].copy_from_slice(b"\x00\x01\x00\x0c\x21\x12\xa4\x42");
    request[8..20].copy_from_slice(&digest[..12]);
    request[20..].copy_from_slice(b"\x80\x22\x00\x08RustDesk");
    request
}

fn binding_response(request: &[u8; 32], response: &[u8]) -> Option<SocketAddr> {
    if response.len() != 32
        || response[..2] != [1, 1]
        || response[2..20] != request[2..20]
        || response[20..26] != [0, 0x20, 0, 8, 0, 1]
    {
        return None;
    }
    let port = u16::from_be_bytes([response[26], response[27]]) ^ 0x2112;
    let ip = u32::from_be_bytes(response[28..].try_into().ok()?) ^ 0x2112_a442;
    let mapped = SocketAddr::from((ip.to_be_bytes(), port));
    (port >= 1024 && public_ip(mapped.ip())).then_some(mapped)
}

fn check_consent(server: &str, key: &str, method: u32) -> ResultType<bool> {
    wan_route::check_root(server, key)?;
    // Also checks that the method itself is still authorized.
    wan_route::public_stun_v1(server, method)
}

async fn pinned_mapping(
    server: &str,
    key: &str,
    method: u32,
    target: SocketAddr,
    request: &[u8; 32],
) -> ResultType<(Arc<UdpSocket>, SocketAddr)> {
    ensure!(public_ip(target.ip()), "Non-public session STUN target");
    let socket = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
    // One extra byte distinguishes a full response from a truncated datagram.
    let mut buf = [0; 33];
    for _ in 0..3 {
        check_consent(server, key, method)?;
        let attempt = async {
            let sent = socket.send_to(request, target).await?;
            ensure!(sent == request.len(), "Incomplete session STUN request");
            loop {
                let (len, source) = socket.recv_from(&mut buf).await?;
                if source == target {
                    if let Some(mapped) = binding_response(request, &buf[..len]) {
                        return Ok(mapped);
                    }
                }
            }
        };
        if let Ok(result) = timeout(200, attempt).await {
            return Ok((socket, result?));
        }
    }
    bail!("Session STUN timed out")
}

pub(crate) async fn discover_session(
    server: &str,
    key: &str,
    host: bool,
    ticket: &[u8; 102],
    method: u32,
    target: SocketAddr,
) -> ResultType<(Arc<UdpSocket>, SocketAddr)> {
    ensure!(
        ticket.starts_with(b"RDAU1") && target.port() != 0,
        "Invalid session mapping request"
    );
    check_consent(server, key, method)?;
    let mapping = match (ticket[5], method, target) {
        (6, KCP6, SocketAddr::V6(_)) => kcp::discover(KCP6, false).await?,
        (4, WEBRTC | KCP4, SocketAddr::V4(_)) => {
            let request = binding_request(ticket, host, method);
            match pinned_mapping(server, key, method, target, &request).await {
                Ok(mapping) => mapping,
                Err(error) => {
                    let public_stun = check_consent(server, key, method)?;
                    if WebRTCStream::wan_stun_servers(public_stun).is_empty() {
                        return Err(error);
                    }
                    kcp::discover(KCP4, public_stun).await?
                }
            }
        }
        _ => bail!("Invalid session mapping family or method"),
    };
    check_consent(server, key, method)?;
    Ok(mapping)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_stun_request_is_bound_to_ticket_role_and_method() {
        let mut ticket = [0; 102];
        ticket[..6].copy_from_slice(b"RDAU1\x04");
        for (i, byte) in ticket[6..].iter_mut().enumerate() {
            *byte = i as u8;
        }
        assert_eq!(
            &binding_request(&ticket, false, WEBRTC),
            b"\x00\x01\x00\x0c\x21\x12\xa4\x42\xf5\x16\x3f\xe5\x93\xec\x9a\xbb\x71\xe2\xc3\x16\x80\x22\x00\x08RustDesk"
        );
        assert_eq!(
            &binding_request(&ticket, true, KCP4)[8..20],
            b"\x6a\x72\x19\x96\xf4\x5c\xf8\xb8\xdf\x4e\x4a\x70"
        );
    }

    #[test]
    fn session_stun_requires_exact_public_xor_mapping() {
        let request = binding_request(&[1; 102], false, WEBRTC);
        let mut response = request;
        response[0] = 1;
        response[20..].copy_from_slice(b"\x00\x20\x00\x08\x00\x01\xe6\x2a\x29\x1a\xa0\x46");
        assert_eq!(
            binding_response(&request, &response),
            Some("8.8.4.4:51000".parse().unwrap())
        );
        assert!(binding_response(&request, &response[..31]).is_none());
        assert!(binding_response(&request, &[&response[..], &[0]].concat()).is_none());
        for i in 0..26 {
            let mut invalid = response;
            invalid[i] ^= 1;
            assert!(binding_response(&request, &invalid).is_none());
        }
        response[26..28].copy_from_slice(b"\x22\xed");
        assert!(binding_response(&request, &response).is_none());
        response[26..].copy_from_slice(b"\x8e\xda\x2b\x12\xa4\x43");
        assert!(binding_response(&request, &response).is_none());
    }
}
