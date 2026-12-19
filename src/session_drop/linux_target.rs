//! Ask the X11 drop target for its destination via XDND / X Direct Save.
//! The probe never transfers data; the receiver pins the returned directory.

use hbb_common::{anyhow::ensure, bail, libc, rand, ResultType};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    protocol::{res, xproto::*, Event},
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
    COPY_DEPTH_FROM_PARENT, NONE,
};

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        XdndAware, XdndProxy, XdndSelection, XdndDirectSave0, XdndActionCopy,
        XdndEnter, XdndPosition, XdndStatus, XdndLeave, XdndDrop, XdndFinished,
        text: b"text/plain",
    }
}

fn directory(value: &[u8], name: &str) -> ResultType<PathBuf> {
    let uri = std::str::from_utf8(value)?;
    let Some(raw) = uri.strip_prefix("file:///") else {
        bail!("Expected a local XDS file URI");
    };
    ensure!(
        raw.split('/').all(|part| !part.is_empty())
            && raw.rsplit('/').next() == Some(name)
            && raw.bytes().all(|b| b.is_ascii_graphic())
            && raw.match_indices('%').all(|(i, _)| {
                raw.as_bytes().get(i + 1..i + 3).is_some_and(|digits| {
                    digits.iter().all(u8::is_ascii_hexdigit) && !digits.eq_ignore_ascii_case(b"2f")
                })
            }),
        "Malformed or renamed XDS destination"
    );
    // URL parsing can silently remove dot segments (including encoded dots),
    // normalize backslashes, or split off a query/fragment. Accept none of those.
    let url = url::Url::parse(uri)?;
    ensure!(
        url.path().strip_prefix('/') == Some(raw),
        "Redirected XDS path"
    );
    let Ok(mut path) = url.to_file_path() else {
        bail!("Not a local XDS file");
    };
    ensure!(
        path.is_absolute()
            && path
                .to_str()
                .is_some_and(|p| !p.contains('\\') && !p.contains(char::is_control))
            && path.pop(),
        "Invalid XDS directory"
    );
    Ok(path)
}

#[derive(PartialEq)]
struct Target {
    window: Window,
    recipient: Window,
    version: u32,
    position: (i16, i16),
    client: (u32, u32),
}

struct Probe {
    conn: RustConnection,
    atoms: Atoms,
    source: Window,
    root: Window,
    x: i16,
    y: i16,
    deadline: Instant,
}

impl Probe {
    // GTK uses a separate, invisible requestor window. XRes binds it to the
    // receiving X connection without trusting a client-supplied _NET_WM_PID.
    fn client(&self, window: Window) -> ResultType<(u32, u32)> {
        let spec = res::ClientIdSpec {
            client: window,
            mask: res::ClientIdMask::LOCAL_CLIENT_PID,
        };
        let reply = res::query_client_ids(&self.conn, &[spec])?.reply()?;
        if let [id] = reply.ids.as_slice() {
            if let [pid] = id.value.as_slice() {
                ensure!(id.spec.client != NONE && *pid != 0, "Invalid XDS client");
                return Ok((id.spec.client, *pid));
            }
        }
        bail!("No local XDS client")
    }

    fn property(&self, window: Window, atom: Atom, kind: AtomEnum) -> ResultType<Option<u32>> {
        let reply = self
            .conn
            .get_property(false, window, atom, kind, 0, 1)?
            .reply()?;
        if reply.type_ == NONE {
            return Ok(None);
        }
        ensure!(
            reply.type_ == u32::from(kind)
                && reply.format == 32
                && reply.value_len == 1
                && reply.bytes_after == 0,
            "Invalid XDND property"
        );
        Ok(reply.value32().and_then(|mut values| values.next()))
    }

    fn target(&self) -> ResultType<Target> {
        let a = self.atoms;
        let mut window = self.root;
        // Follow only the topmost mapped child at this exact pixel, including
        // through WM frames. Never fall through to an obscured window.
        for _ in 0..32 {
            let pos = self
                .conn
                .translate_coordinates(self.root, window, self.x, self.y)?
                .reply()?;
            ensure!(pos.same_screen, "XDND target changed screens");
            if window != self.root {
                let proxy = self.property(window, a.XdndProxy, AtomEnum::WINDOW)?;
                let recipient = proxy.unwrap_or(window);
                if proxy.is_some() {
                    ensure!(
                        recipient != NONE
                            && self.property(recipient, a.XdndProxy, AtomEnum::WINDOW)? == proxy,
                        "Invalid XDND proxy"
                    );
                }
                if let Some(version) = self.property(recipient, a.XdndAware, AtomEnum::ATOM)? {
                    ensure!((3..=255).contains(&version), "Unsupported XDND version");
                    return Ok(Target {
                        window,
                        recipient,
                        version: version.min(5),
                        position: (pos.dst_x, pos.dst_y),
                        client: self.client(recipient)?,
                    });
                }
                ensure!(proxy.is_none(), "Unsupported XDND proxy");
            }
            if pos.child == NONE {
                break;
            }
            window = pos.child;
        }
        bail!("No XDND window at drop position")
    }

    fn verify(&self, target: &Target) -> ResultType<()> {
        ensure!(
            self.target()? == *target
                && self
                    .conn
                    .get_selection_owner(self.atoms.XdndSelection)?
                    .reply()?
                    .owner
                    == self.source,
            "XDND target or selection changed"
        );
        Ok(())
    }

    fn next(&self) -> ResultType<Event> {
        while Instant::now() < self.deadline {
            if let Some(event) = self.conn.poll_for_event()? {
                return Ok(event);
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        bail!("XDND destination timed out")
    }

    fn message(&self, target: &Target, atom: Atom, data: [u32; 5]) -> ResultType<u16> {
        let event = ClientMessageEvent::new(32, target.window, atom, data);
        let cookie = self
            .conn
            .send_event(false, target.recipient, EventMask::NO_EVENT, event)?;
        let sequence = cookie.sequence_number() as u16;
        cookie.check()?;
        Ok(sequence)
    }

    fn response(
        &self,
        event: Event,
        target: &Target,
        atom: Atom,
        after: u16,
    ) -> ResultType<[u32; 5]> {
        let Event::ClientMessage(event) = event else {
            bail!("Unexpected XDND event");
        };
        let data = event.data.as_data32();
        ensure!(
            event.sequence >= after
                && event.window == self.source
                && event.format == 32
                && event.type_ == atom
                && data[0] == target.window,
            "Unexpected XDND response"
        );
        Ok(data)
    }

    fn property_time(&self, after: u16) -> ResultType<Timestamp> {
        let Event::PropertyNotify(event) = self.next()? else {
            bail!("Missing XDS property change");
        };
        ensure!(
            event.response_type == PROPERTY_NOTIFY_EVENT
                && event.sequence >= after
                && event.window == self.source
                && event.atom == self.atoms.XdndDirectSave0
                && event.state == Property::NEW_VALUE
                && event.time != 0,
            "Invalid XDS property change"
        );
        Ok(event.time)
    }

    fn run(&self, target: &Target, name: &str) -> ResultType<PathBuf> {
        let c = &self.conn;
        let a = self.atoms;
        let source = self.source;
        c.change_property8(
            PropMode::REPLACE,
            source,
            a.XdndDirectSave0,
            a.text,
            name.as_bytes(),
        )?
        .check()?;
        let time = self.property_time(0)?;

        // Keep the owner check and claim atomic. This connection is dedicated
        // to the probe: closing it also releases the grab on any X11 error.
        c.grab_server()?;
        let available = c.get_selection_owner(a.XdndSelection)?.reply()?.owner == NONE;
        if available {
            c.set_selection_owner(source, a.XdndSelection, time)?;
        }
        c.ungrab_server()?.check()?;
        ensure!(available, "Another XDND drag is active");
        self.verify(target)?;

        self.message(
            target,
            a.XdndEnter,
            [source, target.version << 24, a.XdndDirectSave0, 0, 0],
        )?;
        let accepted = (|| -> ResultType<()> {
            let xy = (self.x as u32) << 16 | self.y as u32;
            let sent = self.message(
                target,
                a.XdndPosition,
                [source, 0, xy, time, a.XdndActionCopy],
            )?;
            let status = self.response(self.next()?, target, a.XdndStatus, sent)?;
            ensure!(
                status[1] & 1 != 0 && status[4] == a.XdndActionCopy,
                "XDS copy refused"
            );
            self.verify(target)
        })();
        if let Err(err) = accepted {
            self.message(target, a.XdndLeave, [source, 0, 0, 0, 0])?;
            return Err(err);
        }
        let dropped = self.message(target, a.XdndDrop, [source, 0, time, 0, 0])?;
        self.property_time(dropped)?;
        let Event::SelectionRequest(req) = self.next()? else {
            bail!("Missing XDS request");
        };
        ensure!(
            req.response_type == SELECTION_REQUEST_EVENT
                && req.owner == source
                && req.time == time
                && req.selection == a.XdndSelection
                && req.target == a.XdndDirectSave0
                && req.requestor != NONE
                && req.property != NONE
                && self.client(req.requestor)? == target.client,
            "Invalid XDS request"
        );
        self.verify(target)?;
        // The ICCCM requestor must delete its result property first. Do not
        // overwrite an unrelated property named in a conflicting request.
        let result = c
            .get_property(false, req.requestor, req.property, AtomEnum::ANY, 0, 0)?
            .reply()?;
        ensure!(result.type_ == NONE, "XDS result property already in use");
        let value = c
            .get_property(false, source, a.XdndDirectSave0, a.text, 0, 4096)?
            .reply()?;

        // XDS 'E' declines writing the probe file. Never claim it was saved
        // ('S') or offer a fallback transfer ('F'). GTK may clear XDS on 'E'.
        c.change_property8(
            PropMode::REPLACE,
            req.requestor,
            req.property,
            AtomEnum::STRING,
            b"E",
        )?
        .check()?;
        let notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time,
            requestor: req.requestor,
            selection: req.selection,
            target: req.target,
            property: req.property,
        };
        let sent = c.send_event(false, req.requestor, EventMask::NO_EVENT, notify)?;
        let sequence = sent.sequence_number() as u16;
        sent.check()?;
        let mut event = self.next()?;
        if let Event::PropertyNotify(change) = event {
            ensure!(
                change.sequence >= sequence
                    && change.window == source
                    && change.atom == a.XdndDirectSave0,
                "Conflicting XDS reply"
            );
            let cleared = c
                .get_property(false, source, a.XdndDirectSave0, AtomEnum::ANY, 0, 0)?
                .reply()?;
            ensure!(cleared.bytes_after == 0, "XDS destination changed");
            event = self.next()?;
        }
        self.response(event, target, a.XdndFinished, sequence)?;
        self.verify(target)?;
        ensure!(
            value.type_ == a.text && value.format == 8 && value.bytes_after == 0,
            "Invalid XDS URI property"
        );
        directory(&value.value, name)
    }
}

pub(super) fn resolve(x: i32, y: i32) -> ResultType<PathBuf> {
    ensure!(
        unsafe { libc::geteuid() } != 0,
        "XDS requires a user session"
    );
    let (conn, screen) = x11rb::connect(None)?;
    let screen = &conn.setup().roots[screen];
    ensure!(
        (0..i32::from(screen.width_in_pixels)).contains(&x)
            && (0..i32::from(screen.height_in_pixels)).contains(&y),
        "Drop outside X11 screen"
    );
    let atoms = Atoms::new(&conn)?.reply()?;
    let probe = Probe {
        atoms,
        source: conn.generate_id()?,
        root: screen.root,
        conn,
        x: i16::try_from(x)?,
        y: i16::try_from(y)?,
        deadline: Instant::now() + Duration::from_secs(2),
    };
    let target = probe.target()?;
    probe
        .conn
        .create_window(
            COPY_DEPTH_FROM_PARENT,
            probe.source,
            probe.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?
        .check()?;
    probe.run(
        &target,
        &format!("RustDesk-{:032x}", rand::random::<u128>()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xds_uses_the_exact_local_parent() {
        assert_eq!(
            directory(b"file:///home/a/%E6%96%87%20%23%25/probe", "probe").unwrap(),
            PathBuf::from("/home/a/文 #%")
        );
    }

    #[test]
    fn xds_rejects_redirects_malformed_uris_and_changed_names() {
        for uri in [
            "probe",
            "file:/a/probe",
            "file://host/a/probe",
            "file://localhost/a/probe",
            "file:////host/a/probe",
            "sftp:///a/probe",
            "file:///a/other",
            "file:///a/probe/",
            "file:///a/../probe",
            "file:///a/%2e./probe",
            "file:///a/%2F/probe",
            "file:///a/%00/probe",
            "file:///a/%5c/probe",
            "file:///a/%xz/probe",
            "file:///a?x/probe",
            "file:///a#x/probe",
            "file:///a\n/probe",
            "file:///a/./probe",
            "file:///a//probe",
        ] {
            assert!(directory(uri.as_bytes(), "probe").is_err(), "{uri}");
        }
    }
}
