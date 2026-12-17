use std::{
    collections::HashMap,
    sync::{Arc, RwLock, Weak},
};

type Displays = RwLock<HashMap<usize, RgbaData>>;

#[derive(Default)]
pub struct RgbaData {
    pub data: Vec<u8>,
    pub valid: bool,
    pub round: u32,
    width: usize,
    height: usize,
    lease: usize,
}

impl RgbaData {
    pub fn publish(&mut self, data: &mut Vec<u8>, width: usize, height: usize, round: u32) -> bool {
        if self.valid || data.is_empty() {
            return false;
        }
        std::mem::swap(&mut self.data, data);
        self.valid = true;
        self.round = round;
        self.width = width;
        self.height = height;
        self.lease = 0;
        true
    }
}

// Only this prefix of the lease is visible to Dart.
#[repr(C)]
pub struct RgbaFrame {
    len: usize,
    data: *const u8,
    width: usize,
    height: usize,
}

#[repr(C)]
struct Lease {
    frame: RgbaFrame,
    pixels: Vec<u8>,
    displays: Weak<Displays>,
    display: usize,
}

pub fn acquire(displays: &Arc<Displays>, display: usize, round: u32) -> *mut RgbaFrame {
    let mut slots = displays.write().unwrap();
    let Some(slot) = slots.get_mut(&display) else {
        return std::ptr::null_mut();
    };
    if !slot.valid || slot.round != round || slot.lease != 0 {
        return std::ptr::null_mut();
    }
    // Keep valid set for backpressure, but a display reset can now safely
    // accept a new buffer even while Flutter is still decoding this one.
    let pixels = std::mem::take(&mut slot.data);
    let lease = Box::into_raw(Box::new(Lease {
        frame: RgbaFrame {
            len: pixels.len(),
            data: pixels.as_ptr(),
            width: slot.width,
            height: slot.height,
        },
        pixels,
        displays: Arc::downgrade(displays),
        display,
    }));
    slot.lease = lease as usize;
    lease.cast()
}

/// # Safety
/// Pass a non-null frame returned by `acquire` exactly once, after the last read.
#[no_mangle]
pub unsafe extern "C" fn session_release_rgba(frame: *mut RgbaFrame) {
    let lease = unsafe { Box::from_raw(frame.cast::<Lease>()) };
    if let Some(displays) = lease.displays.upgrade() {
        if let Some(slot) = displays.write().unwrap().get_mut(&lease.display) {
            // A switch can replace the frame without changing its round.
            if slot.lease == frame as usize {
                slot.data = lease.pixels;
                slot.valid = false;
                slot.lease = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_acquisition_holds_back_decoder_then_recycles_pixels() {
        let displays = Arc::new(Displays::default());
        let mut pixels = vec![1; 8];
        let original = pixels.as_ptr();
        let publish = |data: &mut Vec<u8>| {
            displays
                .write()
                .unwrap()
                .entry(0)
                .or_default()
                .publish(data, 2, 1, 3)
        };
        assert!(publish(&mut pixels));
        assert!(acquire(&displays, 0, 2).is_null());
        let frame = acquire(&displays, 0, 3);
        assert!(!frame.is_null());
        assert!(acquire(&displays, 0, 3).is_null());
        let mut next = vec![2; 8];
        assert!(!publish(&mut next));
        unsafe {
            assert_eq!((*frame).data, original);
            assert_eq!(((*frame).width, (*frame).height, (*frame).len), (2, 1, 8));
            session_release_rgba(frame);
        }
        assert!(publish(&mut next));
        assert_eq!(next.as_ptr(), original);
    }

    #[test]
    fn switch_and_close_do_not_revoke_frames_or_acknowledge_newer_lease() {
        let displays = Arc::new(Displays::default());
        let switch = |width: usize| {
            let mut slots = displays.write().unwrap();
            let slot = slots.entry(0).or_default();
            slot.valid = false;
            assert!(slot.publish(&mut vec![width as u8; width * 4], width, 1, 0));
        };
        switch(2);
        let old = acquire(&displays, 0, 0);
        switch(1);
        let new = acquire(&displays, 0, 0);
        assert!(!old.is_null() && !new.is_null());
        unsafe {
            assert_eq!(std::slice::from_raw_parts((*old).data, (*old).len), &[2; 8]);
            session_release_rgba(old);
        }
        let mut slots = displays.write().unwrap();
        assert!(!slots.get_mut(&0).unwrap().publish(&mut vec![3; 4], 1, 1, 0));
        slots.clear();
        drop(slots);
        drop(displays);
        unsafe {
            assert_eq!(std::slice::from_raw_parts((*new).data, (*new).len), &[1; 4]);
            session_release_rgba(new);
        }
    }
}
