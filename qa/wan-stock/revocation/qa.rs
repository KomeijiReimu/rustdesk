#[cfg(test)]
mod revocation_qa {
    use super::*;
    use crate::ui_interface as ui;
    use hbb_common::tokio;
    use std::{env, fs, process};

    const FIRST: &str = "127.0.0.1:21116";
    const SECOND: &str = "127.0.0.1:21126";
    const PIN: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
    const OTHER_PIN: &str = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
    const PROFILE: &str = "WAN_REVOCATION_QA_PROFILE";
    const PHASE: &str = "WAN_REVOCATION_QA_PHASE";

    fn select(server: &str, key: &str) {
        Config::set_option(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER.into(), server.into());
        Config::set_option(keys::OPTION_KEY.into(), key.into());
        ui::refresh_options();
        assert_eq!(Config::get_rendezvous_server(), server);
        assert_eq!(ui::get_option(keys::OPTION_KEY), key);
    }

    fn disk() -> serde_json::Value {
        let text = fs::read_to_string(Config2::file()).unwrap();
        let saved: Config2 = hbb_common::toml::from_str(&text).unwrap();
        assert_eq!(saved.options[APPROVALS], Config::get_option(APPROVALS));
        serde_json::from_str(&saved.options[APPROVALS]).unwrap()
    }

    fn submit(name: &str, value: &str) -> ResultType<()> {
        #[cfg(windows)]
        return crate::flutter_ffi::main_set_option(name.into(), value.into());

        // Local Linux check only: exercise the host command, not Windows IPC.
        #[cfg(not(windows))]
        {
            Consent::selected(&Config::get_options()).apply(name, value)?;
            ui::refresh_options();
            Ok(())
        }
    }

    fn revoke(broken: &str) {
        select(SECOND, OTHER_PIN);
        submit(ENROLLED, SECOND).unwrap();
        submit("secure-signal-consent-enable-webrtc", "Y").unwrap();
        assert_eq!(transports(SECOND), WEBRTC);
        let survivor = disk();

        select(FIRST, PIN);
        submit(ENROLLED, &format!("stun-v1|{FIRST}")).unwrap();
        for (name, _) in METHODS {
            submit(&format!("secure-signal-consent-{name}"), "Y").unwrap();
            assert_eq!(ui::get_local_option(name.into()), "Y");
        }
        assert_eq!(transports(FIRST), WEBRTC | KCP4 | KCP6);
        assert!(public_stun_v1(FIRST, WEBRTC).unwrap());
        let both = disk();
        assert_eq!(both.as_object().unwrap().len(), 2);

        select(FIRST, broken);
        assert_eq!(ui::get_option(SCOPE), FIRST);
        assert_eq!(ui::get_option(ENROLLED), "Y");
        assert!(protected(FIRST));
        assert!(check_root(FIRST, broken).is_err());
        assert_eq!(transports(FIRST), 0);
        assert_eq!(
            submit(ENROLLED, FIRST).unwrap_err().to_string(),
            "Invalid server or key"
        );
        for (name, bit) in METHODS {
            assert_eq!(ui::get_local_option(name.into()), "N");
            assert!(public_stun_v1(FIRST, bit).is_err());
            assert_eq!(
                submit(&format!("secure-signal-consent-{name}"), "Y")
                    .unwrap_err()
                    .to_string(),
                "Authenticated server key mismatch"
            );
        }
        assert_eq!(disk(), both);
        submit(ENROLLED, "").unwrap();
        assert_eq!(ui::get_option(ENROLLED), "N");
        assert_eq!(ui::get_option(SCOPE), "");
        assert!(submit(ENROLLED, FIRST).is_err());
        assert_eq!(disk(), survivor);
    }

    fn restart(broken: &str) {
        // Read the persisted selection and approvals before the first write.
        assert_eq!(Config::get_rendezvous_server(), FIRST);
        assert_eq!(Config::get_option(keys::OPTION_KEY), broken);
        assert_eq!(ui::get_option(ENROLLED), "N");
        let saved = disk();
        assert_eq!(saved.as_object().unwrap().len(), 1);
        assert_eq!(saved[SECOND]["pin"], OTHER_PIN);
        select(FIRST, PIN);
        assert_eq!(ui::get_option(SCOPE), FIRST);
        assert_eq!(ui::get_option(ENROLLED), "N");
        assert!(!protected(FIRST));
        assert_eq!(transports(FIRST), 0);
        select(SECOND, OTHER_PIN);
        assert_eq!(ui::get_option(SCOPE), SECOND);
        assert_eq!(ui::get_option(ENROLLED), "Y");
        check_root(SECOND, OTHER_PIN).unwrap();
        assert_eq!(transports(SECOND), WEBRTC);
        assert_eq!(disk(), saved);
    }

    async fn scenario(case: &'static str, broken: &'static str) {
        let Some(profile) = env::var_os(PROFILE) else {
            // Never change APP_NAME or initialize Config in the shared libtest process.
            tokio::task::spawn_blocking(move || {
                let id = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                let test = format!("client::wan_route::consent::revocation_qa::{case}");
                for phase in ["revoke", "restart"] {
                    let result = process::Command::new(env::current_exe().unwrap())
                        .args(["--exact", &test, "--nocapture"])
                        .env(PROFILE, id.to_string())
                        .env(PHASE, phase)
                        .env_remove("RUSTDESK_APPNAME")
                        .output()
                        .unwrap();
                    let out = String::from_utf8_lossy(&result.stdout);
                    // An unmatched --exact filter also exits successfully.
                    assert!(
                        result.status.success() && out.contains(&format!("passed {case} {phase}")),
                        "{case} {phase}: {result:?}"
                    );
                }
            })
            .await
            .unwrap();
            return;
        };
        let id: u128 = profile.to_str().unwrap().parse().unwrap();
        let name = format!("wanrevocationqa{case}{id}");
        *config::APP_NAME.write().unwrap() = name.clone();
        let file = Config2::file();
        assert!(file.is_absolute() && file.ends_with(format!("{name}2.toml")));
        #[cfg(windows)]
        {
            assert!(crate::platform::windows::get_license_from_exe_name().is_err());
            assert!(config::EXE_RENDEZVOUS_SERVER.read().unwrap().is_empty());
            assert!(file.ends_with(format!(r"{name}\config\{name}2.toml")));
        }
        let phase = env::var(PHASE).unwrap();
        match phase.as_str() {
            "revoke" => {
                assert!(!file.parent().unwrap().try_exists().unwrap());
                #[cfg(windows)]
                let listener = {
                    crate::common::set_server_running(true);
                    let incoming = crate::ipc::new_listener("").await.unwrap();
                    tokio::spawn(crate::ipc::start_with_listener("", incoming))
                };
                tokio::task::spawn_blocking(move || revoke(broken))
                    .await
                    .unwrap();
                #[cfg(windows)]
                listener.abort();
            }
            "restart" => {
                assert!(file.is_file());
                restart(broken);
                fs::remove_file(&file).unwrap();
                fs::remove_dir(file.parent().unwrap()).unwrap();
                #[cfg(windows)]
                fs::remove_dir(file.parent().unwrap().parent().unwrap()).unwrap();
            }
            _ => panic!("unexpected QA phase"),
        }
        println!("passed {case} {phase}");
    }

    #[tokio::test]
    async fn missing_key() {
        scenario("missing_key", "").await;
    }

    #[tokio::test]
    async fn invalid_key() {
        scenario("invalid_key", "!not-a-public-key!").await;
    }
}
