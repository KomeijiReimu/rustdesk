use base::config::keys;
use hbb_common::{
    anyhow::{ensure, Context},
    config::{self, Config, Config2, RENDEZVOUS_PORT},
    secure_signal::{KCP4, KCP6, WEBRTC},
    serde_derive::{Deserialize, Serialize},
    serde_json,
    socket_client::{check_port, split_host_port},
    ResultType,
};
use std::collections::{BTreeMap, HashMap};

pub(crate) const APPROVALS: &str = "secure-signal-approvals";
pub(crate) const SCOPE: &str = "secure-signal-scope";
pub(crate) const ENROLLED: &str = "secure-signal-enrolled";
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

impl Approval {
    fn enabled(&self, key: &str) -> u32 {
        if key.is_empty() || self.pin != key {
            return 0;
        }
        let fixed = config::OVERWRITE_LOCAL_SETTINGS.read().unwrap();
        let mut enabled = 0;
        for (option, bit) in METHODS {
            if !fixed.get(option).is_some_and(|v| v == "N") {
                enabled |= self.methods & bit;
            }
        }
        enabled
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
        .map_or((0, false), |a| (a.enabled(&selected.key), a.public_stun_v1))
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

    pub(crate) fn option(&self, name: &str) -> Option<String> {
        let map = approvals(&self.prior);
        let approval = map.as_ref().ok().and_then(|m| m.get(&self.scope));
        if name == SCOPE {
            return Some(if self.key.is_empty() && approval.is_none() {
                String::new()
            } else {
                self.scope.clone()
            });
        }
        let enrolled = !self.scope.is_empty() && (map.is_err() || approval.is_some());
        if name == ENROLLED {
            return Some(if enrolled { "Y" } else { "N" }.into());
        }
        if !enrolled {
            return None;
        }
        let (_, bit) = METHODS.iter().find(|&&(k, _)| k == name)?;
        Some(
            if approval.is_some_and(|a| a.enabled(&self.key) & bit != 0) {
                "Y"
            } else {
                "N"
            }
            .into(),
        )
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
            let option = name
                .strip_prefix("secure-signal-consent-")
                .context("Invalid consent command")?;
            let &(_, bit) = METHODS
                .iter()
                .find(|&&(k, _)| k == option)
                .context("Invalid transport")?;
            ensure!(!is_option_fixed(option), "Transport setting is fixed");
            let approval = map.get_mut(&self.scope).context("Server is not enrolled")?;
            ensure!(
                !self.key.is_empty() && approval.pin == self.key,
                "Authenticated server key mismatch"
            );
            match value {
                "Y" => approval.methods |= bit,
                "N" => approval.methods &= !bit,
                _ => hbb_common::bail!("Invalid transport preference"),
            }
        }
        Ok(serde_json::to_string(&map)?)
    }

    pub(crate) fn apply(&self, name: &str, value: &str) -> ResultType<()> {
        ensure!(
            self == &Self::selected(&Config::get_options())
                && endpoint(&Config::get_rendezvous_server()).as_ref() == Some(&self.scope),
            "Server settings changed; refresh and try again"
        );
        let updated = self.changed(name, value)?;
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

    #[test]
    fn missing_key_keeps_revocation_scope() {
        let scope = "private.example:21116";
        let consent = Consent {
            scope: scope.into(),
            key: String::new(),
            prior: serde_json::json!({(scope): {
                "pin": "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=", "methods": 0
            }})
            .to_string(),
        };
        assert_eq!(consent.option(SCOPE).as_deref(), Some(scope));
    }
}
