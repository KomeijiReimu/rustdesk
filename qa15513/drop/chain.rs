// Compiled only in the temporary Windows CI checkout. A test-only single remote
// models an already-authorized session, not a network, Flutter engine or service.
mod session_drop;
include!("qa-input.rs");
mod ipc {
    include!("qa-phase.rs");
    #[derive(Debug)]
    pub enum Data {
        SessionDropReady { reverse: bool },
        SessionDropGesture { token: u64, phase: DropGesture },
    }
}
mod server {
    use std::sync::Mutex;
    use tokio::sync::mpsc::UnboundedSender;
    #[derive(PartialEq)]
    enum AuthConnType { Remote }
    struct Remote { conn_type: AuthConnType, conn_id: i32, sender: UnboundedSender<()> }
    static AUTHED_CONNS: Mutex<Vec<Remote>> = Mutex::new(Vec::new());
    mod connection {
        use crate::{input::*, ipc::{Data, DropGesture}, session_drop::{Action, Output, route::Route, Transfer}};
        use base::{file_drag::MAX_READ, message_proto::{FileDrag, MouseEvent, Message}};
        use hbb_common::protobuf::Message as _;
        use std::{env, fs, path::{Path, PathBuf}, process::Stdio, time::Duration};
        use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader}, process::Command, sync::mpsc, time::{sleep, timeout}};

        mod gesture { include!("server/connection/session_drop/gesture.rs"); }
        fn interactive() -> bool { env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted") }
        struct Inner { id: i32 }
        struct Login { session_drop_explicit: bool, desktop_drop: bool, desktop_drop_target: bool }
        #[derive(Default)]
        struct State { route: Route, gestures: gesture::Gestures }
        struct Connection<'a> {
            inner: &'a Inner, lr: Login, session_drop: State,
            tx_to_cm: mpsc::UnboundedSender<Data>, tx_from_authed: mpsc::UnboundedSender<()>,
        }
        impl Connection<'_> {
            fn can_drop(&self) -> bool { !self.tx_to_cm.is_closed() }
            fn supports_session_drop_show(&self) -> bool { self.lr.session_drop_explicit }
            fn send_to_cm(&self, data: Data) { self.tx_to_cm.send(data).unwrap(); }
            fn mouse(&mut self, kind: i32) {
                self.drop_mouse(&MouseEvent { mask: kind | (MOUSE_BUTTON_LEFT << 3), ..Default::default() });
            }
            fn relay(&mut self, mut frame: FileDrag, peer: bool, local: &str) -> FileDrag {
                if frame.has_begin() {
                    assert!(!peer && frame.begin().gesture != 0);
                    assert!(self.bind_drop_offer(&mut frame, false));
                    assert_eq!(frame.begin().gesture, 0);
                }
                assert!(self.drop_owner_current());
                assert_eq!(self.session_drop.route.accept(&frame, peer, false), Ok(true));
                let mut envelope = Message::new();
                envelope.set_session_drop(frame);
                let wire = envelope.write_to_bytes().unwrap();
                assert!(!wire.windows(local.len()).any(|w| w == local.as_bytes()));
                match Message::parse_from_bytes(&wire).unwrap().union {
                    Some(base::message_proto::message::Union::SessionDrop(drop)) => drop,
                    _ => panic!("missing file message"),
                }
            }
        }

        async fn native(conn: &mut Connection<'_>, source: &Path, token: u64) -> (u64, Vec<String>) {
            let dir = PathBuf::from(env::var_os("RUNNER_TEMP").unwrap());
            let mut child = Command::new(dir.join("ole-chain.exe"))
                .arg(source).arg(token.to_string()).stdin(Stdio::piped()).stdout(Stdio::piped())
                .kill_on_drop(true).spawn().unwrap();
            let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
            conn.mouse(MOUSE_TYPE_DOWN);
            assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("READY"));
            conn.mouse(MOUSE_TYPE_UP);
            let mut send = child.stdin.take().unwrap();
            send.write_all(b"RELEASE\n").await.unwrap();
            send.flush().await.unwrap();
            drop(send);
            let echoed = lines.next_line().await.unwrap().unwrap();
            let stamp = lines.next_line().await.unwrap().unwrap();
            let file = lines.next_line().await.unwrap().unwrap();
            assert!(lines.next_line().await.unwrap().is_none());
            assert!(child.wait().await.unwrap().success());
            assert!(Path::new(&file) == source && echoed == token.to_string());
            let event = Action::from_ui("drag", &format!("{echoed},{stamp}"), vec![file]).unwrap();
            let Action::Drag(received, at, paths) = event else { panic!("wrong native action") };
            assert_eq!(received, token);
            (at, paths)
        }

        fn expect(output: &Output, state: &str) {
            let fields = output.event.as_ref().unwrap();
            assert!(fields.iter().any(|(k, v)| *k == "state" && v == state), "expected {state}");
        }

        #[tokio::test]
        async fn qa_native_release_to_ntfs() {
            assert_eq!(env::var("GITHUB_ACTIONS").unwrap(), "true");
            assert_eq!(env::var("ImageOS").unwrap(), "win22");
            assert!(interactive());
            let id = uuid::Uuid::new_v4().to_string();
            let root = PathBuf::from(env::var_os("RUNNER_TEMP").unwrap()).join(&id);
            let out = root.join("接收目录");
            fs::create_dir(&root).unwrap();
            fs::create_dir(&out).unwrap();
            let source = root.join("原始 文件.bin");
            let bytes: Vec<u8> = (0..MAX_READ * 2 + 3).map(|i| (i % 251) as u8).collect();
            fs::write(&source, &bytes).unwrap();
            fs::write(out.join("原始 文件.bin"), b"keep").unwrap();
            let (tx_to_cm, mut cm) = mpsc::unbounded_channel();
            let (tx_from_authed, _sink) = mpsc::unbounded_channel();
            let inner = Inner { id: 42 };
            let mut conn = Connection { inner: &inner, tx_from_authed, tx_to_cm, session_drop: State::default(),
                lr: Login { session_drop_explicit: true, desktop_drop: false, desktop_drop_target: false } };
            super::AUTHED_CONNS.lock().unwrap().push(super::Remote { conn_type: super::AuthConnType::Remote,
                conn_id: inner.id, sender: conn.tx_from_authed.clone() });
            gesture::remote_joined();
            let (mut sender, mut receiver) = (Transfer::default(), Transfer::default());
            for round in 1..=2 {
                assert!(conn.arm_drop_gesture());
                assert!(matches!(cm.try_recv(), Ok(Data::SessionDropReady { reverse: true })));
                let Data::SessionDropGesture { token, phase: DropGesture::Show } = cm.try_recv().unwrap() else { panic!() };
                let (stamp, paths) = timeout(Duration::from_secs(25), native(&mut conn, &source, token)).await.unwrap();
                // Delivery via Flutter and the CM can queue well past the 900 ms gesture window.
                sleep(Duration::from_secs(2)).await;
                assert!(conn.claim_drop_gesture(token, stamp));
                assert!(matches!(cm.try_recv(), Ok(Data::SessionDropGesture { token: t, phase: DropGesture::Grant }) if t == token));
                assert!(conn.claim_drop_gesture(token, stamp) && cm.try_recv().is_err());
                let offer = sender.process(Action::Granted(token, round, paths)).await.unwrap();
                expect(&offer, "sending");
                let begin = conn.relay(offer.frame.unwrap(), false, &id);
                expect(&receiver.process(Action::Incoming(begin)).await.unwrap(), "offer");
                let save = |path: &Path| Action::from_ui("save", &round.to_string(), vec![path.to_str().unwrap().into()]).unwrap();
                let retry = receiver.process(save(&source)).await.unwrap();
                expect(&retry, "save_retry");
                assert!(retry.frame.is_none());
                let mut response = receiver.process(save(&out)).await.unwrap();
                for _ in 0..if round == 1 { 1 } else { 3 } {
                    let request = conn.relay(response.frame.take().unwrap(), true, &id);
                    assert!(request.has_read());
                    let sent = sender.process(Action::Incoming(request)).await.unwrap();
                    let chunk = conn.relay(sent.frame.unwrap(), false, &id);
                    assert!(chunk.has_chunk());
                    response = receiver.process(Action::Incoming(chunk)).await.unwrap();
                }
                if round == 1 { response = receiver.process(Action::Cancel(round)).await.unwrap(); }
                let state = if round == 1 { "cancelled" } else { "done" };
                expect(&response, state);
                let ack = conn.relay(response.frame.unwrap(), true, &id);
                expect(&sender.process(Action::Incoming(ack)).await.unwrap(), state);
                assert_eq!(conn.session_drop.route.active(), None);
                assert_eq!(fs::read_dir(&out).unwrap().count(), round as usize);
                assert!(fs::read(out.join("原始 文件.bin")).unwrap() == b"keep");
                assert!(fs::read(&source).unwrap() == bytes);
            }
            assert!(fs::read(out.join("原始 文件 (1).bin")).unwrap() == bytes);
            fs::remove_dir_all(&root).unwrap();
            println!("PASS two OLE drops, delayed claims, cancellation, retry and byte-exact NTFS copy on a simulated session");
        }
    }
}
