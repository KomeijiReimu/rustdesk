use std::time::Duration;

pub const SIZES: [usize; 4] = [128, 128, 128, 16 * 1024];
pub type Samples = [Duration; SIZES.len()];

pub fn prefer_candidate(current: Samples, candidate: Samples) -> bool {
    // Give typical interactive latency half the weight, variation and a full
    // loaded round trip a quarter each. All times include local send queueing.
    let summarize = |[a, b, c, loaded]: Samples| {
        let mut small = [a, b, c];
        small.sort_unstable();
        let median = small[1];
        let jitter = small[2] - small[0];
        (median, loaded, (median * 2 + jitter + loaded) / 4)
    };
    let (rtt, loaded, score) = summarize(current);
    let (new_rtt, new_loaded, new_score) = summarize(candidate);
    let margin = |time: Duration| (time / 5).max(Duration::from_micros(500));
    new_score + margin(score) < score
        && new_rtt <= rtt + margin(rtt)
        && new_loaded <= loaded + margin(loaded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(us: [u64; 4]) -> Samples {
        us.map(Duration::from_micros)
    }

    #[test]
    fn keep_close_results_and_reject_loaded_regression() {
        let current = samples([1000, 1200, 1100, 5000]);
        assert!(!prefer_candidate(current, current));
        assert!(!prefer_candidate(current, samples([900, 1000, 900, 4600])));
        assert!(!prefer_candidate(
            samples([8000, 7000, 7500, 9000]),
            samples([900, 1000, 950, 13000])
        ));
    }

    #[test]
    fn compare_latency_variation_and_delivery() {
        let fast = samples([900, 1000, 1100, 4000]);
        for slow in [
            samples([50000, 52000, 51000, 60000]),
            samples([900, 1000, 9000, 4000]),
            samples([900, 1000, 1100, 18000]),
        ] {
            assert!(prefer_candidate(slow, fast));
            assert!(!prefer_candidate(fast, slow));
        }
    }
}
