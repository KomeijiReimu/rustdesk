use super::{
    cancel, frame,
    route::{Route, MAX_FRAME},
    Action, FileDrag, Output, Transfer, Union,
};
use crate::ipc::{ConnectionTmpl, Data};
use base::{
    file_drag::MAX_READ,
    message_proto::{message, Message},
};
use hbb_common::{
    protobuf::Message as _,
    tokio::io::{duplex, DuplexStream},
};
use std::{collections::HashMap, fs, path::Path};

type Pipe = ConnectionTmpl<DuplexStream>;

async fn ipc(tx: &mut Pipe, rx: &mut Pipe, frame: FileDrag) -> FileDrag {
    tx.send_session_drop(frame).await.unwrap();
    assert!(matches!(
        rx.next().await.unwrap(),
        Some(Data::SessionDropFrame { .. })
    ));
    rx.next_session_drop().await.unwrap()
}

struct Relay {
    server: Pipe,
    cm: Pipe,
    route: Route,
    grant: Option<u64>,
    local_dir: String,
}

impl Relay {
    async fn deliver(
        &mut self,
        from_controller: bool,
        frame: FileDrag,
        to: &mut Transfer,
    ) -> Output {
        let wire = |frame| {
            let mut msg = Message::new();
            msg.set_session_drop(frame);
            let bytes = msg.write_to_bytes().unwrap();
            assert!(!bytes
                .windows(self.local_dir.len())
                .any(|w| w == self.local_dir.as_bytes()));
            match Message::parse_from_bytes(&bytes).unwrap().union {
                Some(message::Union::SessionDrop(frame)) => frame,
                _ => panic!("expected a session drop message"),
            }
        };
        let frame = if from_controller {
            wire(frame)
        } else {
            let mut incoming = ipc(&mut self.cm, &mut self.server, frame).await;
            if incoming.has_begin() && incoming.begin().gesture != 0 {
                // Simulate bind_drop_offer on the verified CM side of IPC only.
                assert_eq!(self.grant.take(), Some(incoming.begin().gesture));
                assert!(!incoming.begin().locally_selected);
                assert!(incoming.begin().destination.is_none());
                assert!(self.route.accept(&incoming, false, false).is_err());
                incoming.mut_begin().gesture = 0;
            }
            incoming
        };
        assert_eq!(self.route.accept(&frame, from_controller, false), Ok(true));
        let frame = if from_controller {
            ipc(&mut self.server, &mut self.cm, frame).await
        } else {
            wire(frame)
        };
        to.process(Action::Incoming(frame)).await.unwrap()
    }
}

#[tokio::test]
async fn controller_and_cm_exchange_files_over_session_and_ipc_frames() {
    let (server, cm) = duplex(MAX_FRAME + 1024);
    let mut relay = Relay {
        server: Pipe::new(server),
        cm: Pipe::new(cm),
        route: Route::default(),
        grant: None,
        local_dir: uuid::Uuid::new_v4().to_string(),
    };
    let dir = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(&relay.local_dir);
    fs::create_dir(&dir).unwrap();
    let mut bytes = vec![0xff; MAX_READ as usize];
    bytes.extend_from_slice(b"\0tail");
    fs::write(dir.join("data"), &bytes).unwrap();
    fs::write(dir.join("empty"), b"").unwrap();
    let (mut controller, mut controlled) = (Transfer::default(), Transfer::default());
    for round in 0..8u64 {
        let controller_sends = round % 2 == 0;
        let (sender, receiver) = if controller_sends {
            (&mut controller, &mut controlled)
        } else {
            (&mut controlled, &mut controller)
        };
        // Keep the legacy manual upload round as well as explicit retrieval.
        let retrieval = !controller_sends && round > 1;
        let paths = ["empty", "data"].map(|name| dir.join(name).to_str().unwrap().to_owned());
        let action = if retrieval {
            let token = 100 + round;
            relay.grant = Some(token);
            Action::Granted(token, 200 + round, paths.into())
        } else {
            Action::Send(paths.into())
        };
        let begin = sender.process(action).await.unwrap().frame.unwrap();
        let id = begin.offer_id;
        if retrieval {
            assert_eq!(id, 200 + round);
            assert_eq!(begin.begin().gesture, 100 + round);
        }
        let offer = relay.deliver(controller_sends, begin, receiver).await;
        assert!(relay.grant.is_none());
        assert_eq!(relay.route.active(), Some(id));
        assert!(offer.frame.is_none());
        let destination = dir.join(format!("return-{round}"));
        let save = if retrieval {
            fs::create_dir(&destination).unwrap();
            let existing = destination.join("data");
            fs::write(&existing, b"local").unwrap();
            let retry = receiver.process(Action::Save(id, existing.to_str().unwrap().into())).await.unwrap();
            assert!(retry.frame.is_none());
            let fields: HashMap<_, _> = retry.event.unwrap().into_iter().collect();
            assert_eq!(fields["state"], "save_retry");
            assert_eq!(fields["offer"], id.to_string());
            assert_eq!(relay.route.active(), Some(id));
            assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);
            Action::Save(id, destination.to_str().unwrap().into())
        } else {
            Action::Accept(id, dir.to_str().unwrap().into())
        };
        let mut reply = receiver.process(save).await.unwrap();
        assert_eq!(reply.frame.as_ref().unwrap().read().request_id, 1);
        for block in 0..2 {
            let chunk = relay
                .deliver(!controller_sends, reply.frame.unwrap(), sender)
                .await;
            reply = relay
                .deliver(controller_sends, chunk.frame.unwrap(), receiver)
                .await;
            if round == 5 && block == 0 {
                assert!(reply.frame.as_ref().unwrap().has_read());
                reply = receiver.process(Action::Cancel(id)).await.unwrap();
                break;
            }
        }
        let done = relay
            .deliver(!controller_sends, reply.frame.unwrap(), sender)
            .await;
        assert_eq!(relay.route.active(), None);
        assert_eq!(fs::read(dir.join("data")).unwrap(), bytes);
        assert!(fs::read(dir.join("empty")).unwrap().is_empty());
        if retrieval {
            assert_eq!(fs::read(destination.join("data")).unwrap(), b"local");
        }
        let expected = if round == 5 { "cancelled" } else { "done" };
        assert!(done.event.unwrap().contains(&("state", expected.into())));
        let event: HashMap<_, _> = reply.event.unwrap().into_iter().collect();
        assert_eq!(event["state"], expected);
        if round == 5 {
            assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);
            continue;
        }
        let saved = Path::new(&event["folder"]);
        if retrieval {
            assert_eq!(saved, destination.as_path());
            assert_eq!(fs::read_dir(saved).unwrap().count(), 3);
            assert_eq!(fs::read(saved.join("data (1)")).unwrap(), bytes);
        } else {
            assert_eq!(saved.parent(), Some(dir.as_path()));
            assert_eq!(fs::read(saved.join("data")).unwrap(), bytes);
        }
        assert!(fs::read(saved.join("empty")).unwrap().is_empty());
    }
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn only_granted_open_failure_has_a_token_bound_empty_ipc_offer() {
    let (a, b) = duplex(MAX_FRAME + 1024);
    let (mut tx, mut rx) = (Pipe::new(a), Pipe::new(b));
    let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let paths = vec![path.to_str().unwrap().to_owned()];
    let mut cm = Transfer::default();
    assert!(Action::from_ui("granted", "1", paths.clone()).is_none());
    assert!(cm.process(Action::Granted(0, 9, paths.clone())).await.unwrap().frame.is_none());
    assert!(cm.process(Action::Send(paths.clone())).await.unwrap().frame.is_none());
    let output = cm.process(Action::Granted(17, 9, paths)).await.unwrap();
    let fields: HashMap<_, _> = output.event.unwrap().into_iter().collect();
    assert_eq!(fields["state"], "source_error");
    assert_eq!(fields["stage"], "open");
    assert_eq!(fields["offer"], "9");
    let mut sentinel = ipc(&mut tx, &mut rx, output.frame.unwrap()).await;
    assert_eq!(sentinel.offer_id, 9);
    assert_eq!(sentinel.begin().gesture, 17);
    assert!(!sentinel.begin().locally_selected);
    assert!(sentinel.begin().entries.is_empty());
    sentinel.mut_begin().gesture = 0;
    assert!(Route::default().accept(&sentinel, false, false).is_err());
}

#[tokio::test]
async fn failed_destination_reaches_sender_over_ipc_without_cancellation_or_success() {
    let (server, cm) = duplex(MAX_FRAME + 1024);
    let mut relay = Relay {
        server: Pipe::new(server), cm: Pipe::new(cm), route: Route::default(), grant: None,
        local_dir: uuid::Uuid::new_v4().to_string(),
    };
    let dir = std::env::temp_dir().canonicalize().unwrap().join(&relay.local_dir);
    fs::create_dir(&dir).unwrap();
    let source = dir.join("source");
    fs::write(&source, b"abc").unwrap();
    let mut sender = Transfer::default();
    let mut receiver = Transfer::default();
    let begin = sender.process(Action::Send(vec![source.to_str().unwrap().into()])).await.unwrap().frame.unwrap();
    let id = begin.offer_id;
    relay.deliver(true, begin, &mut receiver).await;
    let output = receiver.process(Action::Accept(id, source.to_str().unwrap().into())).await.unwrap();
    let end = output.frame.unwrap();
    assert_eq!(end.end(), "save_error:target:unsupported");
    let result = relay.deliver(false, end, &mut sender).await;
    let event: HashMap<_, _> = result.event.unwrap().into_iter().collect();
    assert_eq!(event["state"], "save_error");
    assert_eq!(event["reason"], "unsupported");
    assert!(result.frame.is_none());
    assert_eq!(relay.route.active(), None);
    assert_eq!(fs::read(&source).unwrap(), b"abc");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn oversized_ipc_frames_are_rejected_on_send_and_receive() {
    let (a, b) = duplex(MAX_FRAME + 1024);
    let (mut tx, mut rx) = (Pipe::new(a), Pipe::new(b));
    let oversized = frame(1, Union::End("x".repeat(MAX_FRAME)));
    let raw = oversized.write_to_bytes().unwrap();
    assert!(tx.send_session_drop(oversized).await.is_err());
    // No orphaned JSON header should precede the next valid frame.
    assert_eq!(ipc(&mut tx, &mut rx, cancel(1)).await, cancel(1));
    tx.send_raw(raw.into()).await.unwrap();
    assert!(rx.next_session_drop().await.is_err());
}
