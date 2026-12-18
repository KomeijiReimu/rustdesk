use super::*;

thread_local! {
    static KEY_OWNER: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}

pub(in crate::server) fn handle_owned_key(evt: &KeyEvent, conn: i32) {
    let inject = move |evt: &KeyEvent| {
        KEY_OWNER.with(|owner| {
            owner.set(Some(conn));
            handle_key_(evt);
            owner.set(None);
        });
    };
    #[cfg(target_os = "linux")]
    inject(evt);
    #[cfg(target_os = "macos")]
    {
        let evt = evt.clone();
        QUEUE.exec_async(move || inject(&evt));
        key_sleep();
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum InputId {
    Button(i32),
    Modifier(Key),
}

#[derive(Clone, Copy)]
pub(super) enum Release {
    Button(MouseButton),
    Key(KeysDown),
    #[cfg(target_os = "linux")]
    Wayland(u16),
}

#[derive(Default)]
struct Held {
    inputs: HashMap<InputId, (Vec<i32>, Release)>,
}

impl Held {
    fn down(&mut self, id: InputId, conn: i32, release: Release) {
        let (owners, last) = self.inputs.entry(id).or_insert_with(|| (Vec::new(), release));
        if !owners.contains(&conn) {
            owners.push(conn);
        }
        *last = release;
    }

    fn drain(&mut self, conn: i32, mut release: impl FnMut(Release)) {
        self.inputs.retain(|_, (owners, last)| {
            owners.retain(|owner| *owner != conn);
            if owners.is_empty() {
                release(*last);
                return false;
            }
            true
        });
    }
}

lazy_static::lazy_static! {
    static ref HELD: Mutex<Held> = Default::default();
}

pub(super) fn mouse(en: &mut Enigo, conn: i32, buttons: i32, down: bool) {
    let Some(button) = mouse_button(buttons) else {
        return;
    };
    let id = InputId::Button(buttons);
    if down {
        match en.mouse_down(button) {
            Ok(()) => HELD.lock().unwrap().down(id, conn, Release::Button(button)),
            Err(err) => hbb_common::throttled_log!(
                Duration::from_secs(5),
                error,
                "Could not press mouse button: {err:?}"
            ),
        }
    } else {
        en.mouse_up(button);
        HELD.lock().unwrap().inputs.remove(&id);
    }
}

// Legacy, Map and Translate may all drive the same physical modifier.
pub(super) fn raw_modifier(code: u32) -> Option<Key> {
    Some(match crate::keyboard::keycode_to_rdev_key(code) {
        RdevKey::Alt => Key::Alt,
        RdevKey::AltGr => Key::RightAlt,
        RdevKey::ControlLeft => Key::Control,
        RdevKey::ControlRight => Key::RightControl,
        RdevKey::ShiftLeft => Key::Shift,
        RdevKey::ShiftRight => Key::RightShift,
        RdevKey::MetaLeft => Key::Meta,
        RdevKey::MetaRight => Key::RWin,
        _ => return None,
    })
}

pub(super) fn modifier(key: Key, release: Release, down: bool, inject: impl FnOnce() -> bool) {
    #[cfg(target_os = "macos")]
    let key = if key == Key::Option { Key::Alt } else { key };
    let id = InputId::Modifier(key);
    let mut held = HELD.lock().unwrap();
    if !inject() {
        hbb_common::throttled_log!(
            Duration::from_secs(5),
            error,
            "Could not inject modifier {key:?} (down={down})"
        );
        return;
    }
    // If a different mode takes over this key, retire the old watchdog entry.
    if let Some((owners, Release::Key(previous))) = held.inputs.get_mut(&id) {
        if KEYS_DOWN.lock().unwrap().remove(previous).is_none() {
            owners.clear();
        }
    }
    if let Release::Key(record) = release {
        record_pressed_key(record, down);
    }
    if let Some(conn) = KEY_OWNER.with(|owner| owner.get()).filter(|_| down) {
        held.down(id, conn, release);
    } else {
        held.inputs.remove(&id);
    }
}

pub(super) fn enigo_modifier(en: &mut Enigo, key: Key, release: Release, down: bool) {
    let injected = match release {
        #[cfg(target_os = "linux")]
        Release::Wayland(raw) => Key::Raw(raw),
        _ => key,
    };
    modifier(key, release, down, || {
        if down {
            en.key_down(injected).is_ok()
        } else {
            en.key_up(injected);
            true
        }
    });
}

pub(in crate::server) fn release_owned_input(conn: i32) {
    let release = move || {
        if HELD.lock().unwrap().inputs.is_empty() {
            return;
        }
        let mut en = ENIGO.lock().unwrap();
        HELD.lock().unwrap().drain(conn, |input| match input {
            Release::Button(button) => en.mouse_up(button),
            #[cfg(target_os = "linux")]
            Release::Wayland(code) => en.key_up(Key::Raw(code)),
            Release::Key(record) => {
                if KEYS_DOWN.lock().unwrap().remove(&record).is_none() {
                    return; // The timeout watchdog already released it.
                }
                match record {
                    KeysDown::RdevKey(raw) => {
                        simulate_(&EventType::KeyRelease(RdevKey::RawKey(raw)));
                    }
                    KeysDown::EnigoKey(key) => {
                        if let Some(key) = record_key_to_key(key) {
                            en.key_up(key);
                        }
                    }
                }
            }
        });
    };
    // The worker must not acknowledge drain before earlier main-queue events run.
    #[cfg(target_os = "macos")]
    QUEUE.exec_sync(release);
    #[cfg(target_os = "linux")]
    release();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draining_releases_only_the_departing_controllers_inputs_once() {
        let mut held = Held::default();
        let left = InputId::Button(MOUSE_BUTTON_LEFT);
        let ctrl = InputId::Modifier(Key::Control);
        for _ in 0..2 {
            held.down(left, 1, Release::Button(MouseButton::Left));
        }
        let record = KeysDown::EnigoKey(ControlKey::Control.value() as u64);
        held.down(ctrl, 2, Release::Key(record));
        let mut buttons = Vec::new();
        held.drain(1, |input| match input {
            Release::Button(button) => buttons.push(button),
            _ => panic!("released another controller's modifier"),
        });
        assert_eq!(buttons, [MouseButton::Left]);
        held.drain(1, |_| panic!("released twice on worker exit"));
        let mut keys = Vec::new();
        held.drain(2, |input| {
            if let Release::Key(key) = input {
                keys.push(key);
            }
        });
        assert!(keys == [record]);
    }

    #[test]
    fn a_shared_button_is_released_only_by_the_last_controller() {
        let mut held = Held::default();
        for conn in [1, 2] {
            held.down(
                InputId::Button(MOUSE_BUTTON_RIGHT),
                conn,
                Release::Button(MouseButton::Right),
            );
        }
        held.drain(2, |_| panic!("first controller is still dragging"));
        let mut released = 0;
        held.drain(1, |_| released += 1);
        assert_eq!(released, 1);
    }
}
