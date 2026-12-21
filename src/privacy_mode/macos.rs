use super::{PrivacyMode, PrivacyModeState, INVALID_PRIVACY_MODE_CONN_ID, OCCUPIED};
use hbb_common::{anyhow::anyhow, ResultType};

extern "C" {
    fn MacSetPrivacyMode(on: bool) -> bool;
    fn MacPrivacyModeCoverage(displays: *mut bool, input: *mut bool);
}

/// Read both protections under the same native lock without attempting to repair them.
pub(crate) fn coverage() -> (bool, bool) {
    let (mut displays, mut input) = (false, false);
    unsafe { MacPrivacyModeCoverage(&mut displays, &mut input) };
    (displays, input)
}

pub const PRIVACY_MODE_IMPL: &str = "privacy_mode_impl_macos";

pub struct PrivacyModeImpl {
    impl_key: String,
    conn_id: i32,
}

impl PrivacyModeImpl {
    pub fn new(impl_key: &str) -> Self {
        Self {
            impl_key: impl_key.to_owned(),
            conn_id: 0,
        }
    }
}

impl PrivacyMode for PrivacyModeImpl {
    fn is_async_privacy_mode(&self) -> bool {
        false
    }

    fn init(&self) -> ResultType<()> {
        Ok(())
    }

    fn clear(&mut self) {
        if !unsafe { MacSetPrivacyMode(false) } {
            hbb_common::throttled_log!(
                std::time::Duration::from_secs(1),
                error,
                "Failed to fully restore macOS privacy mode settings"
            );
        }
        self.conn_id = 0;
    }

    // The shared activation path short-circuits on Ok(true). Native shutdown
    // can precede the worker clearing ownership after a display or tap failure.
    fn check_on_conn_id(&self, conn_id: i32) -> ResultType<bool> {
        if conn_id == INVALID_PRIVACY_MODE_CONN_ID {
            return Err(anyhow!("Invalid privacy mode connection"));
        }
        if self.conn_id == INVALID_PRIVACY_MODE_CONN_ID {
            return Ok(false);
        }
        if self.conn_id != conn_id {
            return Err(anyhow!(OCCUPIED));
        }
        if coverage() != (true, true) {
            return Err(anyhow!("Failed to turn on privacy mode"));
        }
        Ok(true)
    }

    fn turn_on_privacy(&mut self, conn_id: i32) -> ResultType<bool> {
        if self.check_on_conn_id(conn_id)? {
            return Ok(true);
        }
        let success = unsafe { MacSetPrivacyMode(true) };
        if !success {
            return Err(anyhow!("Failed to turn on privacy mode"));
        }
        self.conn_id = conn_id;
        Ok(true)
    }

    fn turn_off_privacy(&mut self, conn_id: i32, _state: Option<PrivacyModeState>) -> ResultType<bool> {
        // Note: The `_state` parameter is intentionally ignored on macOS.
        // On Windows, it's used to notify the connection manager about privacy mode state changes
        // (see win_topmost_window.rs). macOS currently has a simpler single-mode implementation
        // without the need for such cross-component state synchronization.
        self.check_off_conn_id(conn_id)?;
        let success = unsafe { MacSetPrivacyMode(false) };
        // Native teardown relinquishes the tap even when gamma restoration fails.
        self.conn_id = INVALID_PRIVACY_MODE_CONN_ID;
        if !success {
            return Err(anyhow!("Failed to turn off privacy mode"));
        }
        // The native display monitor already repairs wake/reconfiguration.
        // Never recreate a tap disabled locally or by the OS from a stale check.
        Ok(false)
    }

    fn pre_conn_id(&self) -> i32 {
        self.conn_id
    }

    fn transfer_owner(&mut self, conn_id: i32) {
        self.conn_id = conn_id;
    }

    fn get_impl_key(&self) -> &str {
        &self.impl_key
    }
}

impl Drop for PrivacyModeImpl {
    fn drop(&mut self) {
        // Use the same cleanup logic as other code paths to keep conn_id consistent
        // and ensure all cleanup is centralized in one place.
        self.clear();
    }
}

/// Most closes lock before the connection loop turns privacy mode off, and a lock shortcut
/// injected while the tap and the blackout are torn down can be lost (#15875).
pub fn turn_off_before_lock(conn_id: i32) {
    if super::get_privacy_mode_conn_id() == Some(conn_id) {
        if let Some(Err(e)) = super::turn_off_privacy(conn_id, None) {
            hbb_common::log::error!("Failed to turn off privacy mode before locking: {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_owner_cannot_report_success_after_native_shutdown() {
        let mut mode = PrivacyModeImpl::new(PRIVACY_MODE_IMPL);
        mode.transfer_owner(42);
        assert!(mode.turn_on_privacy(42).is_err());
    }
}
