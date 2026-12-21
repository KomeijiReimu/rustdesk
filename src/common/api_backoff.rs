use super::{
    get_builtin_option, get_tcp_proxy_addr, keys, resolve_api_server, use_ws, Config,
    API_LOG_INTERVAL,
};
use hbb_common::{rand, tokio::time::Instant, ResultType};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

pub(super) const ENDPOINTS: &[&str] = &[
    "/api/heartbeat",
    "/api/sysinfo",
    "/api/sysinfo_ver",
    "/api/audit/conn",
    "/api/audit/file",
    "/api/audit/alarm",
];

type Response = ResultType<(u16, String)>;

#[derive(Default)]
pub(crate) struct Discovery {
    established: bool,
    failures: u8,
    retry_at: Option<Instant>,
}

impl Discovery {
    pub(crate) fn ready(&self) -> bool {
        self.retry_at.map_or(true, |at| Instant::now() >= at)
    }

    pub(crate) fn observe(&mut self, result: &Response, initial_secs: u64) {
        // Discovery must not slow an established enterprise API during an outage.
        if self.established {
            return;
        }
        if let Ok((status, _)) = result {
            if *status < 500 {
                self.established = (200..300).contains(status);
                self.failures = 0;
                self.retry_at = None;
                return;
            }
        }
        self.failures = (self.failures + 1).min(6);
        if self.failures >= 2 {
            let secs = (initial_secs << (self.failures - 2)).min(240);
            let jitter = rand::random::<u64>() % (secs / 4 + 1);
            self.retry_at = Some(Instant::now() + Duration::from_secs(secs + jitter));
        }
    }
}

#[derive(PartialEq)]
struct Target {
    base: String,
    implicit: bool,
    rendezvous: String,
    socks: Option<String>,
    websocket: bool,
    raw_tcp: bool,
}

#[derive(Default)]
struct Proxy {
    discovery: Discovery,
    pending: Weak<()>,
}

pub(crate) struct Api {
    target: Target,
    proxies: Mutex<HashMap<&'static str, Proxy>>,
}

pub(crate) fn current() -> Arc<Api> {
    static ACTIVE: Mutex<Option<Arc<Api>>> = Mutex::new(None);
    let (base, implicit) = resolve_api_server(
        Config::get_option(keys::OPTION_API_SERVER),
        Config::get_option(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER),
    );
    let target = Target {
        base,
        implicit,
        rendezvous: get_tcp_proxy_addr(),
        socks: Config::get_socks().map(|s| s.proxy),
        websocket: use_ws(),
        raw_tcp: get_builtin_option(keys::OPTION_USE_RAW_TCP_FOR_API) == "Y",
    };
    let mut active = ACTIVE.lock().unwrap();
    if let Some(api) = active.as_ref().filter(|api| api.target == target) {
        return Arc::clone(api);
    }
    // Only keep the active configuration. Late completions update their old instance.
    let api = Arc::new(Api {
        target,
        proxies: Mutex::default(),
    });
    *active = Some(Arc::clone(&api));
    api
}

impl Api {
    pub(crate) fn base(&self) -> &str {
        &self.target.base
    }

    pub(crate) fn discovering(&self) -> bool {
        self.target.implicit && !self.target.raw_tcp
    }

    pub(super) async fn fallback(
        &self,
        url: &str,
        http: Response,
        eligible: impl FnOnce() -> bool,
        tcp: impl Future<Output = Response>,
    ) -> Response {
        let endpoint = url
            .strip_prefix(self.base())
            .filter(|_| self.discovering())
            .and_then(|suffix| ENDPOINTS.iter().copied().find(|&path| path == suffix));
        if let Ok((status, _)) = &http {
            if *status < 500 {
                if let Some(path) = endpoint {
                    self.proxies.lock().unwrap().remove(path);
                }
                return http;
            }
        }
        if !eligible() {
            return http;
        }
        // Coalesce only unknown fallbacks, never direct audit submissions. A cancelled
        // probe releases its token even when the future is dropped mid-request.
        let token = Arc::new(());
        if let Some(path) = endpoint {
            let mut proxies = self.proxies.lock().unwrap();
            let proxy = proxies.entry(path).or_default();
            if !proxy.discovery.established {
                if !proxy.discovery.ready() || proxy.pending.upgrade().is_some() {
                    return http;
                }
                proxy.pending = Arc::downgrade(&token);
            }
        }
        let result = tcp.await;
        if let Some(path) = endpoint {
            if let Some(proxy) = self.proxies.lock().unwrap().get_mut(path) {
                if proxy.pending.ptr_eq(&Arc::downgrade(&token)) {
                    proxy.discovery.observe(&result, 15);
                }
            }
        }
        match result {
            Ok(response) => Ok(response),
            Err(_) => {
                hbb_common::throttled_log!(API_LOG_INTERVAL, warn, "API TCP proxy fallback failed");
                http
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::{anyhow::anyhow, tokio};

    fn api(implicit: bool) -> Api {
        Api {
            target: Target {
                base: "http://example.test:21114".into(),
                implicit,
                rendezvous: "example.test:21116".into(),
                socks: None,
                websocket: false,
                raw_tcp: false,
            },
            proxies: Mutex::default(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn discovery_is_bounded_and_does_not_delay_established_heartbeats() {
        let mut heartbeat = Discovery::default();
        heartbeat.observe(&Err(anyhow!("offline")), 15);
        assert!(heartbeat.ready());
        for seconds in [15, 30, 60, 120, 240, 240] {
            heartbeat.observe(&Ok((503, String::new())), 15);
            tokio::time::advance(Duration::from_secs(seconds - 1)).await;
            assert!(!heartbeat.ready());
            tokio::time::advance(Duration::from_secs(seconds / 4 + 1)).await;
            assert!(heartbeat.ready());
        }
        heartbeat.observe(&Ok((200, "{}".into())), 15);
        for _ in 0..3 {
            heartbeat.observe(&Err(anyhow!("offline")), 15);
            assert!(heartbeat.ready());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failed_proxy_only_backs_off_the_matching_implicit_endpoint() {
        let url = "http://example.test:21114/api/audit/conn";
        let implicit = api(true);
        let explicit = api(false);
        for target in [&implicit, &explicit] {
            for _ in 0..2 {
                let closed = async { Err(anyhow!("closed")) };
                let response = target
                    .fallback(url, Err(anyhow!("offline")), || true, closed)
                    .await;
                assert_eq!(response.unwrap_err().to_string(), "offline");
            }
        }
        let gateway = || Ok((502, "gateway".into()));
        let stored = || async { Ok((200, String::new())) };
        for (target, request, status) in [
            (&implicit, url, 502),
            (&explicit, url, 200),
            (&implicit, "http://example.test:21114/api/audit/file", 200),
            (&implicit, "http://example.test:21115/api/audit/conn", 200),
        ] {
            let response = target
                .fallback(request, gateway(), || true, stored())
                .await
                .unwrap();
            assert_eq!(response.0, status);
        }
        tokio::time::advance(Duration::from_secs(19)).await;
        let recovered = implicit.fallback(url, gateway(), || true, stored()).await.unwrap();
        assert_eq!(recovered.0, 200);
    }

    #[tokio::test]
    async fn concurrent_probe_keeps_original_result_and_never_retries_4xx() {
        let api = api(true);
        let url = "http://example.test:21114/api/audit/conn";
        let proxy = async {
            let original = (503, "gateway".to_owned());
            let duplicate = async { Ok((200, String::new())) };
            let other = api
                .fallback(url, Ok(original.clone()), || true, duplicate)
                .await
                .unwrap();
            assert_eq!(other, original);
            Ok((200, String::new()))
        };
        let response = api
            .fallback(url, Err(anyhow!("offline")), || true, proxy)
            .await
            .unwrap();
        assert_eq!(response.0, 200);
        let rejected = (403, "denied".to_owned());
        let forbidden = async { Ok((200, String::new())) };
        let response = api
            .fallback(url, Ok(rejected.clone()), || true, forbidden)
            .await
            .unwrap();
        assert_eq!(response, rejected);
    }
}
