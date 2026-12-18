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
            ipc(&mut self.cm, &mut self.server, frame).await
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
    for controller_sends in [true, false] {
        let (mut sender, mut receiver) = (Transfer::default(), Transfer::default());
        let paths = ["empty", "data"].map(|name| dir.join(name).to_str().unwrap().to_owned());
        let begin = sender
            .process(Action::Send(paths.into()))
            .await
            .unwrap()
            .frame
            .unwrap();
        let id = begin.offer_id;
        let offer = relay.deliver(controller_sends, begin, &mut receiver).await;
        assert!(offer.frame.is_none());
        let mut reply = receiver
            .process(Action::Accept(id, dir.to_str().unwrap().into()))
            .await
            .unwrap();
        for _ in 0..2 {
            let chunk = relay
                .deliver(!controller_sends, reply.frame.unwrap(), &mut sender)
                .await;
            reply = relay
                .deliver(controller_sends, chunk.frame.unwrap(), &mut receiver)
                .await;
        }
        let done = relay
            .deliver(!controller_sends, reply.frame.unwrap(), &mut sender)
            .await;
        assert!(done.event.unwrap().contains(&("state", "done".into())));
        let event: HashMap<_, _> = reply.event.unwrap().into_iter().collect();
        assert_eq!(event["state"], "done");
        let saved = Path::new(&event["folder"]);
        assert_eq!(saved.parent(), Some(dir.as_path()));
        assert_eq!(fs::read(saved.join("data")).unwrap(), bytes);
        assert!(fs::read(saved.join("empty")).unwrap().is_empty());
    }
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
