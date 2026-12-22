use super::super::quality::{prefer_candidate, Samples, SIZES};
use hbb_common::{
    rand::{self, RngCore},
    tokio::time::{Duration, Instant},
};
use std::collections::VecDeque;

const HEARTBEAT: Duration = Duration::from_secs(1);
const FRESH: Duration = Duration::from_millis(2500);
const HEARTBEAT_LEN: usize = 16;
const LATE_WINDOW: Duration = Duration::from_secs(12);

struct Probe {
    sent: Instant,
    payload: Vec<u8>,
}

struct Series {
    started: Instant,
    times: Samples,
    received: usize,
}

pub(super) struct Meter {
    created: Instant,
    confirmed: Option<Instant>,
    echo_at: Option<Instant>,
    progress_at: Option<Instant>,
    pending: Option<Probe>,
    late: VecDeque<Probe>,
    next_heartbeat: Option<Instant>,
    loss_until: Option<Instant>,
    series: Option<Series>,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            created: Instant::now(),
            confirmed: None,
            echo_at: None,
            progress_at: None,
            pending: None,
            late: VecDeque::new(),
            next_heartbeat: None,
            loss_until: None,
            series: None,
        }
    }
}

impl Meter {
    pub(super) fn last_ok(&self) -> Instant {
        self.confirmed.unwrap_or(self.created)
    }

    pub(super) fn last_alive(&self) -> Instant {
        self.last_ok().max(self.progress_at.unwrap_or(self.created))
    }

    pub(super) fn progress(&mut self, now: Instant) {
        self.progress_at = Some(self.last_alive().max(now));
    }

    pub(super) fn fresh(&self, now: Instant) -> bool {
        self.confirmed
            .is_some_and(|at| now.duration_since(at) < FRESH)
    }

    // A timely *arrival* can save a stalled route even when the round trip
    // took too long to be a quality sample. Neither creating a lane nor an
    // ACK for data sent elsewhere proves that it works in both directions.
    pub(super) fn can_rescue(&self, now: Instant) -> bool {
        self.echo_at.is_some_and(|at| now.duration_since(at) < FRESH)
    }

    fn expire(&mut self, now: Instant) {
        while self
            .late
            .front()
            .is_some_and(|p| now.duration_since(p.sent) >= LATE_WINDOW)
        {
            self.late.pop_front();
        }
        let Some(probe) = &self.pending else {
            return;
        };
        let deadline = probe.sent + HEARTBEAT;
        if now < deadline {
            return;
        }
        self.loss_until = Some(deadline + FRESH);
        self.series = None;
        // Only one probe can time out per heartbeat, so at most 12 survive.
        if let Some(probe) = self.pending.take() {
            if now.duration_since(probe.sent) < LATE_WINDOW {
                self.late.push_back(probe);
            }
        }
    }

    pub(super) fn ping(&mut self, now: Instant, compare: bool) -> Option<Vec<u8>> {
        self.expire(now);
        if !compare
            || self
                .series
                .as_ref()
                .is_some_and(|s| now.duration_since(s.started) >= FRESH)
        {
            self.series = None;
        }
        if self.pending.is_some() {
            return None;
        }

        let size = if compare {
            let series = self.series.get_or_insert_with(|| Series {
                started: now,
                times: [Duration::ZERO; SIZES.len()],
                received: 0,
            });
            SIZES.get(series.received).copied()
        } else {
            None
        };
        if size.is_none() && self.next_heartbeat.is_some_and(|at| now < at) {
            return None;
        }
        let mut payload = vec![0; size.unwrap_or(HEARTBEAT_LEN)];
        rand::thread_rng().fill_bytes(&mut payload);
        self.pending = Some(Probe {
            sent: now,
            payload: payload.clone(),
        });
        self.next_heartbeat = Some(now + HEARTBEAT);
        Some(payload)
    }

    pub(super) fn pong(&mut self, now: Instant, data: &[u8]) -> bool {
        self.expire(now);
        let Some(probe) = self
            .pending
            .as_ref()
            .filter(|p| p.payload.as_slice() == data)
        else {
            // A slow round trip proves liveness once, never route quality.
            if let Some(i) = self.late.iter().position(|p| p.payload.as_slice() == data) {
                self.late.remove(i);
                self.echo_at = Some(now);
                self.progress(now);
            }
            return false;
        };
        let rtt = now.duration_since(probe.sent);
        self.pending = None;
        self.confirmed = Some(now);
        self.echo_at = Some(now);
        if let Some(series) = &mut self.series {
            if let Some(time) = series.times.get_mut(series.received) {
                *time = rtt;
                series.received += 1;
            }
        }
        true
    }

    fn samples(&self, now: Instant) -> Option<Samples> {
        let series = self.series.as_ref()?;
        (self.fresh(now)
            && series.received == SIZES.len()
            && now.duration_since(series.started) < FRESH)
            .then_some(series.times)
    }

    pub(super) fn beats(&self, other: &Self, now: Instant) -> bool {
        if self.loss_until.is_some_and(|at| now < at)
            || self
                .pending
                .as_ref()
                .is_some_and(|p| now.duration_since(p.sent) >= HEARTBEAT)
        {
            return false;
        }
        match (other.samples(now), self.samples(now)) {
            (Some(current), Some(candidate)) => prefer_candidate(current, candidate),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(meter: &mut Meter, start: Instant, rtt_ms: [u64; 4]) {
        for (i, ms) in rtt_ms.into_iter().enumerate() {
            let sent = start + Duration::from_millis(200 * i as u64);
            let probe = meter.ping(sent, true).unwrap();
            assert_eq!(probe.len(), SIZES[i]);
            assert!(probe.len() <= 16 * 1024);
            assert!(meter.pong(sent + Duration::from_millis(ms), &probe));
        }
    }

    #[test]
    fn only_an_exact_outstanding_echo_confirms_health() {
        let mut meter = Meter::default();
        let start = meter.last_ok();
        let lost = meter.ping(start, false).unwrap();
        assert_eq!(lost.len(), 16);
        assert!(meter
            .ping(start + Duration::from_millis(200), false)
            .is_none());
        let retry = start + HEARTBEAT;
        let current = meter.ping(retry, false).unwrap();
        assert!(!meter.pong(retry, &lost));
        assert!(!meter.pong(retry, &current[1..]));
        assert!(!meter.fresh(retry));
        assert_eq!(meter.last_ok(), start);
        assert!(meter.pong(retry, &current));
        assert!(!meter.pong(retry + HEARTBEAT, &current));
        assert!(meter.fresh(retry + HEARTBEAT));
        let delayed = meter.ping(retry + HEARTBEAT, false).unwrap();
        let wake = retry + Duration::from_secs(60);
        assert!(!meter.pong(wake, &delayed));
        assert!(!meter.fresh(wake));
        assert_eq!(meter.last_ok(), retry);
        assert!(meter.ping(wake, false).is_some());
    }

    #[test]
    fn steady_slow_echoes_keep_the_lane_alive_but_not_fresh() {
        let mut meter = Meter::default();
        let start = meter.last_alive();
        assert!(!meter.can_rescue(start));
        let mut previous = meter.ping(start, true).unwrap();
        for tick in 1..=30 {
            let sent = start + HEARTBEAT * tick;
            let current = meter.ping(sent, true).unwrap();
            assert_eq!(current.len(), SIZES[0]);
            let received = sent + Duration::from_millis(200);
            assert!(!meter.pong(received, &previous));
            assert_eq!(meter.last_alive(), received);
            assert!(!meter.fresh(received));
            assert!(meter.can_rescue(received));
            assert_eq!(meter.last_ok(), start);
            previous = current;
        }
        let stale = meter.last_alive() + FRESH;
        meter.progress(stale);
        assert!(!meter.can_rescue(stale));
    }

    #[test]
    fn late_echo_requires_an_exact_unexpired_match_and_is_consumed_once() {
        let mut meter = Meter::default();
        let start = meter.last_alive();
        let first = meter.ping(start, false).unwrap();
        let second = meter.ping(start + HEARTBEAT, false).unwrap();
        let third = meter.ping(start + HEARTBEAT * 2, false).unwrap();
        let now = start + LATE_WINDOW;
        assert!(!meter.pong(now, &first));
        assert!(!meter.pong(now, &second[1..]));
        assert_eq!(meter.last_alive(), start);
        assert!(!meter.pong(now, &third));
        assert_eq!(meter.last_alive(), now);
        assert!(!meter.pong(now + HEARTBEAT, &third));
        assert_eq!(meter.last_alive(), now);
    }

    #[test]
    fn cumulative_progress_only_advances_liveness() {
        let mut meter = Meter::default();
        let start = meter.last_ok();
        let probe = meter.ping(start, false).unwrap();
        let received = start + Duration::from_millis(10);
        assert!(meter.pong(received, &probe));
        assert_eq!(meter.last_alive(), received);
        let ack = received + FRESH;
        meter.progress(ack);
        assert_eq!(meter.last_alive(), ack);
        assert_eq!(meter.last_ok(), received);
        assert!(!meter.fresh(ack));
    }

    #[test]
    fn require_advantage_including_jitter_and_loaded_delivery() {
        let start = Instant::now();
        let now = start + HEARTBEAT;
        let measured = |times| {
            let mut meter = Meter::default();
            sample(&mut meter, start, times);
            meter
        };
        let stable = measured([3, 3, 3, 8]);
        let jittery = measured([3, 3, 60, 8]);
        let slow = measured([50, 50, 50, 60]);
        assert!(stable.beats(&slow, now));
        assert!(stable.beats(&jittery, now));
        assert!(!jittery.beats(&stable, now));
        assert!(!stable.beats(&measured([3, 3, 3, 8]), now));
        assert!(!measured([1, 1, 1, 80]).beats(&slow, now));
    }

    #[test]
    fn completed_series_returns_to_heartbeats_without_refreshing_old_samples() {
        let start = Instant::now();
        let mut fast = Meter::default();
        let mut slow = Meter::default();
        sample(&mut fast, start, [1, 1, 1, 2]);
        sample(&mut slow, start, [40, 40, 40, 50]);
        assert!(fast.beats(&slow, start + HEARTBEAT));
        for meter in [&mut fast, &mut slow] {
            assert!(meter.ping(start + HEARTBEAT, true).is_none());
            let sent = start + HEARTBEAT * 2;
            let heartbeat = meter.ping(sent, true).unwrap();
            assert_eq!(heartbeat.len(), 16);
            assert!(meter.pong(sent, &heartbeat));
            assert!(meter.fresh(start + FRESH));
        }
        assert!(!fast.beats(&slow, start + FRESH));
    }

    #[test]
    fn recent_loss_blocks_even_a_complete_fast_retry() {
        let mut fast = Meter::default();
        let mut slow = Meter::default();
        let start = Instant::now();
        let lost = fast.ping(start, true).unwrap();
        let retry = start + HEARTBEAT;
        assert!(!fast.pong(retry, &lost));
        sample(&mut fast, retry, [1, 1, 1, 2]);
        sample(&mut slow, retry, [40, 40, 40, 50]);
        assert!(!fast.beats(&slow, retry + HEARTBEAT));
        let recovered = retry + FRESH;
        sample(&mut fast, recovered, [1, 1, 1, 2]);
        sample(&mut slow, recovered, [40, 40, 40, 50]);
        assert!(fast.beats(&slow, recovered + HEARTBEAT));
    }
}
