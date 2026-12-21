use std::io;

#[derive(Debug)]
pub(super) struct Failure {
    pub stage: &'static str,
    pub reason: &'static str,
    pub code: Option<i32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_full_retains_local_code_but_only_shares_category() {
        #[cfg(windows)]
        let code = 112;
        #[cfg(target_os = "linux")]
        let code = hbb_common::libc::ENOSPC;
        let error = Failure::io("sync", io::Error::from_raw_os_error(code));
        assert_eq!(error.code, Some(code));
        let end = error.end("save_error");
        assert_eq!(end, "save_error:sync:no_space");
        let (_, remote) = Failure::from_end(&end, false).unwrap();
        assert_eq!(remote.code, None);
        assert_eq!(remote.reason, "no_space");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn descriptor_exhaustion_after_preflight_is_also_a_resource_failure() {
        for code in [hbb_common::libc::EMFILE, hbb_common::libc::ENFILE] {
            let error = Failure::io("create", io::Error::from_raw_os_error(code));
            let end = error.end("save_error");
            assert_eq!(end, "save_error:create:resource");
            assert_eq!(Failure::from_end(&end, false).unwrap().1.reason, "resource");
            assert!(Failure::from_end(&end, true).is_none());
        }
    }
}

impl Failure {
    pub fn new(stage: &'static str, reason: &'static str) -> Self {
        Self { stage, reason, code: None }
    }

    pub fn io(stage: &'static str, error: io::Error) -> Self {
        let code = error.raw_os_error();
        let reason = match code {
            #[cfg(windows)]
            Some(32 | 33 | 170) => "busy",
            #[cfg(windows)]
            Some(39 | 112 | 1295 | 1816) => "no_space",
            #[cfg(windows)]
            Some(19) => "permission",
            #[cfg(windows)]
            Some(123 | 206 | 267) => "unsupported",
            #[cfg(target_os = "linux")]
            Some(hbb_common::libc::ENOSPC | hbb_common::libc::EDQUOT) => "no_space",
            #[cfg(target_os = "linux")]
            Some(hbb_common::libc::EMFILE | hbb_common::libc::ENFILE) => "resource",
            #[cfg(target_os = "linux")]
            Some(hbb_common::libc::EBUSY | hbb_common::libc::ETXTBSY) => "busy",
            #[cfg(target_os = "linux")]
            Some(hbb_common::libc::EROFS) => "permission",
            #[cfg(target_os = "linux")]
            Some(hbb_common::libc::ENOTDIR | hbb_common::libc::ENAMETOOLONG | hbb_common::libc::ELOOP) => "unsupported",
            _ => match error.kind() {
                io::ErrorKind::PermissionDenied => "permission",
                io::ErrorKind::AlreadyExists | io::ErrorKind::WouldBlock => "busy",
                io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported => "unsupported",
                _ => "io",
            },
        };
        Self { stage, reason, code }
    }

    // Never echo OS text, paths, or arbitrary peer-supplied strings into an event.
    pub fn end(&self, state: &str) -> String {
        format!("{state}:{}:{}", self.stage, self.reason)
    }

    pub fn from_end(end: &str, sender: bool) -> Option<(&'static str, Self)> {
        let mut fields = end.split(':');
        let state = if sender { "source_error" } else { "save_error" };
        if fields.next()? != state {
            return None;
        }
        let stage = match (sender, fields.next()?) {
            (true, "read") => "read",
            (false, "target") => "target",
            (false, "create") => "create",
            (false, "write") => "write",
            (false, "sync") => "sync",
            (false, "verify") => "verify",
            _ => return None,
        };
        let reason = match fields.next()? {
            "busy" => "busy",
            "permission" => "permission",
            "no_space" => "no_space",
            "resource" => "resource",
            "unsupported" => "unsupported",
            "invalid" => "invalid",
            "io" => "io",
            _ => return None,
        };
        fields.next().is_none().then(|| (state, Self::new(stage, reason)))
    }
}
