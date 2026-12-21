
#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn qa15513_discovery_counts_actual_loopback_requests() -> ResultType<()> {
    use hbb_common::tokio::{self, net::{TcpStream, TcpListener}, io::{AsyncReadExt, AsyncWriteExt}};
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = listener.local_addr()?;
    let target = Api {
        target: Target {
            base: format!("http://{endpoint}"), implicit: true, rendezvous: String::new(),
            socks: None, websocket: false, raw_tcp: false,
        },
        proxies: Mutex::default(),
    };
    let mut sent = 0;
    let path = format!("{}/api/heartbeat", target.base());
    let listener = &listener;
    let attempt = |number: usize| async move {
        let mut socket = TcpStream::connect(endpoint).await?;
        let (mut remote, _) = listener.accept().await?;
        socket.write_all(b"probe").await?;
        let mut msg = [0; 5];
        remote.read_exact(&mut msg).await?;
        assert_eq!(msg, *b"probe");
        if number != 1 {
            remote.write_all(if number == 2 {b"503"} else {b"200"}).await?;
        }
        drop(remote);
        let mut status = [0; 3];
        socket.read_exact(&mut status).await?;
        Ok((std::str::from_utf8(&status)?.parse::<u16>()?, String::new()))
    };
    for i in 0..=103 {
        if i == 100 { tokio::time::advance(Duration::from_secs(20)).await; }
        let probe = async {
            sent += 1;
            attempt(sent).await
        };
        let response = target.fallback(&path, Ok((502, "unavailable".to_owned())), || true, probe).await?;
        match i {
            1 => assert_eq!(response.0, 503),
            0 | 2..=99 => assert_eq!(response.0, 502),
            _ => assert_eq!(response.0, 200),
        }
        if i == 99 { assert_eq!(sent, 2); }
    }
    assert_eq!(sent, 6);
    println!("100 attempts: 2 real fallback requests (EOF then 503); 4/4 contacts after recovery");
    Ok(())
}
