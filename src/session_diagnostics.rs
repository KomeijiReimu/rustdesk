use std::{
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

// Zero on the wire means no sample, including frames from older hosts.
pub(crate) fn micros(duration: Duration) -> u32 {
    duration.as_micros().clamp(1, u32::MAX as u128) as u32
}

#[derive(Default, Clone, Copy)]
pub(crate) struct Host {
    pub encode_us: u32,
    pub queue_us: u32,
    pub write_us: u32,
}

impl Host {
    pub fn sent(&mut self, encode_us: u32, queued: Duration, write: Duration) {
        self.encode_us = self.encode_us.max(encode_us);
        self.queue_us = self.queue_us.max(micros(queued));
        self.write_us = self.write_us.max(micros(write));
    }

    pub fn take(&mut self) -> Option<Self> {
        (self.write_us != 0).then(|| std::mem::take(self))
    }
}

#[derive(Default)]
pub(crate) struct Decoder(AtomicU32);

impl Decoder {
    pub fn decoded(&self, elapsed: Duration) {
        self.0.fetch_max(micros(elapsed), Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(crate) struct Display {
    pub decoder: Arc<Decoder>,
    last_frame: Option<Instant>,
    peak: Sample,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Sample {
    display: usize,
    encode_us: u32,
    decode_us: u32,
    backlog: usize,
    gap_ms: u128,
}

impl Display {
    pub fn received(&mut self, encode_us: u32) {
        let now = Instant::now();
        if let Some(last) = self.last_frame.replace(now) {
            self.peak.gap_ms = self.peak.gap_ms.max((now - last).as_millis());
        }
        self.peak.encode_us = self.peak.encode_us.max(encode_us);
    }

    pub fn queued(&mut self, depth: usize) {
        self.peak.backlog = self.peak.backlog.max(depth);
    }

    pub fn sample(&mut self, display: usize, depth: usize) -> Sample {
        let mut sample = std::mem::take(&mut self.peak);
        sample.display = display;
        sample.decode_us = self.decoder.0.swap(0, Ordering::Relaxed);
        sample.backlog = sample.backlog.max(depth);
        if let Some(last) = self.last_frame {
            sample.gap_ms = sample.gap_ms.max(last.elapsed().as_millis());
        }
        sample
    }
}

#[derive(Clone, Copy)]
struct Report {
    received: Instant,
    delay_ms: Option<u32>,
    host: Option<(Host, u32)>,
}

#[cfg(feature = "flutter")]
#[derive(Debug, Default)]
pub(crate) struct Timing {
    pub tcp_rtt_ms: u32,
    pub host_tcp_rtt_ms: u32,
    pub encode_us: u32,
    pub queue_us: u32,
    pub decode_us: u32,
    pub write_us: u32,
}

#[derive(Default)]
pub(crate) struct Controller {
    route: &'static str,
    reports: [Option<Report>; 3],
    report_gap_ms: Option<u128>,
    incident: bool,
    last_log: Option<Instant>,
    #[cfg(any(feature = "flutter", test))]
    route_hint: RouteHint,
}

#[cfg(any(feature = "flutter", test))]
#[derive(Default, PartialEq)]
enum RouteHint {
    #[default]
    Watching,
    Pending,
    Sent,
}

impl Controller {
    #[cfg(any(feature = "flutter", test))]
    pub fn take_route_hint(&mut self) -> bool {
        if self.route_hint != RouteHint::Pending {
            return false;
        }
        self.route_hint = RouteHint::Sent;
        true
    }

    pub fn set_route(&mut self, route: &'static str) {
        *self = Self {
            route,
            last_log: self.last_log,
            ..Default::default()
        };
    }

    pub fn test_delay(&mut self, delay_ms: u32, host: Option<(Host, u32)>) {
        let now = Instant::now();
        let previous = self.reports[0];
        if let Some(last) = previous {
            self.report_gap_ms = self
                .report_gap_ms
                .max(Some((now - last.received).as_millis()));
        }
        // The first probe has no preceding round trip. Subsequent zeros can mean <1 ms.
        self.reports.rotate_right(1);
        self.reports[0] = Some(Report {
            received: now,
            delay_ms: (previous.is_some() || delay_ms != 0).then_some(delay_ms),
            host,
        });
    }

    #[cfg(feature = "flutter")]
    pub fn timing(
        &self,
        now: Instant,
        controller_rtt_ms: Option<u32>,
        samples: &[Sample],
    ) -> Timing {
        let (host, host_tcp_rtt_ms) = self.reports[0]
            .filter(|r| now - r.received < Duration::from_secs(3))
            .and_then(|r| r.host)
            .unwrap_or_default();
        let mut timing = Timing {
            tcp_rtt_ms: controller_rtt_ms.unwrap_or_default(),
            host_tcp_rtt_ms,
            encode_us: host.encode_us,
            queue_us: host.queue_us,
            write_us: host.write_us,
            ..Default::default()
        };
        for sample in samples {
            timing.encode_us = timing.encode_us.max(sample.encode_us);
            timing.decode_us = timing.decode_us.max(sample.decode_us);
        }
        timing
    }

    pub fn incident(
        &mut self,
        now: Instant,
        controller_rtt_ms: Option<u32>,
        tick_ms: u128,
        samples: impl Iterator<Item = Sample>,
    ) -> Option<String> {
        const SLOW_US: u32 = 100_000;
        const SLOW_MS: u32 = 250;
        // TestDelay normally arrives once per second, and contains the previous RTT.
        const STALE_MS: u128 = 3_000;
        let report_age_ms = self.reports[0].map(|r| (now - r.received).as_millis());
        let stale = report_age_ms.is_some_and(|age| age >= STALE_MS);
        let report_gap_ms = self.report_gap_ms.take();
        let delay_ms = self.reports[0].and_then(|r| r.delay_ms).filter(|_| !stale);
        let controller_rtt_ms = controller_rtt_ms.filter(|rtt| *rtt != 0);
        // Delayed probes may arrive together between status ticks. Keep the peaks,
        // without letting a late tick give an old sample a new lease on life.
        let mut peak_delay_ms = None;
        let mut host_rtt_ms = None;
        let mut peak = Host::default();
        for r in self.reports.iter().flatten() {
            if (now - r.received).as_millis() >= STALE_MS {
                break;
            }
            peak_delay_ms = peak_delay_ms.max(r.delay_ms);
            if let Some((h, rtt)) = r.host {
                peak.encode_us = peak.encode_us.max(h.encode_us);
                peak.queue_us = peak.queue_us.max(h.queue_us);
                peak.write_us = peak.write_us.max(h.write_us);
                host_rtt_ms = host_rtt_ms.max((rtt != 0).then_some(rtt));
            }
        }

        // Drain every decoder, but bound the log even for an excessive number of displays.
        let mut displays = [Sample::default(); 8];
        let mut count = 0;
        let mut decoder_pressure = false;
        for sample in samples {
            peak.encode_us = peak.encode_us.max(sample.encode_us);
            let slow = sample.decode_us >= SLOW_US || sample.backlog >= 6;
            if count < displays.len() {
                displays[count] = sample;
            } else if slow && !decoder_pressure {
                displays[0] = sample;
            }
            decoder_pressure |= slow;
            count += 1;
        }

        // These are independent peaks, not a breakdown of one frame. A gap in video
        // alone is normal on a still desktop and never starts an incident.
        let signal = if decoder_pressure {
            "controller_decode_or_backlog"
        } else if peak.write_us >= SLOW_US {
            "host_write"
        } else if peak.queue_us >= SLOW_US {
            "host_queue"
        } else if peak.encode_us >= SLOW_US {
            "host_encode"
        } else if controller_rtt_ms.max(host_rtt_ms) >= Some(SLOW_MS) {
            "transport"
        } else if tick_ms >= STALE_MS {
            "controller_loop"
        } else if stale || report_gap_ms >= Some(STALE_MS) {
            "test_delay_gap"
        } else if peak_delay_ms >= Some(SLOW_MS) {
            "test_delay"
        } else {
            self.incident = false;
            return None;
        };
        // A single spike is useful in the log, not a reason to interrupt the user.
        // Require distinct slow probes and corroborating transport measurements.
        #[cfg(any(feature = "flutter", test))]
        if self.route_hint == RouteHint::Watching && signal == "transport" && tick_ms < STALE_MS {
            if let [Some(new), Some(mid), Some(old)] = self.reports {
                let reports = [old, mid, new];
                if (now - old.received).as_millis() < STALE_MS
                    && new.received - old.received >= Duration::from_millis(1500)
                    && reports.iter().all(|r| r.delay_ms >= Some(SLOW_MS))
                    && (controller_rtt_ms >= Some(SLOW_MS)
                        || reports
                            .iter()
                            .all(|r| r.host.is_some_and(|(_, ms)| ms >= SLOW_MS)))
                {
                    self.route_hint = RouteHint::Pending;
                }
            }
        }
        if self.incident
            || self
                .last_log
                .is_some_and(|t| now - t < Duration::from_secs(30))
        {
            return None;
        }
        self.incident = true;
        self.last_log = Some(now);

        fn value(v: Option<impl ToString>) -> String {
            v.map_or_else(|| "unknown".into(), |v| v.to_string())
        }
        let measured = |v: u32| value((v != 0).then_some(v));
        let mut line = format!(
            "video latency: route={} signal={signal} controller_leg_rtt_ms={} peak_host_leg_rtt_ms={} \
             test_delay_ms={} report_age_ms={} peak_test_delay_ms={} report_gap_ms={} tick_ms={tick_ms} \
             peak_encode_us={} peak_host_queue_us={} peak_host_write_us={} displays={count}",
            self.route,
            value(controller_rtt_ms),
            value(host_rtt_ms),
            value(delay_ms),
            value(report_age_ms),
            value(peak_delay_ms),
            value(report_gap_ms),
            measured(peak.encode_us),
            measured(peak.queue_us),
            measured(peak.write_us),
        );
        for s in displays.iter().take(count) {
            line.push_str(&format!(
                " [display={} peak_decode_us={} backlog={} rx_gap_ms={}]",
                s.display,
                measured(s.decode_us),
                s.backlog,
                s.gap_ms,
            ));
        }
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "flutter")]
    #[test]
    fn timing_uses_latest_fresh_host_report_and_display_peaks() {
        let mut c = Controller::default();
        let mut host = Host::default();
        host.sent(20, Duration::from_micros(30), Duration::from_micros(40));
        c.test_delay(200, Some((host, 90)));
        c.test_delay(100, Some((host, 10)));
        let now = c.reports[0].unwrap().received;
        let mut display = Display::default();
        display.received(15);
        let first = display.sample(0, 0);
        display.decoder.decoded(Duration::from_micros(50));
        let samples = [first, display.sample(1, 0)];
        let t = c.timing(now, Some(5), &samples);
        assert_eq!((t.tcp_rtt_ms, t.host_tcp_rtt_ms), (5, 10));
        assert_eq!(
            (t.encode_us, t.queue_us, t.write_us, t.decode_us),
            (20, 30, 40, 50)
        );
        let t = c.timing(now + Duration::from_secs(3), None, &samples);
        assert_eq!(
            (t.tcp_rtt_ms, t.host_tcp_rtt_ms, t.queue_us, t.write_us),
            (0, 0, 0, 0)
        );
        assert_eq!((t.encode_us, t.decode_us), (15, 50));
    }

    #[test]
    fn only_sustained_network_delay_suggests_a_new_route_once() {
        let now = Instant::now();
        let mut c = Controller::default();
        for i in 0..3 {
            c.test_delay(400, None);
            c.reports[0].as_mut().unwrap().received = now - Duration::from_secs(2 - i);
        }
        for (rtt, backlog, age, expected) in [
            (10, 0, 0, false),
            (300, 6, 0, false),
            (300, 0, 1, false),
            (300, 0, 0, true),
            (300, 0, 0, false),
        ] {
            let sample = Sample {
                backlog,
                ..Default::default()
            };
            c.incident(
                now + Duration::from_secs(age),
                Some(rtt),
                1000,
                std::iter::once(sample),
            );
            assert_eq!(c.take_route_hint(), expected);
        }
    }

    #[test]
    fn host_reports_independent_peaks_once_per_active_interval() {
        let mut host = Host::default();
        host.sent(200, Duration::ZERO, Duration::from_millis(300));
        host.sent(100, Duration::from_millis(2), Duration::ZERO);
        let peak = host.take().unwrap();
        assert_eq!(
            (peak.encode_us, peak.queue_us, peak.write_us),
            (200, 2_000, 300_000)
        );
        assert!(host.take().is_none());

        let mut c = Controller::default();
        c.set_route("Relay");
        c.test_delay(310, Some((peak, 12)));
        c.test_delay(0, None);
        let line = c
            .incident(Instant::now(), Some(7), 1000, std::iter::empty())
            .unwrap();
        assert!(line.contains("route=Relay signal=host_write"));
        assert!(line.contains("controller_leg_rtt_ms=7 peak_host_leg_rtt_ms=12"));
        assert!(line.contains("test_delay_ms=0"));
        assert!(line.contains("peak_test_delay_ms=310"));
    }

    #[test]
    fn stale_reports_cannot_blame_the_host_or_a_new_route() {
        let mut c = Controller::default();
        let mut host = Host::default();
        host.sent(1, Duration::ZERO, Duration::from_millis(300));
        c.test_delay(400, Some((host, 350)));
        let later = Instant::now() + Duration::from_secs(4);
        let line = c.incident(later, None, 1000, std::iter::empty()).unwrap();
        assert!(line.contains("signal=test_delay_gap"));
        assert!(line.contains("peak_host_leg_rtt_ms=unknown test_delay_ms=unknown"));
        assert!(line.contains("peak_host_write_us=unknown"));
        c.set_route("LAN/TCP");
        assert!(c
            .incident(later, Some(500), 1000, std::iter::empty())
            .is_none());
        let after_cooldown = later + Duration::from_secs(31);
        assert!(c
            .incident(after_cooldown, Some(1), 1000, std::iter::empty())
            .is_none());
    }

    #[test]
    fn idle_video_is_quiet_but_slow_decoder_is_identified_once() {
        let mut c = Controller::default();
        c.test_delay(0, None);
        let now = Instant::now();
        let idle = Sample {
            gap_ms: 60_000,
            ..Default::default()
        };
        assert!(c.incident(now, None, 1000, [idle].into_iter()).is_none());
        let mut display = Display::default();
        display.received(0);
        display.queued(7);
        display.decoder.decoded(Duration::from_millis(120));
        display.decoder.decoded(Duration::from_millis(5));
        let busy = display.sample(9, 0);
        let line = c
            .incident(now, None, 1000, [idle, busy].into_iter())
            .unwrap();
        assert!(line.contains("display=9 peak_decode_us=120000 backlog=7"));
        assert!(line.contains("test_delay_ms=unknown"));
        let later = now + Duration::from_secs(31);
        assert!(c.incident(later, None, 1000, [busy].into_iter()).is_none());
    }
}
