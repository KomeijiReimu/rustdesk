#[cfg(test)]
mod service_probe {
    use super::*;
    use std::{
        env,
        io::{BufRead, BufReader, Write},
        process::{Child, ExitStatus, Stdio},
        sync::mpsc,
        thread,
    };

    const TEST: &str = "platform::linux::server_session::service_probe::qa15513_service_handover";
    const CHILD: &str = "QA15513_SERVICE_CHILD_DISPLAY";
    const TIMEOUT: Duration = Duration::from_secs(10);

    struct Server(Child);

    impl Server {
        fn start(display: &str) -> Self {
            let mut server = Self(
                Command::new(env::current_exe().unwrap())
                    .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
                    .env(CHILD, display)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            let stdout = server.0.stdout.take().unwrap();
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if line == "READY" {
                        let _ = tx.send(());
                        break;
                    }
                }
            });
            rx.recv_timeout(TIMEOUT)
                .unwrap_or_else(|err| panic!("{display}: no READY: {err}"));
            server
        }

        fn close_pipe(&mut self, timeout: Duration) -> Option<ExitStatus> {
            drop(self.0.stdin.take());
            let until = Instant::now() + timeout;
            while Instant::now() < until {
                match self.0.try_wait() {
                    Ok(None) => thread::sleep(Duration::from_millis(20)),
                    result => return result.ok().flatten(),
                }
            }
            None
        }

        fn stop(mut self) {
            assert!(self.0.try_wait().unwrap().is_none());
            assert!(self.0.stdin.is_some());
            let status = self.close_pipe(TIMEOUT).expect("no exit on pipe HUP");
            assert_eq!(status.code(), Some(0));
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            // Only a failed test may need forced cleanup of its own child.
            if self.close_pipe(Duration::from_secs(1)).is_none() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    #[test]
    fn qa15513_service_handover() {
        let uid = users::get_effective_uid();
        if let Ok(display) = env::var(CHILD) {
            watch_service(&["--server".into(), format!("{OWNER}{uid}")]).unwrap();
            let _tray = tray_lock(uid, &display).unwrap();
            writeln!(io::stdout(), "\nREADY").unwrap();
            io::stdout().flush().unwrap();
            thread::sleep(Duration::from_secs(60));
            panic!("service monitor did not exit");
        }

        let held = |display: &str| {
            assert_eq!(
                tray_lock(uid, display).unwrap_err().kind(),
                io::ErrorKind::AddrInUse
            );
        };
        let a = format!("qa15513-{}-old", std::process::id());
        let b = format!("qa15513-{}-new", std::process::id());
        let old = Server::start(&a);
        let mut new = Server::start(&b);
        held(&a);
        held(&b);
        old.stop();
        let _reclaimed = tray_lock(uid, &a).unwrap();
        thread::sleep(Duration::from_millis(1200)); // Cross a full monitor poll interval.
        assert!(new.0.try_wait().unwrap().is_none());
        held(&b);
        new.stop();
    }
}
