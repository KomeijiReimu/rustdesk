
#[cfg(test)]
#[tokio::test]
async fn qa15513_real_tcp_roundtrips() -> ResultType<()> {
    use hbb_common::tokio;
    for (new_rtt, old_rtt, expected) in [(1, 5, true), (5, 150, true), (5, 240, true), (5, 350, true), (60, 1, false)] {
        let (mut host, mut peer) = tests::pair().await?;
        let (channel, mut second) = tests::pair().await?;
        let mut candidate = Candidate { channel };
        let echo = async {
            for (stream, rtt) in [(&mut second, new_rtt), (&mut peer, old_rtt)] {
                for size in quality::SIZES {
                    let mut packet = receive(stream).await?;
                    assert_eq!(packet.lan_route().sample.len(), size);
                    packet.mut_lan_route().stage = Stage::ECHO.into();
                    tokio::time::sleep(Duration::from_millis(rtt)).await;
                    stream.send(&packet).await?;
                }
            }
            Ok(())
        };
        let started = Instant::now();
        let (switched, _) = timeout(DECISION, async {
            tokio::try_join!(compare(&mut host, &mut candidate), echo)
        }).await??;
        println!("LAN={new_rtt} ms original={old_rtt} ms selected_lan={switched} elapsed={:?}", started.elapsed());
        assert_eq!(switched, expected);
        send(&mut host, stage(if switched {Stage::COMMIT} else {Stage::ABORT})).await?;
        let decision = receive(&mut peer).await?;
        assert_eq!(decision.lan_route().stage.enum_value(), Ok(if switched {Stage::COMMIT} else {Stage::ABORT}));
        let (sender, reader) = if switched { (&mut candidate.channel, &mut second) } else { (&mut host, &mut peer) };
        sender.send(&Message::new()).await?;
        assert_eq!(timeout(PROBE, receive(reader)).await??, Message::new());
    }
    Ok(())
}
