use base::config::keys;
use hbb_common::{
    anyhow::{ensure, Context},
    config::{self, Config, Config2, RENDEZVOUS_PORT},
    secure_signal::{KCP4, KCP6, WEBRTC},
    serde_derive::{Deserialize, Serialize},
    serde_json,
    sha2::{Digest, Sha256},
    socket_client::{check_port, split_host_port},
    ResultType,
};
use std::collections::{btree_map::Entry, BTreeMap, HashMap};

pub(crate) const APPROVALS: &str = "secure-signal-approvals";
pub(crate) const SCOPE: &str = "secure-signal-scope";
pub(crate) const CONTEXT: &str = "secure-signal-context";
pub(crate) const ENROLLED: &str = "secure-signal-enrolled";
pub(crate) const PUBLIC_STUN: &str = "secure-signal-public-stun";
pub(crate) const KEY_MISMATCH: &str = "secure-signal-key-mismatch";
const METHODS: [(&str, u32); 3] = [
    (keys::OPTION_ENABLE_WEBRTC, WEBRTC),
    (keys::OPTION_ENABLE_UDP_PUNCH, KCP4),
    (keys::OPTION_ENABLE_IPV6_PUNCH, KCP6),
];

fn endpoint(value: &str) -> Option<String> {
    let value = value.trim();
    if let Ok(ip) = value.parse::<std::net::Ipv6Addr>() {
        return Some(format!("[{ip}]:{RENDEZVOUS_PORT}"));
    }
    if let Ok(addr) = value.parse::<std::net::SocketAddr>() {
        return (addr.port() != 0).then(|| addr.to_string());
    }
    let (host, port) = split_host_port(check_port(value, RENDEZVOUS_PORT))?;
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || port > 65535
        || crate::is_public(&host)
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return None;
    }
    Some(format!("{host}:{port}"))
}

fn custom_key(key: &str) -> bool {
    crate::get_rs_pk(key).is_some_and(|pk| Some(pk) != crate::get_rs_pk(config::RS_PUB_KEY))
}

#[derive(Serialize, Deserialize)]
struct Approval {
    pin: String,
    methods: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    public_stun_v1: bool,
}

fn fixed_off(name: &str) -> bool {
    [
        &*config::OVERWRITE_LOCAL_SETTINGS,
        &*config::OVERWRITE_SETTINGS,
        &*config::OVERWRITE_DISPLAY_SETTINGS,
    ]
    .iter()
    .any(|settings| settings.read().unwrap().get(name).is_some_and(|v| v == "N"))
}

impl Approval {
    fn enabled(&self, key: &str) -> u32 {
        if key.is_empty() || self.pin != key {
            return 0;
        }
        let mut enabled = 0;
        for (option, bit) in METHODS {
            if !fixed_off(option) {
                enabled |= self.methods & bit;
            }
        }
        enabled
    }

    fn public_stun(&self) -> bool {
        self.public_stun_v1 && !fixed_off(PUBLIC_STUN)
    }
}

fn approvals(raw: &str) -> ResultType<BTreeMap<String, Approval>> {
    if raw.is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_str(raw).context("Invalid authenticated server approvals")
}

// Enrollment, unlike permission to connect, survives a key change. Never fall
// back to unauthenticated signaling if the stored approvals cannot be read.
pub(crate) fn protected(server: &str) -> bool {
    endpoint(server).is_some_and(|scope| {
        approvals(&Config::get_option(APPROVALS)).map_or(true, |m| m.contains_key(&scope))
    })
}

// Scoped methods start off even before the first pin. Never inherit a legacy
// UDP or WebRTC preference for that server.
pub(crate) fn block_legacy(server: &str) -> bool {
    endpoint(server)
        .is_some_and(|scope| Consent::selected(&Config::get_options()).blocks_legacy(&scope))
}

pub(crate) fn check_root(server: &str, key: &str) -> ResultType<()> {
    let Some(scope) = endpoint(server) else {
        return Ok(());
    };
    if let Some(approval) = approvals(&Config::get_option(APPROVALS))?.get(&scope) {
        ensure!(
            custom_key(key) && approval.pin == key,
            "Authenticated server key mismatch"
        );
    }
    Ok(())
}

fn transport_permissions(server: &str) -> (u32, bool) {
    let Some(scope) = endpoint(server) else {
        return (0, false);
    };
    let selected = Consent::selected(&Config::get_options());
    if selected.scope != scope
        || endpoint(&Config::get_rendezvous_server()).as_ref() != Some(&scope)
        || Config::is_proxy()
        || config::use_ws()
        || crate::is_udp_disabled()
        || Config::get_option("force-always-relay") == "Y"
    {
        return (0, false);
    }
    let Ok(map) = approvals(&selected.prior) else {
        return (0, false);
    };
    map.get(&scope)
        .map_or((0, false), |a| (a.enabled(&selected.key), a.public_stun()))
}

pub(crate) fn transports(server: &str) -> u32 {
    transport_permissions(server).0
}

pub(crate) fn public_stun_v1(server: &str, family: u32) -> ResultType<bool> {
    let (enabled, opted_in) = transport_permissions(server);
    ensure!(
        matches!(family, KCP4 | KCP6 | WEBRTC) && enabled & family != 0,
        "Direct transport not authorized"
    );
    Ok(opted_in && matches!(family, KCP4 | WEBRTC))
}

pub(crate) fn allowed(server: &str) -> bool {
    transports(server) & WEBRTC != 0
}

pub(crate) fn is_method(key: &str) -> bool {
    METHODS.iter().any(|&(option, _)| option == key)
}

// Only a confirmed command can replace the stored approvals, never a snapshot
// from a settings page, client cache, or another configuration profile.
pub(crate) fn preserve_approvals(options: &mut HashMap<String, String>, current: &str) {
    options.retain(|k, _| !k.starts_with("secure-signal-"));
    if !current.is_empty() {
        options.insert(APPROVALS.into(), current.into());
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
pub(crate) struct Consent {
    scope: String,
    key: String,
    pub(crate) prior: String,
}

impl Consent {
    pub(crate) fn selected(options: &HashMap<String, String>) -> Self {
        let custom = options
            .get(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER)
            .cloned()
            .unwrap_or_default();
        let mut key = options.get(keys::OPTION_KEY).cloned().unwrap_or_default();
        #[cfg(windows)]
        if let Ok(license) = crate::platform::windows::get_license_from_exe_name() {
            if !license.key.is_empty() {
                key = license.key;
            }
        }
        if !custom_key(&key) {
            key.clear();
        }
        Self {
            scope: endpoint(&crate::get_custom_rendezvous_server(custom)).unwrap_or_default(),
            key,
            prior: options.get(APPROVALS).cloned().unwrap_or_default(),
        }
    }

    fn blocks_legacy(&self, scope: &str) -> bool {
        (!self.key.is_empty() && self.scope == scope)
            || approvals(&self.prior).map_or(true, |map| map.contains_key(scope))
    }

    fn context_token(&self) -> String {
        let mut digest = Sha256::new();
        for field in [&self.scope, &self.key, &self.prior] {
            digest.update((field.len() as u64).to_be_bytes());
            digest.update(field.as_bytes());
        }
        format!("{:x}", digest.finalize())
    }

    #[cfg(any(feature = "flutter", target_os = "android", target_os = "ios", test))]
    pub(crate) fn command_value<'a>(&self, name: &str, command: &'a str) -> ResultType<&'a str> {
        let (token, value) = command.split_once('|').context("Missing consent context")?;
        ensure!(
            token == self.context_token(),
            "Server settings changed; refresh and try again"
        );
        let valid = match (name, value) {
            (ENROLLED, "") | (PUBLIC_STUN, "Y" | "N") => true,
            (_, "Y" | "N") => name
                .strip_prefix("secure-signal-consent-")
                .is_some_and(is_method),
            _ => false,
        };
        ensure!(valid, "Invalid consent command");
        Ok(value)
    }

    pub(crate) fn option(&self, name: &str) -> Option<String> {
        let map = approvals(&self.prior);
        let approval = map.as_ref().ok().and_then(|m| m.get(&self.scope));
        let enrolled = !self.scope.is_empty() && (map.is_err() || approval.is_some());
        if matches!(name, SCOPE | CONTEXT) {
            if self.scope.is_empty() || (self.key.is_empty() && !enrolled) {
                return Some(String::new());
            }
            return Some(if name == CONTEXT {
                format!("{}|{}", self.context_token(), self.scope)
            } else {
                self.scope.clone()
            });
        }
        let matching = approval.filter(|a| !self.key.is_empty() && a.pin == self.key);
        let enabled = match name {
            ENROLLED => enrolled,
            KEY_MISMATCH => enrolled && matching.is_none(),
            PUBLIC_STUN => matching.is_some_and(Approval::public_stun),
            _ => {
                if !enrolled && (self.scope.is_empty() || self.key.is_empty()) {
                    return None;
                }
                let (_, bit) = METHODS.iter().find(|&&(k, _)| k == name)?;
                matching.is_some_and(|a| a.enabled(&self.key) & bit != 0)
            }
        };
        Some(if enabled { "Y" } else { "N" }.into())
    }

    pub(crate) fn changed(&self, name: &str, value: &str) -> ResultType<String> {
        use crate::ui_interface::is_option_fixed;
        ensure!(!self.scope.is_empty(), "Select a private server");
        ensure!(
            !is_option_fixed(APPROVALS) && !is_option_fixed(name),
            "Setting is fixed"
        );
        let mut map = approvals(&self.prior)?;
        if name == ENROLLED {
            if value.is_empty() {
                map.remove(&self.scope).context("Server is not enrolled")?;
            } else {
                let stun_scope = value.strip_prefix("stun-v1|");
                ensure!(
                    stun_scope.is_none() || !is_option_fixed(PUBLIC_STUN),
                    "Setting is fixed"
                );
                let value = stun_scope.unwrap_or(value);
                ensure!(
                    value == self.scope && !self.key.is_empty(),
                    "Invalid server or key"
                );
                ensure!(!map.contains_key(value), "Revoke existing approval first");
                map.insert(
                    value.into(),
                    Approval {
                        pin: self.key.clone(),
                        methods: 0,
                        public_stun_v1: stun_scope.is_some(),
                    },
                );
            }
        } else {
            let method = if name == PUBLIC_STUN {
                None
            } else {
                let option = name
                    .strip_prefix("secure-signal-consent-")
                    .context("Invalid consent command")?;
                let &(_, bit) = METHODS
                    .iter()
                    .find(|&&(k, _)| k == option)
                    .context("Invalid transport")?;
                ensure!(!is_option_fixed(option), "Transport setting is fixed");
                Some(bit)
            };
            ensure!(matches!(value, "Y" | "N"), "Invalid transport preference");
            ensure!(!self.key.is_empty(), "Invalid server or key");
            let approval = match map.entry(self.scope.clone()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(_) if value == "N" => return Ok(self.prior.clone()),
                Entry::Vacant(entry) => {
                    ensure!(!is_option_fixed(ENROLLED), "Setting is fixed");
                    entry.insert(Approval {
                        pin: self.key.clone(),
                        methods: 0,
                        public_stun_v1: false,
                    })
                }
            };
            ensure!(
                approval.pin == self.key,
                "Authenticated server key mismatch"
            );
            match method {
                Some(bit) if value == "Y" => approval.methods |= bit,
                Some(bit) => approval.methods &= !bit,
                None => approval.public_stun_v1 = value == "Y",
            }
        }
        Ok(serde_json::to_string(&map)?)
    }

    pub(crate) fn apply(&self, name: &str, value: &str) -> ResultType<()> {
        // Concurrent IPC requests must not both commit against the same prior map.
        static APPLY: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = APPLY.lock().unwrap();
        ensure!(
            self == &Self::selected(&Config::get_options())
                && endpoint(&Config::get_rendezvous_server()).as_ref() == Some(&self.scope),
            "Server settings changed; refresh and try again"
        );
        let updated = self.changed(name, value)?;
        if value == "N" && updated == self.prior {
            return Ok(());
        }
        Config::set_option(APPROVALS.into(), updated.clone());
        // Config::set_option updates memory even when Config2::store fails.
        // Do not ACK an unpersisted grant, or leave the next retry stale.
        if let Err(error) = Self::confirm_saved(&updated) {
            Config::set_option(APPROVALS.into(), self.prior.clone());
            return Err(error);
        }
        Ok(())
    }

    fn confirm_saved(updated: &str) -> ResultType<()> {
        let data = std::fs::read_to_string(Config2::file()).context("Read server approval file")?;
        let stored: Config2 =
            hbb_common::toml::from_str(&data).context("Parse server approval file")?;
        ensure!(
            stored.options.get(APPROVALS).map(String::as_str) == Some(updated)
                && Config::get_option(APPROVALS) == updated,
            "Could not save server approval"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCOPE_NAME: &str = "private.example:21116";
    const KEY: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
    const WEBRTC_COMMAND: &str = "secure-signal-consent-enable-webrtc";

    fn fresh() -> Consent {
        Consent {
            scope: SCOPE_NAME.into(),
            key: KEY.into(),
            prior: String::new(),
        }
    }

    #[test]
    fn commands_require_the_displayed_server_key_and_approval_snapshot() {
        let mut consent = fresh();
        let context = consent.option(CONTEXT).unwrap();
        let (token, scope) = context.split_once('|').unwrap();
        assert_eq!(scope, SCOPE_NAME);
        assert_eq!(token.len(), 64);
        assert!(token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        let command = format!("{token}|Y");
        let value = consent.command_value(WEBRTC_COMMAND, &command).unwrap();
        let updated = consent.changed(WEBRTC_COMMAND, value).unwrap();
        assert!(consent.command_value(WEBRTC_COMMAND, "Y").is_err());
        assert!(consent.command_value(PUBLIC_STUN, "|Y").is_err());
        assert!(consent.command_value(ENROLLED, &command).is_err());
        assert!(consent.command_value(CONTEXT, &command).is_err());

        consent.key = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=".into();
        assert!(consent.command_value(WEBRTC_COMMAND, &command).is_err());
        consent = fresh();
        consent.scope = "other.example:21116".into();
        assert!(consent.command_value(PUBLIC_STUN, &command).is_err());
        consent = fresh();
        consent.prior = updated;
        assert!(consent
            .command_value(ENROLLED, &format!("{token}|"))
            .is_err());
        let current = consent.option(CONTEXT).unwrap();
        let revoke = format!("{}|", current.split_once('|').unwrap().0);
        let value = consent.command_value(ENROLLED, &revoke).unwrap();
        assert_eq!(consent.changed(ENROLLED, value).unwrap(), "{}");
    }

    #[test]
    fn first_method_pins_only_the_selected_transport() {
        let mut consent = fresh();
        assert!(consent.blocks_legacy(SCOPE_NAME));
        assert!(!consent.blocks_legacy("other.example:21116"));
        assert_eq!(
            consent.option(keys::OPTION_ENABLE_WEBRTC).as_deref(),
            Some("N")
        );
        assert_eq!(consent.changed(WEBRTC_COMMAND, "N").unwrap(), "");
        consent.prior = consent.changed(WEBRTC_COMMAND, "Y").unwrap();
        let saved = approvals(&consent.prior).unwrap();
        assert_eq!(saved[SCOPE_NAME].pin, KEY);
        assert_eq!(saved[SCOPE_NAME].methods, WEBRTC);
        assert_eq!(consent.option(PUBLIC_STUN).as_deref(), Some("N"));
        consent.prior = consent.changed(WEBRTC_COMMAND, "N").unwrap();
        assert_eq!(consent.option(ENROLLED).as_deref(), Some("Y"));
        assert_eq!(
            consent.option(keys::OPTION_ENABLE_WEBRTC).as_deref(),
            Some("N")
        );
    }

    #[test]
    fn public_stun_is_independent_of_transport_selection() {
        let mut consent = fresh();
        assert_eq!(consent.changed(PUBLIC_STUN, "N").unwrap(), "");
        consent.prior = consent.changed(PUBLIC_STUN, "Y").unwrap();
        assert_eq!(consent.option(PUBLIC_STUN).as_deref(), Some("Y"));
        let saved = approvals(&consent.prior).unwrap();
        assert_eq!(saved[SCOPE_NAME].methods, 0);
        consent.prior = consent.changed(PUBLIC_STUN, "N").unwrap();
        assert_eq!(consent.option(PUBLIC_STUN).as_deref(), Some("N"));

        consent.prior = serde_json::json!({(SCOPE_NAME): {"pin": KEY, "methods": 0}}).to_string();
        consent.prior = consent.changed(WEBRTC_COMMAND, "Y").unwrap();
        assert_eq!(consent.prior, fresh().changed(WEBRTC_COMMAND, "Y").unwrap());
    }

    #[test]
    fn mismatches_require_revocation_and_unreadable_maps_stay_closed() {
        let mut consent = fresh();
        consent.prior = consent.changed(PUBLIC_STUN, "Y").unwrap();
        consent.key = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=".into();
        assert_eq!(consent.option(KEY_MISMATCH).as_deref(), Some("Y"));
        assert!(consent.changed(WEBRTC_COMMAND, "Y").is_err());
        consent.key.clear();
        assert!(consent.blocks_legacy(SCOPE_NAME));
        assert_eq!(consent.option(SCOPE).as_deref(), Some(SCOPE_NAME));
        assert_eq!(consent.option(KEY_MISMATCH).as_deref(), Some("Y"));
        assert_eq!(consent.option(PUBLIC_STUN).as_deref(), Some("N"));
        assert!(consent.changed(WEBRTC_COMMAND, "Y").is_err());
        consent.prior = consent.changed(ENROLLED, "").unwrap();
        assert!(!consent.blocks_legacy(SCOPE_NAME));
        consent.prior = "malformed".into();
        assert!(consent.blocks_legacy(SCOPE_NAME));
        consent.key = KEY.into();
        assert_eq!(consent.option(KEY_MISMATCH).as_deref(), Some("Y"));
        assert!(consent.changed(WEBRTC_COMMAND, "Y").is_err());
        assert!(consent.changed(ENROLLED, "").is_err());
    }
}
