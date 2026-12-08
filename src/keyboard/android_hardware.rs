use super::{parse_add_lock_modes_modifiers, shortcuts, TO_RELEASE};
use base::message_proto::{KeyEvent, KeyboardMode};
use hbb_common::SessionID;
use rdev::{Event, EventType, Key};

pub(crate) fn dispatch(
    session_id: &SessionID,
    physical_hid: Option<i32>,
    source_code: i32,
    target_hid: i32,
    withheld_modifiers: i32,
    lock_modes: i32,
    down: bool,
    swap: bool,
    send: impl Fn(&KeyEvent),
) {
    let source = physical_hid
        .map(|hid| rdev::usb_hid_key_from_code(hid as _))
        .unwrap_or(Key::Unknown(source_code as _));
    let mut event = Event {
        time: std::time::SystemTime::now(),
        unicode: None,
        position_code: 0,
        platform_code: 0,
        event_type: if down {
            EventType::KeyPress(source)
        } else {
            EventType::KeyRelease(source)
        },
        usb_hid: physical_hid.unwrap_or_default() as _,
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        extra_data: 0,
    };
    if shortcuts::try_dispatch(Some(session_id), &event, "map", || "windows".into(), &send) {
        return;
    }
    let target = rdev::usb_hid_key_from_code(target_hid as _);
    let Some(scan) = rdev::usb_hid_code_to_win_scancode(target_hid as _) else {
        return;
    };
    let mut packet = KeyEvent::new();
    packet.mode = KeyboardMode::Map.into();
    packet.down = down;
    packet.set_chr(scan as _);
    parse_add_lock_modes_modifiers(
        &mut packet,
        lock_modes,
        super::is_numpad_rdev_key(&target),
        super::is_letter_rdev_key(&target) || super::is_letter_rdev_key_ex(&target),
    );

    // The matcher owns the physical press. Android cleanup maps the saved usb_hid.
    super::update_modifiers_state(&event);
    event.usb_hid = target_hid as _;
    let held = {
        let mut owners = TO_RELEASE.lock().unwrap();
        if down {
            owners.insert(source, event);
        } else if owners.remove(&source).is_none()
            || owners.values().any(|e| e.usb_hid == event.usb_hid)
        {
            return;
        }
        owners.values().fold(0u8, |mask, e| match e.usb_hid {
            0xe0..=0xe7 => mask | (1 << (e.usb_hid - 0xe0)),
            _ => mask,
        })
    };
    if !down || withheld_modifiers == 0 {
        send(&packet);
        return;
    }
    with_modifiers(
        held,
        withheld_modifiers as u8,
        swap,
        |usage, down| {
            if let Some(scan) = rdev::usb_hid_code_to_win_scancode(usage as _) {
                let mut edge = KeyEvent::new();
                edge.mode = KeyboardMode::Map.into();
                edge.down = down;
                edge.set_chr(scan as _);
                send(&edge);
            }
        },
        || send(&packet),
    );
}

// These edges go only to Windows; they must not change physical shortcut ownership.
fn with_modifiers(
    held: u8,
    withheld: u8,
    swap: bool,
    edge: impl Fn(u8, bool),
    target: impl FnOnce(),
) {
    let mut release = held & withheld;
    // Session::swap_modifier_key maps both Ctrl sides to left Win and vice versa.
    if swap {
        for pair in [0x11, 0x88] {
            if held & !release & pair != 0 {
                release &= !pair;
            }
        }
    }
    let (ctrl, win, mask_key) = if swap {
        (0x88, 0x11, 0xe3)
    } else {
        (0x11, 0x88, 0xe0)
    };
    let menu = 0x44 | win; // Alt (including AltGr), or a wire Win key
    let mask = release & menu != 0 && held & ctrl == 0;
    let edges = |bits: u8, down| {
        for bit in 0..8 {
            if bits & (1 << bit) != 0 {
                edge(0xe0 + bit, down);
            }
        }
    };
    if mask {
        edge(mask_key, true);
    }
    edges(release & !ctrl, false);
    if mask {
        edge(mask_key, false);
    }
    edges(release & ctrl, false);
    target();
    // Give left Alt/Win their post-mask before rearming AltGr: a left Ctrl
    // break after right Alt down can clear the layout's implicit Ctrl.
    const RIGHT_ALT: u8 = 0x40;
    edges(release & !ctrl & !RIGHT_ALT, true);
    if mask && release & (menu & !RIGHT_ALT) != 0 {
        edge(mask_key, true);
        edge(mask_key, false);
    }
    edges(release & RIGHT_ALT, true);
    edges(release & ctrl, true);
}

#[cfg(test)]
mod tests {
    use super::with_modifiers;
    #[test]
    fn menu_break_and_rearm_keep_real_ctrl() {
        for (held, withheld, swap, menu, ctrl, masked) in [
            (4, 4, false, 0xe2, 0xe0, true),        // Alt alone
            (8, 8, false, 0xe3, 0xe0, true),        // Win alone
            (1, 1, true, 0xe0, 0xe3, true),         // source Ctrl arrives as Win
            (5, 4, false, 0xe2, 0xe0, false),       // held left Ctrl
            (0x40, 0x40, false, 0xe6, 0xe0, true),  // AltGr owns implicit left Ctrl
            (0x50, 0x40, false, 0xe6, 0xe0, false), // AltGr with held right Ctrl
            (9, 1, true, 0xe0, 0xe3, false),        // source Meta is held wire Ctrl
        ] {
            let events = std::cell::RefCell::new(Vec::new());
            with_modifiers(
                held,
                withheld,
                swap,
                |key, down| {
                    events
                        .borrow_mut()
                        .push(if down { key as i32 } else { -(key as i32) })
                },
                || events.borrow_mut().push(0x4a),
            );
            let expected = if masked && menu == 0xe6 {
                vec![ctrl, -menu, -ctrl, 0x4a, menu]
            } else if masked {
                vec![ctrl, -menu, -ctrl, 0x4a, menu, ctrl, -ctrl]
            } else {
                vec![-menu, 0x4a, menu]
            };
            assert_eq!(*events.borrow(), expected);
        }
    }
}
