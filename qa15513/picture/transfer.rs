// GitHub-hosted component test. The rendering process only owns off-screen
// test windows. The service registry and monitor geometry are not exercised.
use std::{env, fs, path::PathBuf, process::Command, sync::atomic::AtomicBool, time::{Duration, Instant}};
use winapi::{shared::{minwindef::{FALSE, LPARAM}, windef::HWND}, um::winuser::*};

mod privacy_mode {
    use std::sync::OnceLock;
    pub static RENDERER: OnceLock<(u32, usize)> = OnceLock::new();

    fn image_broker_pid(conn: i32) -> Option<u32> {
        if conn != 42 { return None; }
        RENDERER.get().map(|v| v.0)
    }
    pub mod screen_image { include!("qa-validate.rs"); }
    pub mod dispatcher {
        use super::super::*;
        use std::sync::atomic::Ordering;
        const PRIVACY_WINDOW_WAIT_MILLIS: u128 = 1000;
        const INVALID_PRIVACY_MODE_CONN_ID: i32 = 0;
        include!("qa-message.rs");

        // Substitute only desktop-wide discovery: use the exact test child HWND
        // and enforce the product visibility, opacity and paint receipt checks.
        fn wait_find_privacy_hwnds(pid: u32, _: u128, owner: Option<i32>) -> Result<Vec<HWND>, ()> {
            let &(child, hwnd) = super::RENDERER.get().unwrap();
            assert_eq!(pid, child);
            let target = hwnd as HWND;
            let mut actual = 0;
            let mut name = [0u16; 80];
            unsafe {
                assert_ne!(GetWindowThreadProcessId(target, &mut actual), 0);
                assert_eq!(actual, child);
                let len = GetClassNameW(target, name.as_mut_ptr(), name.len() as _);
                assert!(len > 0);
                assert_eq!(String::from_utf16(&name[..len as usize]).unwrap(), "Qa15513PictureRenderer");
            }
            let visible = filter_visible_hwnds(&[target], owner.unwrap());
            if visible.is_empty() { Err(()) } else { Ok(visible) }
        }
        fn check_screen_coverage(pid: u32, owner: i32) -> Result<(), ()> {
            wait_find_privacy_hwnds(pid, 0, Some(owner)).map(drop)
        }
        pub fn late_packet(pid: u32, red: &[u8]) {
            // Simulate a message already dispatched before a hand-off. Target
            // the current test child only; the real renderer must reject it.
            let target = wait_find_privacy_hwnds(pid, 0, Some(42)).unwrap()[0];
            assert!(wait_find_privacy_hwnds(pid, 0, Some(41)).is_err());
            let mut bytes = 41i32.to_le_bytes().to_vec();
            bytes.extend_from_slice(red);
            let data = COPYDATASTRUCT { dwData: 0x52535033, cbData: bytes.len() as _, lpData: bytes.as_mut_ptr() as _ };
            let mut result = 99;
            unsafe {
                assert_ne!(SendMessageTimeoutW(target, WM_COPYDATA, 0, &data as *const _ as LPARAM,
                    SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT, 1000, &mut result), 0);
            }
            assert_eq!(result, 0);
        }
    }
}

mod cm {
    use hbb_common::{bytes::Bytes, directories_next::BaseDirs, log,
        tokio::{self, sync::{oneshot, Semaphore}, time::Instant}};
    use std::{fs, io::{self, Read}, os::windows::fs::{MetadataExt, OpenOptionsExt}, time::Duration};
    use winapi::um::winbase::FILE_FLAG_OPEN_REPARSE_POINT;
    enum Data { PrivacyLocalPictureReply { token: u64, image: Bytes } }
    include!("qa-picture-read.rs");
    pub async fn read(token: u64) -> Bytes {
        let mut reads = PictureReads::default();
        reads.local = Some(Request::new(42, token, Request::start_reader()));
        let kind = reads.ready().await;
        let (Data::PrivacyLocalPictureReply { token: reply, image }, data) = reads.reply(kind, 42, true).unwrap();
        assert_eq!(token, reply);
        assert!(image.is_empty() && reads.local.is_none());
        data
    }
}

#[tokio::test]
async fn qa15513_user_picture_to_remote_window() {
    use privacy_mode::dispatcher::{send_local_picture, send_screen_image, late_packet};
    assert_eq!(env::var("GITHUB_ACTIONS").unwrap(), "true");
    assert_eq!(env::var("RUNNER_ENVIRONMENT").unwrap(), "github-hosted");
    assert_eq!(env::var("ImageOS").unwrap(), "win22");
    let root = PathBuf::from(env::var_os("RUNNER_TEMP").unwrap());
    let case = root.join("qa-picture");
    fs::create_dir(&case).unwrap();
    let renderer_data = case.join("empty-profile");
    fs::create_dir(&renderer_data).unwrap();
    let profile = hbb_common::directories_next::BaseDirs::new().unwrap();
    assert_eq!(profile.data_local_dir(), PathBuf::from(env::var_os("LOCALAPPDATA").unwrap()));
    let folder = profile.data_local_dir().join("RustDesk");
    fs::create_dir(&folder).expect("this test requires a fresh CI profile");
    let picture = folder.join("privacy-screen.bin");
    assert!(cm::read(1).await.is_empty());
    fs::write(&picture, b"invalid").unwrap();
    assert_eq!(&cm::read(2).await[..], &[255]);
    let mut child = Command::new(root.join("test-renderer.exe")).arg(&case)
        .env("LOCALAPPDATA", &renderer_data).spawn().unwrap();
    let start = Instant::now();
    let hwnd = loop {
        if let Ok(s) = fs::read_to_string(case.join("ready.txt")) {
            if let Ok(hwnd) = s.trim().parse::<usize>() { break hwnd; }
        }
        assert!(child.try_wait().unwrap().is_none() && start.elapsed() < Duration::from_secs(15));
        std::thread::sleep(Duration::from_millis(40));
    };
    let pid = child.id();
    privacy_mode::RENDERER.set((pid, hwnd)).unwrap();
    let red = fs::read(case.join("red.bin")).unwrap();
    let green = fs::read(case.join("green.bin")).unwrap();
    let yellow = fs::read(case.join("yellow.bin")).unwrap();
    let cancelled = AtomicBool::new(false);
    fs::write(&picture, &red).unwrap();
    let first = cm::read(3).await;
    assert_eq!(&first[..], red.as_slice());
    assert_eq!(send_local_picture(42, pid, &first, &AtomicBool::new(true)), Err("Privacy screen image cancelled"));
    send_local_picture(42, pid, &first, &cancelled).unwrap();
    send_screen_image(42, &green, &cancelled).unwrap();
    fs::write(&picture, &yellow).unwrap();
    let replacement = cm::read(4).await;
    assert_eq!(&replacement[..], yellow.as_slice());
    send_local_picture(42, pid, &replacement, &cancelled).unwrap();
    send_screen_image(42, &[255], &cancelled).unwrap();
    late_packet(pid, &red);
    fs::remove_file(&picture).unwrap();
    send_local_picture(42, pid, &cm::read(5).await, &cancelled).unwrap();
    assert!(child.wait().unwrap().success());
    fs::remove_dir(&folder).unwrap();
    println!("Verified CM file reader, cancellation, Windows cross-process delivery and two off-screen pixel surfaces");
}
