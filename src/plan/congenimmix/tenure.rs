//! Scavenge statistics, the tenure mask, survivor tilt and nursery sizing.

use std::cell::RefCell;

/// Objects this old are always tenured.
pub const MAX_AGE: u8 = 14;
pub const AGE_BUCKETS: usize = 16;
pub const FLIP_HISTORY_SIZE: usize = 16;

/// Bytes copied in one scavenge, bucketed by new age.
#[derive(Default, Clone, Copy, Debug)]
pub struct AgeHistogram {
    pub flip: [usize; AGE_BUCKETS],
    pub tenure: [usize; AGE_BUCKETS],
    pub failed_flip_bytes: usize,
    pub failed_flip_count: usize,
    pub failed_tenure_bytes: usize,
    pub failed_tenure_count: usize,
    pub failed_tenure_largest: usize,
}

impl AgeHistogram {
    pub fn merge(&mut self, o: &AgeHistogram) {
        for i in 0..AGE_BUCKETS {
            self.flip[i] += o.flip[i];
            self.tenure[i] += o.tenure[i];
        }
        self.failed_flip_bytes += o.failed_flip_bytes;
        self.failed_flip_count += o.failed_flip_count;
        self.failed_tenure_bytes += o.failed_tenure_bytes;
        self.failed_tenure_count += o.failed_tenure_count;
        self.failed_tenure_largest = self.failed_tenure_largest.max(o.failed_tenure_largest);
    }
    pub fn total_flip(&self) -> usize {
        self.flip.iter().sum()
    }
    pub fn total_tenure(&self) -> usize {
        self.tenure.iter().sum()
    }
}

/// Where a copy went, relative to what the tenure mask asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CopyOutcome {
    Flip,
    Tenure,
    /// Asked to flip, but the survivor space was full, so tenured.
    FailedFlip,
    /// Asked to tenure, but the tenure space was full, so flipped.
    FailedTenure,
}

thread_local! {
    pub static WORKER_AGE_STATS: RefCell<AgeHistogram> = RefCell::new(AgeHistogram::default());
}

#[inline(always)]
pub fn record_copy(old_age: u8, bytes: usize, outcome: CopyOutcome) {
    let bucket = usize::min(old_age as usize + 1, AGE_BUCKETS - 1);
    WORKER_AGE_STATS.with(|s| {
        let mut s = s.borrow_mut();
        match outcome {
            CopyOutcome::Flip => s.flip[bucket] += bytes,
            CopyOutcome::Tenure => s.tenure[bucket] += bytes,
            CopyOutcome::FailedFlip => {
                s.tenure[bucket] += bytes;
                s.failed_flip_bytes += bytes;
                s.failed_flip_count += 1;
            }
            CopyOutcome::FailedTenure => {
                s.flip[bucket] += bytes;
                s.failed_tenure_bytes += bytes;
                s.failed_tenure_count += 1;
                s.failed_tenure_largest = s.failed_tenure_largest.max(bytes);
            }
        }
    });
}

/// `weight` is the share of the old average.
#[inline]
fn weighted_average(avg: f64, x: f64, weight: f64) -> f64 {
    avg * weight + x * (1.0 - weight)
}

#[derive(Clone, Copy, Debug)]
pub struct TenureConfig {
    pub strategy_fixed: bool,
    pub fixed_age: u8,
    pub strategy_adaptive: bool,
    pub strategy_lookback: bool,
    pub strategy_history: bool,
    pub survival_threshold: f64,
    pub tilt: bool,
    pub survivor_min: f64,
    pub survivor_max: f64,
    pub tilt_max_change: f64,
    pub gc_threads: usize,
    pub dnss: bool,
}

const DNSS_RATIO_MAX: f64 = 0.05;
const DNSS_RATIO_MIN: f64 = 0.01;
const DNSS_WEIGHT_INC_SMALL: f64 = 0.2;
const DNSS_WEIGHT_INC_MEDIUM: f64 = 0.35;
const DNSS_WEIGHT_INC_LARGE: f64 = 0.5;
const DNSS_WEIGHT_DEC: f64 = 0.05;
const DNSS_MAX_EXPANSION: f64 = 1.0;
const DNSS_MAX_CONTRACTION: f64 = 0.5;

#[derive(Debug)]
pub struct TenurePolicy {
    pub config: TenureConfig,
    pub adaptive_age: u8,
    pub current: AgeHistogram,
    /// `history[0]` is the last completed scavenge.
    history: Vec<AgeHistogram>,
    prev_flip_bytes: f64,
    tilted_avg: f64,
    tilted_avg_delta: f64,
    pub survivor_ratio: f64,
    pub avg_tenure_bytes: f64,
    pub avg_tenure_bytes_deviation: f64,
    pub avg_initial_free: f64,
    avg_scavenge_time_ratio: f64,
    pub scavenges: usize,
}

impl TenurePolicy {
    /// An `initial_age` of 0 computes `9 - floor_log2(nursery / 256KiB)`, at least 1.
    pub fn new(config: TenureConfig, initial_age: usize, nursery_bytes: usize) -> Self {
        let adaptive_age = if initial_age != 0 {
            initial_age as u8
        } else {
            let units = usize::max(nursery_bytes / (256 * 1024), 1);
            let log = (usize::BITS - 1 - units.leading_zeros()) as i64;
            i64::max(9 - log, 1) as u8
        };
        let half = (nursery_bytes / 2) as f64;
        Self {
            config,
            adaptive_age: u8::min(adaptive_age, MAX_AGE),
            current: AgeHistogram::default(),
            history: vec![AgeHistogram::default(); FLIP_HISTORY_SIZE],
            prev_flip_bytes: half,
            tilted_avg: half,
            tilted_avg_delta: half,
            survivor_ratio: config.survivor_max,
            avg_tenure_bytes: 0.0,
            avg_tenure_bytes_deviation: 0.0,
            avg_initial_free: 0.0,
            avg_scavenge_time_ratio: 0.0,
            scavenges: 0,
        }
    }

    /// `lookback` 1 is the last scavenge.
    fn hist(&self, lookback: usize) -> &AgeHistogram {
        &self.history[lookback - 1]
    }

    fn mask_fixed(age: u8) -> u16 {
        let mut mask = 0;
        for a in age..=MAX_AGE {
            mask |= 1 << a;
        }
        mask
    }

    /// Tenure ages whose survival held up over the history.
    fn mask_lookback(&self, threshold: f64) -> u16 {
        let sizes: Vec<f64> = (1..FLIP_HISTORY_SIZE)
            .map(|i| (self.hist(i).flip[1] + self.hist(i).tenure[1]) as f64)
            .filter(|&s| s > 0.0)
            .collect();
        let count = sizes.len() as f64;
        let (avg, sd) = if sizes.is_empty() {
            (0.0, 0.0)
        } else {
            let avg = sizes.iter().sum::<f64>() / count;
            let sq: f64 = sizes.iter().map(|s| (s - avg) * (s - avg)).sum();
            (avg, (sq / count).sqrt())
        };
        let normalized = f64::max(0.0, avg - sd) as usize;
        let mut mask = 0u16;
        for age in 0..=(MAX_AGE as usize + 1) {
            let current = self.hist(1).flip[age];
            let max_lookback = FLIP_HISTORY_SIZE - 1;
            let mut required = 1;
            let mut min_bytes = normalized;
            while required < max_lookback && current < min_bytes {
                required += 1;
                min_bytes /= 2;
            }
            let mut tenure = true;
            if required >= age {
                tenure = false;
            } else {
                for lb in 1..=required {
                    let cur_flip = self.hist(lb).flip[age - lb + 1];
                    let cur_total = cur_flip + self.hist(lb).tenure[age - lb + 1];
                    let prev_flip = self.hist(lb + 1).flip[age - lb];
                    if prev_flip != 0
                        && (cur_flip == 0 || (cur_total as f64 / prev_flip as f64) < threshold)
                    {
                        tenure = false;
                        break;
                    }
                }
            }
            if tenure && age < 16 {
                mask |= 1 << age;
            }
        }
        mask
    }

    /// Tenure ages that survived every scavenge in the history.
    fn mask_history(&self, threshold: f64) -> u16 {
        let mut mask = 0u16;
        for age in 0..MAX_AGE as usize {
            let mut tenure = true;
            for lb in 1..FLIP_HISTORY_SIZE - 1 {
                let cur = self.hist(lb + 1).flip[age];
                let next = self.hist(lb).flip[age + 1] + self.hist(lb).tenure[age + 1];
                if cur == 0 || (next as f64 / cur as f64) < threshold {
                    tenure = false;
                    break;
                }
            }
            if tenure {
                mask |= 1 << age;
            }
        }
        mask
    }

    /// A set bit `a` means age `a` is tenured.
    pub fn tenure_mask(&self) -> u16 {
        let c = &self.config;
        let mut mask: u16 = 1 << MAX_AGE;
        if c.strategy_fixed {
            mask |= Self::mask_fixed(c.fixed_age);
        }
        if c.strategy_adaptive {
            mask |= Self::mask_fixed(self.adaptive_age);
        }
        if c.strategy_lookback {
            mask |= self.mask_lookback(c.survival_threshold);
        }
        if c.strategy_history {
            mask |= self.mask_history(c.survival_threshold);
        }
        mask
    }

    fn tilt(&mut self, nursery_bytes: usize) {
        if !self.config.tilt || nursery_bytes == 0 {
            return;
        }
        let flip = (self.current.total_flip() + self.current.failed_flip_bytes) as f64;
        let delta = (flip - self.prev_flip_bytes).abs();
        self.prev_flip_bytes = flip;
        let weight = if self.current.failed_flip_count != 0 {
            0.0
        } else if flip > self.tilted_avg {
            0.2
        } else {
            0.8
        };
        self.tilted_avg = weighted_average(self.tilted_avg, flip, weight);
        self.tilted_avg_delta = weighted_average(self.tilted_avg_delta, delta, weight);
        let desired = (self.tilted_avg + self.tilted_avg_delta)
            * (1.04 + self.config.gc_threads as f64 / 100.0);
        let mut ratio = (desired / nursery_bytes as f64)
            .clamp(self.config.survivor_min, self.config.survivor_max);
        ratio = f64::max(ratio, self.survivor_ratio - self.config.tilt_max_change);
        self.survivor_ratio = ratio;
    }

    /// `nursery_bytes` is allocate plus survivor space. `survivor_bytes` survived.
    pub fn on_scavenge_end(&mut self, nursery_bytes: usize, survivor_bytes: usize) {
        self.tilt(nursery_bytes);
        let allocate_bytes = (nursery_bytes as f64 * (1.0 - self.survivor_ratio)) as usize;
        let flip = self.current.total_flip();
        let tenure = self.current.total_tenure() as f64;

        // Adapt the tenure age against the post-tilt allocate size.
        let scale = allocate_bytes / 100;
        if flip < 10 * scale && self.adaptive_age < MAX_AGE {
            self.adaptive_age += 1;
        } else if flip > 30 * scale && self.adaptive_age > 1 {
            self.adaptive_age -= 1;
        }

        let initial_free = allocate_bytes.saturating_sub(survivor_bytes) as f64;
        if self.scavenges == 0 {
            self.avg_initial_free = initial_free;
            self.avg_tenure_bytes = flip as f64 / 2.0;
        } else {
            self.avg_initial_free = weighted_average(self.avg_initial_free, initial_free, 0.8);
            self.avg_tenure_bytes = weighted_average(self.avg_tenure_bytes, tenure, 0.9);
            let dev = (tenure - self.avg_tenure_bytes).abs();
            self.avg_tenure_bytes_deviation =
                weighted_average(self.avg_tenure_bytes_deviation, dev, 0.9);
        }
        self.scavenges += 1;
        self.history.rotate_right(1);
        self.history[0] = std::mem::take(&mut self.current);
    }

    pub fn last(&self) -> &AgeHistogram {
        self.hist(1)
    }

    /// Average promotion plus twice its deviation.
    pub fn expected_promotion_bytes(&self) -> usize {
        (self.avg_tenure_bytes + 2.0 * self.avg_tenure_bytes_deviation) as usize
    }

    pub fn resize_nursery(
        &mut self,
        nursery: usize,
        min: usize,
        max: usize,
        scavenge_us: u64,
        interval_us: u64,
    ) -> usize {
        if !self.config.dnss || self.scavenges <= 1 || scavenge_us == 0 || interval_us == 0 {
            return nursery;
        }
        let expected = (DNSS_RATIO_MAX + DNSS_RATIO_MIN) / 2.0;
        let ratio = scavenge_us as f64 / interval_us as f64;
        let weight = if ratio > self.avg_scavenge_time_ratio {
            if ratio > expected {
                if ratio > DNSS_RATIO_MAX {
                    DNSS_WEIGHT_INC_LARGE
                } else {
                    DNSS_WEIGHT_INC_MEDIUM
                }
            } else {
                DNSS_WEIGHT_INC_SMALL
            }
        } else {
            DNSS_WEIGHT_DEC
        };
        self.avg_scavenge_time_ratio =
            ratio * weight + self.avg_scavenge_time_ratio * (1.0 - weight);
        if self.avg_scavenge_time_ratio > DNSS_RATIO_MAX && nursery < max {
            let factor =
                (self.avg_scavenge_time_ratio - expected / 2.0).clamp(0.0, DNSS_MAX_EXPANSION);
            self.avg_scavenge_time_ratio -= factor;
            return usize::min(max, nursery + (nursery as f64 * factor) as usize);
        }
        if self.avg_scavenge_time_ratio < DNSS_RATIO_MIN && nursery > min {
            let factor = (f64::min(DNSS_RATIO_MIN * 2.0, expected) - self.avg_scavenge_time_ratio)
                .clamp(0.0, DNSS_MAX_CONTRACTION);
            self.avg_scavenge_time_ratio += factor;
            return usize::max(min, nursery - (nursery as f64 * factor) as usize);
        }
        nursery
    }
}
