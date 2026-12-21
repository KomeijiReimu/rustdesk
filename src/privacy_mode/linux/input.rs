use hbb_common::{anyhow::ensure, bail, ResultType};
use x11rb::{
    connection::Connection,
    protocol::{
        xinput::{
            ChangeReason, ConnectionExt as _, Device, DeviceClassData, DeviceId, DeviceType,
            EventMask, GrabOwner, XIDeviceInfo, XIEventMask, XIGetPropertyItems,
        },
        xproto::{AtomEnum, ConnectionExt as _, GrabMode, GrabStatus, ModMask},
        Event,
    },
    rust_connection::RustConnection,
    CURRENT_TIME, NONE,
};

// This connection alone owns the active grabs. Closing it (including on any
// partial failure) makes X ungrab and reattach the slaves to their masters.
pub(super) struct Input {
    conn: RustConnection,
    expected: Vec<(DeviceId, DeviceType, DeviceId)>,
    exit_keys: Vec<(DeviceId, u32)>,
}

impl Input {
    pub(super) fn open() -> ResultType<Self> {
        Self::open_on(None)
    }

    pub(super) fn open_on(parent: Option<(&str, i32)>) -> ResultType<Self> {
        let (conn, screen) = RustConnection::connect(parent.map(|(display, _)| display))?;
        if let Some((_, pid)) = parent {
            ensure!(super::guest::xorg_pid(&conn)? == pid, "X server changed");
        }
        let root = conn.setup().roots[screen].root;
        let version = conn.xinput_xi_query_version(2, 2)?.reply()?;
        ensure!(
            version.major_version == 2 && version.minor_version >= 2,
            "XInput 2.2 required"
        );
        conn.xinput_xi_select_events(
            root,
            &[EventMask {
                deviceid: Device::ALL.into(),
                mask: vec![XIEventMask::HIERARCHY | XIEventMask::DEVICE_CHANGED],
            }],
        )?
        .check()?;

        let xtest = conn.intern_atom(true, b"XTEST Device")?.reply()?.atom;
        ensure!(xtest != NONE, "Missing XTEST device marker");
        let devices = conn.xinput_xi_query_device(Device::ALL)?.reply()?.infos;
        // Xephyr 21.1.16 can terminate while reattaching a grabbed slave,
        // including when a partially initialized connection closes.
        ensure!(
            !devices.iter().any(|d| d.name.starts_with(b"Xephyr ")),
            "Privacy mode is unavailable on Xephyr"
        );
        let master = |kind| -> ResultType<DeviceId> {
            let mut ids = devices.iter().filter(|d| d.type_ == kind);
            let Some(d) = ids.next() else {
                bail!("Missing XInput master")
            };
            ensure!(
                ids.next().is_none(),
                "Multiple XInput seats are unsupported"
            );
            Ok(d.deviceid)
        };
        let pointer = master(DeviceType::MASTER_POINTER)?;
        let keyboard = master(DeviceType::MASTER_KEYBOARD)?;
        let mut expected = Vec::new();
        let mut exit_keys = Vec::new();
        let mut xtest_pointer = false;
        let mut xtest_keyboard = false;
        let mut local_pointer = false;
        for d in &devices {
            ensure!(d.enabled, "Disabled XInput device");
            let id = d.deviceid;
            let (attachment, name, seen) = match d.type_ {
                DeviceType::MASTER_POINTER | DeviceType::MASTER_KEYBOARD => {
                    ensure!(
                        d.attachment == if id == pointer { keyboard } else { pointer },
                        "Unpaired XInput masters"
                    );
                    expected.push((id, d.type_, d.attachment));
                    continue;
                }
                DeviceType::SLAVE_POINTER => {
                    (pointer, "Virtual core XTEST pointer", &mut xtest_pointer)
                }
                DeviceType::SLAVE_KEYBOARD => {
                    (keyboard, "Virtual core XTEST keyboard", &mut xtest_keyboard)
                }
                _ => bail!("Unattached or unsupported XInput device"),
            };
            ensure!(d.attachment == attachment, "Unexpected XInput attachment");
            let marker = conn
                .xinput_xi_get_property(id, false, xtest, AtomEnum::ANY.into(), 0, 1)?
                .reply()?;
            if marker.type_ != NONE || d.name == name.as_bytes() {
                ensure!(
                    !*seen
                        && d.name == name.as_bytes()
                        && marker.type_ == u32::from(AtomEnum::INTEGER)
                        && marker.bytes_after == 0
                        && matches!(marker.items, XIGetPropertyItems::Data8(v) if v == [1]),
                    "Ambiguous XTEST device"
                );
                *seen = true;
                expected.push((id, d.type_, d.attachment));
                continue;
            }

            let mask = if d.type_ == DeviceType::SLAVE_KEYBOARD {
                exit_keys.extend(exit_key(&conn, d)?);
                XIEventMask::KEY_PRESS
            } else {
                local_pointer = true;
                if d.classes
                    .iter()
                    .any(|c| matches!(c.data, DeviceClassData::Touch(_)))
                {
                    XIEventMask::TOUCH_BEGIN | XIEventMask::TOUCH_UPDATE | XIEventMask::TOUCH_END
                } else {
                    XIEventMask::default()
                }
            };
            let reply = conn
                .xinput_xi_grab_device(
                    root,
                    CURRENT_TIME,
                    NONE,
                    id,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    GrabOwner::NO_OWNER,
                    &[mask.into()],
                )?
                .reply()?;
            ensure!(
                reply.status == GrabStatus::SUCCESS,
                "XInput device grab denied"
            );
            expected.push((id, DeviceType::FLOATING_SLAVE, 0));
        }
        ensure!(
            xtest_pointer && xtest_keyboard && local_pointer && !exit_keys.is_empty(),
            "Incomplete XInput protection or unavailable Ctrl+Shift+P"
        );
        let mut input = Self {
            conn,
            expected,
            exit_keys,
        };
        ensure!(!input.check()?, "Privacy mode cancelled locally");
        Ok(input)
    }

    pub(super) fn check(&mut self) -> ResultType<bool> {
        // Grab-induced detach/reattach need not generate hierarchy events.
        let devices = self
            .conn
            .xinput_xi_query_device(Device::ALL)?
            .reply()?
            .infos;
        ensure!(
            devices.len() == self.expected.len()
                && devices
                    .iter()
                    .all(|d| d.enabled
                        && self.expected.contains(&(d.deviceid, d.type_, d.attachment))),
            "XInput protection lost"
        );
        while let Some(event) = self.conn.poll_for_event()? {
            match event {
                Event::XinputHierarchy(_) => bail!("XInput device hierarchy changed"),
                Event::XinputDeviceChanged(e) if e.reason != ChangeReason::SLAVE_SWITCH => {
                    bail!("XInput device changed")
                }
                Event::Error(_) => bail!("XInput event error"),
                Event::XinputKeyPress(e)
                    if e.response_type & 0x80 == 0
                        && e.deviceid == e.sourceid
                        && e.mods.base == u32::from(ModMask::CONTROL | ModMask::SHIFT)
                        && self.exit_keys.contains(&(e.deviceid, e.detail)) =>
                {
                    return Ok(true)
                }
                _ => {}
            }
        }
        Ok(false)
    }
}

// Use each keyboard's own mapping and depressed modifiers, never the master
// state (which includes remote XTEST input).
fn exit_key(conn: &RustConnection, d: &XIDeviceInfo) -> ResultType<Option<(DeviceId, u32)>> {
    let id = u8::try_from(d.deviceid)?;
    let modifiers = conn
        .xinput_get_device_modifier_mapping(id)?
        .reply()?
        .keymaps;
    let width = modifiers.len() / 8;
    if !modifiers[2 * width..3 * width].iter().any(|&key| key != 0)
        || !modifiers[..width].iter().any(|&key| key != 0)
    {
        return Ok(None);
    }
    let first = conn.setup().min_keycode;
    ensure!(
        first >= 8 && first <= conn.setup().max_keycode,
        "Invalid XInput keycode range"
    );
    let count = conn.setup().max_keycode - first + 1;
    let map = conn
        .xinput_get_device_key_mapping(id, first, count)?
        .reply()?;
    ensure!(map.keysyms_per_keycode != 0, "Empty XInput keymap");
    Ok(map
        .keysyms
        .chunks_exact(map.keysyms_per_keycode.into())
        .position(|keys| keys.contains(&u32::from(b'p')))
        .map(|i| (d.deviceid, u32::from(first) + i as u32)))
}
