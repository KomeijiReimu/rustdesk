use crate::ipc::Data;
use base::{
    file_drag::{validate_entries, MAX_READ},
    message_proto::{file_drag::Union, FileDrag, FileDragRead},
};
use hbb_common::{protobuf::Message as _, tokio::sync::mpsc::UnboundedSender};
use std::{
    collections::HashMap,
    ffi::{c_char, c_void, CStr, CString},
};

// Room for the 1 MiB of names and protobuf entry/size overhead.
pub(crate) const MAX_FRAME: usize = 2 * 1024 * 1024;
const MAX_ERROR: usize = 1024;

pub(crate) fn interactive() -> bool {
    super::get_current_process_session_id().is_some_and(|sid| sid != 0)
        && !super::is_prelogin()
        && !super::is_locked()
        && !super::desktop_changed()
}

pub(crate) fn frame(offer_id: u64, body: Union) -> FileDrag {
    FileDrag {
        offer_id,
        union: Some(body),
        ..Default::default()
    }
}

pub(crate) fn end(id: u64, reason: &str) -> FileDrag {
    frame(id, Union::End(reason.into()))
}

#[derive(Default)]
pub(crate) struct Offers {
    last_id: u64,
    active: Option<u64>,
    committed: bool,
    requests: HashMap<u32, u32>,
}

impl Offers {
    pub(crate) fn active(&self) -> Option<u64> {
        self.active
    }

    pub(crate) fn finish(&mut self) -> Option<u64> {
        self.committed = false;
        self.requests.clear();
        self.active.take()
    }

    // Ok(false) is an already retired frame: never forward it to a newer native offer.
    pub(crate) fn accept(&mut self, f: &FileDrag, peer: bool) -> Result<bool, &'static str> {
        let id = f.offer_id;
        if peer && matches!(f.union, Some(Union::Begin(_))) {
            if self.active == Some(id) {
                return Ok(false);
            }
            if id == 0 || id <= self.last_id {
                return Err("Expired drag offer");
            }
            if self.active.is_some() {
                return Err("Another file drop is still active");
            }
        } else if self.active != Some(id) {
            return Ok(false);
        }
        if f.compute_size() > MAX_FRAME as u64 {
            return Err("File drag frame is too large");
        }
        match (peer, f.union.as_ref()) {
            (true, Some(Union::Begin(b))) => {
                validate_entries(&b.entries)?;
                self.last_id = id;
                self.active = Some(id);
            }
            (true, Some(Union::Over(_))) if !self.committed => {}
            (true, Some(Union::Commit(_))) if !self.committed => self.committed = true,
            (true, Some(Union::Cancel(_))) => {
                self.finish();
            }
            (true, Some(Union::Chunk(c))) if self.committed => {
                let Some(len) = self.requests.remove(&c.request_id) else {
                    return Ok(false);
                };
                if c.data.len() > len as usize
                    || c.error.len() > MAX_ERROR
                    || c.error.contains('\0')
                    || (!c.error.is_empty() && !c.data.is_empty())
                {
                    return Err("Invalid file drag chunk");
                }
            }
            (false, Some(Union::Feedback(_))) if !self.committed => {}
            // A hover callback can already be queued when the peer commits.
            (false, Some(Union::Feedback(_))) => return Ok(false),
            (false, Some(Union::Read(r)))
                if self.committed && r.length > 0 && r.length <= MAX_READ =>
            {
                if self.requests.len() >= 4096
                    || self.requests.insert(r.request_id, r.length).is_some()
                {
                    return Err("Invalid file drag read request");
                }
            }
            (false, Some(Union::End(e))) if e.len() <= MAX_ERROR => {
                self.finish();
            }
            _ => return Err("Unexpected file drag message"),
        }
        Ok(true)
    }
}

#[repr(C)]
struct RdDragEntry {
    name: *const u16,
    size: u64,
    directory: u8,
}

extern "C" {
    fn rd_file_drag_begin(
        conn: i32,
        offer: u64,
        entries: *const RdDragEntry,
        count: u32,
        x: i32,
        y: i32,
        input_tag: usize,
        ctx: *mut c_void,
        notify: unsafe extern "C" fn(*mut c_void, u32, u32, u32, u64, u32, *const c_char),
        release: unsafe extern "C" fn(*mut c_void),
    ) -> u8;
    fn rd_file_drag_over(conn: i32, offer: u64, x: i32, y: i32);
    fn rd_file_drag_commit(conn: i32, offer: u64, x: i32, y: i32);
    fn rd_file_drag_cancel(conn: i32, offer: u64);
    fn rd_file_drag_close(conn: i32);
    fn rd_file_drag_supply(
        conn: i32,
        offer: u64,
        request_id: u32,
        data: *const u8,
        length: u32,
        error: *const c_char,
    );
}

struct Callback {
    offer: u64,
    tx: UnboundedSender<Data>,
}

unsafe extern "C" fn notify(
    ctx: *mut c_void,
    kind: u32,
    value: u32,
    request_id: u32,
    offset: u64,
    length: u32,
    error: *const c_char,
) {
    let ctx = &*ctx.cast::<Callback>();
    let body = match kind {
        1 => Union::Feedback(value == 1),
        2 => Union::Read(FileDragRead {
            request_id,
            index: value,
            offset,
            length,
            ..Default::default()
        }),
        3 => Union::End(if error.is_null() {
            String::new()
        } else {
            CStr::from_ptr(error).to_string_lossy().into_owned()
        }),
        _ => return,
    };
    // A dropped receiver means this connection's CM task has already exited.
    let _ = ctx.tx.send(Data::FileDragFrame {
        frame: frame(ctx.offer, body),
    });
}

unsafe extern "C" fn release(ctx: *mut c_void) {
    drop(Box::from_raw(ctx.cast::<Callback>()));
}

pub(crate) fn close(conn: i32) {
    unsafe { rd_file_drag_close(conn) }
}

pub(crate) fn dispatch(
    conn: i32,
    f: FileDrag,
    tx: &UnboundedSender<Data>,
) -> Result<(), &'static str> {
    let id = f.offer_id;
    match f.union {
        Some(Union::Begin(b)) => {
            let names: Vec<Vec<u16>> = b
                .entries
                .iter()
                .map(|e| e.name.encode_utf16().chain(Some(0)).collect())
                .collect();
            let entries: Vec<_> = b
                .entries
                .iter()
                .zip(&names)
                .map(|(e, name)| RdDragEntry {
                    name: name.as_ptr(),
                    size: e.size,
                    directory: u8::from(e.directory),
                })
                .collect();
            let ctx = Box::into_raw(Box::new(Callback {
                offer: id,
                tx: tx.clone(),
            }))
            .cast();
            // Begin copies the descriptors synchronously; only success transfers ctx.
            if unsafe {
                rd_file_drag_begin(
                    conn,
                    id,
                    entries.as_ptr(),
                    entries.len() as u32,
                    b.x,
                    b.y,
                    enigo::ENIGO_INPUT_EXTRA_VALUE,
                    ctx,
                    notify,
                    release,
                )
            } == 0
            {
                unsafe { release(ctx) };
                return Err("Windows could not start this file drop");
            }
        }
        Some(Union::Over(p)) => unsafe { rd_file_drag_over(conn, id, p.x, p.y) },
        Some(Union::Commit(p)) => unsafe { rd_file_drag_commit(conn, id, p.x, p.y) },
        Some(Union::Cancel(_)) => unsafe { rd_file_drag_cancel(conn, id) },
        Some(Union::Chunk(c)) => {
            let error = CString::new(c.error).map_err(|_| "Invalid file drag error")?;
            unsafe {
                rd_file_drag_supply(
                    conn,
                    id,
                    c.request_id,
                    c.data.as_ptr(),
                    c.data.len() as u32,
                    error.as_ptr(),
                )
            };
        }
        _ => return Err("Unexpected file drag message from service"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::{FileDragBegin, FileDragEntry};
    use hbb_common::tokio;

    fn begin(id: u64, name: &str) -> FileDrag {
        frame(
            id,
            Union::Begin(FileDragBegin {
                entries: vec![FileDragEntry {
                    name: name.into(),
                    size: 4,
                    ..Default::default()
                }],
                ..Default::default()
            }),
        )
    }

    #[test]
    fn file_drag_only_committed_offers_can_request_data() {
        let mut offers = Offers::default();
        let read = frame(
            1,
            Union::Read(FileDragRead {
                request_id: 7,
                length: 4,
                ..Default::default()
            }),
        );
        assert!(offers.accept(&begin(1, "..\\bad"), true).is_err());
        assert_eq!(offers.accept(&begin(1, "file.txt"), true), Ok(true));
        assert!(offers.accept(&read, true).is_err()); // peer must never request a host file
        assert!(offers.accept(&read, false).is_err());
        assert_eq!(
            offers.accept(&frame(1, Union::Commit(Default::default())), true),
            Ok(true)
        );
        assert_eq!(offers.accept(&read, false), Ok(true));
        assert!(offers.accept(&begin(2, "next.txt"), true).is_err());
        let chunk = frame(
            1,
            Union::Chunk(base::message_proto::FileDragChunk {
                request_id: 7,
                data: vec![1; 5].into(),
                ..Default::default()
            }),
        );
        assert!(offers.accept(&chunk, true).is_err());
    }

    #[test]
    fn file_drag_revocation_retires_callbacks_and_stale_cancel() {
        let mut offers = Offers::default();
        assert_eq!(offers.accept(&begin(1, "old.txt"), true), Ok(true));
        assert_eq!(offers.finish(), Some(1));
        assert!(offers.accept(&begin(1, "reuse.txt"), true).is_err());
        assert_eq!(offers.accept(&begin(2, "new.txt"), true), Ok(true));
        assert_eq!(offers.accept(&end(1, "late native end"), false), Ok(false));
        assert_eq!(
            offers.accept(&frame(1, Union::Cancel(true)), true),
            Ok(false)
        );
        assert_eq!(
            offers.accept(&frame(2, Union::Commit(Default::default())), true),
            Ok(true)
        );
    }

    #[tokio::test]
    async fn file_drag_ipc_frame_preserves_binary_bodies_in_both_directions() {
        use crate::ipc::ConnectionTmpl;
        let (a, b) = tokio::io::duplex(2048);
        let (mut service, mut cm) = (ConnectionTmpl::new(a), ConnectionTmpl::new(b));
        let chunk = frame(
            10,
            Union::Chunk(base::message_proto::FileDragChunk {
                request_id: 3,
                data: vec![0, 255, 17].into(),
                ..Default::default()
            }),
        );
        service.send_file_drag(chunk.clone()).await.unwrap();
        assert!(matches!(
            cm.next().await.unwrap(),
            Some(Data::FileDragFrame { .. })
        ));
        assert_eq!(cm.next_file_drag().await.unwrap(), chunk);
        let done = end(10, "");
        cm.send_file_drag(done.clone()).await.unwrap();
        assert!(matches!(
            service.next().await.unwrap(),
            Some(Data::FileDragFrame { .. })
        ));
        assert_eq!(service.next_file_drag().await.unwrap(), done);
    }
}
