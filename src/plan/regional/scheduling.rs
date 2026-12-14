//! Decides when to collect and how much.
//!
//! A *taxation point* comes after a number of new nursery regions. Points alternate between partial
//! collections and global mark increments. Outside a global mark, increments are skipped (the
//! *intermission*).
//!
//! Times are in nanoseconds and sizes in bytes unless named otherwise.

use crate::policy::regionspace::REGION_BYTES;

/// GC overhead below which the nursery shrinks and above which it grows.
const OVERHEAD_MIN: f64 = 0.02;
const OVERHEAD_MAX: f64 = 0.05;
/// Weight of pause time in the combined overhead.
const PAUSE_OVERHEAD_WEIGHT: f64 = 0.5;
/// Nursery resize step while the heap can grow.
const NURSERY_STEP_FRACTION: f64 = 0.05;
const NURSERY_STEP_REGIONS: (usize, usize) = (2, 10);
/// Above this fraction of growth the heap counts as fully expanded.
const HEAP_EXPANDED: f64 = 0.9;
/// PGCs between nursery resizes with an expanded heap.
const PGCS_PER_NURSERY_CHANGE: usize = 16;
/// Minimum overhead gain for a new nursery size.
const NURSERY_IMPROVEMENT_FILTER: f64 = 0.975;
const NURSERY_SAMPLES: usize = 100;
/// Shortest pause the model predicts.
const MIN_PGC_MILLIS: f64 = 5.0;
/// A mark increment takes this fraction of a PGC, unless the mark would finish too late.
const INCREMENT_PGC_FRACTION: f64 = 1.0 / 3.0;
const MIN_INCREMENT_NANOS: u64 = 1_000_000;
/// Initial intermission.
const UNKNOWN_INTERMISSION: usize = usize::MAX;

/// Action of the next taxation point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Increment {
    /// A partial collection.
    Partial,
    /// Start, increment or end of a global mark.
    GlobalMark,
}

/// Heap size in regions.
#[derive(Clone, Copy, Debug)]
pub struct HeapShape {
    /// Size the trigger allows now.
    pub current: usize,
    /// Initial size.
    pub initial: usize,
    /// Maximum size.
    pub max: usize,
}

impl HeapShape {
    #[cfg(test)]
    pub fn fixed(regions: usize) -> Self {
        Self {
            current: regions,
            initial: regions,
            max: regions,
        }
    }

    /// Heap growth from initial to maximum size, 0 to 1.
    fn expanded(&self) -> f64 {
        let initial = self.initial.min(self.current);
        if self.current >= self.max || self.max <= initial {
            1.0
        } else {
            (self.current - initial) as f64 / (self.max - initial) as f64
        }
    }
}

/// Settings of a [`RegionalScheduler`].
#[derive(Clone, Copy, Debug)]
pub struct SchedulerConfig {
    pub nursery_min_percent: usize,
    pub nursery_max_percent: usize,
    /// Soft pause limit of a PGC.
    pub target_pause_millis: usize,
    /// GC threads.
    pub threads: usize,
}

fn average(old: f64, new: f64, old_weight: f64) -> f64 {
    old * old_weight + new * (1.0 - old_weight)
}

#[derive(Debug)]
pub struct RegionalScheduler {
    config: SchedulerConfig,
    heap: HeapShape,

    // Taxation
    taxation_index: usize,
    /// Mark points to skip before the next global mark.
    pub intermission: usize,
    /// Nursery regions until the next taxation point.
    pub threshold_regions: usize,
    pub next_increment: Increment,

    // Nursery
    //
    // Desired nursery size in regions.
    ideal_nursery: usize,
    /// Desired size limited by free regions.
    pub nursery_regions: usize,
    pub min_nursery: usize,
    pub max_nursery: usize,
    pgc_start_nanos: u64,
    avg_pgc_interval_nanos: f64,
    pgc_overhead: f64,
    avg_pgc_nanos: f64,
    recent_pgc_nanos: f64,
    /// Log base of the pause time model.
    pgc_time_factor: f64,
    pgcs_since_gmp: usize,
    /// A global mark ended since the last PGC.
    swept_since_pgc: bool,

    // Survivors and consumption
    //
    // Average survivor regions per PGC, including in-place bytes.
    pub avg_survivor_regions: f64,
    /// Survivor regions of the last PGC.
    pub last_survivor_regions: usize,
    /// Average nursery survival rate.
    nursery_survival_rate: f64,
    /// Free regions after the last GC.
    free_at_last_gc: usize,
    /// Average regions consumed per PGC. May be negative.
    pub consumption_rate: f64,
    /// Skip the next consumption sample.
    skip_consumption: bool,
    /// Pick defragmentation targets after the next PGC.
    pub first_pgc_after_gmp: bool,
    avg_bytes_copied: f64,
    avg_bytes_discarded: f64,
    /// A PGC ran out of survivor space during this mark.
    pub aborted_during_gmp: bool,

    // Defragmentation
    //
    // Bytes of newly max-age regions that can be merged.
    pub current_macro_defrag_work: usize,
    avg_macro_defrag_work: f64,
    /// Bytes to move per byte of free memory consumed.
    pub bytes_compacted_to_free_ratio: f64,
    /// Free memory reserved when predicting mark kickoff.
    pub kickoff_headroom_bytes: usize,
    /// Free memory outside nursery and survivors, estimated after a mark.
    pub free_tenure_bytes: usize,
    /// Regions defragmentation can recover.
    pub defragment_recoverable_regions: usize,

    // Global mark
    //
    // Average thread time to mark a byte.
    scan_nanos_per_byte: f64,
    /// Bytes scanned by the current mark.
    pub gmp_bytes_scanned: usize,
    /// Upper bound of live bytes after the last PGC.
    pub live_after_pgc: usize,
    live_before_sweep: usize,
    live_after_sweep: usize,
    /// Fraction of live set growth between marks that survives.
    occupancy_trend: f64,
    gmp_start_nanos: u64,
    previous_gmp_start_nanos: u64,
    gmp_pause_nanos: u64,
    gmp_concurrent_nanos: u64,
    gmp_work_nanos: f64,
    pgcs_per_gmp: usize,
}

impl RegionalScheduler {
    pub fn new(heap: HeapShape, config: SchedulerConfig, now_nanos: u64) -> Self {
        let mut s = Self {
            config,
            heap,
            taxation_index: 0,
            intermission: UNKNOWN_INTERMISSION,
            threshold_regions: 1,
            next_increment: Increment::Partial,
            ideal_nursery: 0,
            nursery_regions: 0,
            min_nursery: 0,
            max_nursery: 0,
            pgc_start_nanos: now_nanos,
            avg_pgc_interval_nanos: 0.0,
            pgc_overhead: OVERHEAD_MAX,
            avg_pgc_nanos: 0.0,
            recent_pgc_nanos: 0.0,
            pgc_time_factor: 1.0001,
            pgcs_since_gmp: 0,
            swept_since_pgc: false,
            avg_survivor_regions: 0.0,
            last_survivor_regions: 0,
            nursery_survival_rate: 1.0,
            free_at_last_gc: heap.current,
            consumption_rate: 0.0,
            skip_consumption: true,
            first_pgc_after_gmp: false,
            avg_bytes_copied: 0.0,
            avg_bytes_discarded: 0.0,
            aborted_during_gmp: false,
            current_macro_defrag_work: 0,
            avg_macro_defrag_work: 0.0,
            bytes_compacted_to_free_ratio: 0.0,
            kickoff_headroom_bytes: 0,
            free_tenure_bytes: 0,
            defragment_recoverable_regions: 0,
            scan_nanos_per_byte: 0.0,
            gmp_bytes_scanned: 0,
            live_after_pgc: 0,
            live_before_sweep: 0,
            live_after_sweep: 0,
            occupancy_trend: 1.0,
            gmp_start_nanos: 0,
            previous_gmp_start_nanos: 0,
            gmp_pause_nanos: 0,
            gmp_concurrent_nanos: 0,
            gmp_work_nanos: 0.0,
            pgcs_per_gmp: 1,
        };
        s.set_heap(heap);
        s.ideal_nursery = s.min_nursery;
        s.nursery_regions = s.min_nursery;
        s.avg_survivor_regions = 0.3 * s.min_nursery as f64;
        // 2% of the heap outside the nursery.
        s.kickoff_headroom_bytes =
            heap.current.saturating_sub(s.min_nursery) * REGION_BYTES * 2 / 100;
        s.advance_taxation();
        s
    }

    /// Size the nursery from the current heap. With a growing heap, a nursery sized from the
    /// maximum never fills, so no PGC would run.
    pub fn set_heap(&mut self, heap: HeapShape) {
        self.heap = heap;
        self.min_nursery = usize::max(2, heap.current * self.config.nursery_min_percent / 100);
        self.max_nursery = usize::max(
            self.min_nursery,
            heap.current * self.config.nursery_max_percent / 100,
        );
    }

    // Taxation

    /// Picks the next taxation point.
    pub fn advance_taxation(&mut self) {
        // A mark point sits halfway between two PGC points.
        let half = self.nursery_regions as f64 / 2.0;
        let mut distance = 0.0;
        loop {
            let global = self.taxation_index % 2 == 0;
            self.taxation_index += 1;
            distance += half;
            if global && self.intermission > 0 {
                self.intermission = match self.intermission {
                    UNKNOWN_INTERMISSION => UNKNOWN_INTERMISSION,
                    n => n - 1,
                };
                continue;
            }
            self.next_increment = if global {
                Increment::GlobalMark
            } else {
                Increment::Partial
            };
            break;
        }
        self.threshold_regions = usize::max(1, distance as usize);
    }

    /// Restarts taxation after a global GC.
    pub fn restart_taxation(&mut self) {
        self.taxation_index = 0;
        self.advance_taxation();
    }

    /// Starts a global mark at the next mark point.
    #[cfg(test)]
    pub fn request_global_mark(&mut self) {
        self.intermission = 0;
    }

    // Partial collections
    pub fn on_pgc_start(&mut self, now_nanos: u64) {
        let interval = now_nanos.saturating_sub(self.pgc_start_nanos) as f64;
        self.pgc_start_nanos = now_nanos;
        self.avg_pgc_interval_nanos = if self.avg_pgc_interval_nanos == 0.0 {
            interval
        } else {
            average(self.avg_pgc_interval_nanos, interval, 0.5)
        };
        if self.avg_pgc_interval_nanos > 0.0 && self.avg_pgc_nanos > 0.0 {
            let recent = f64::min(1.0, self.avg_pgc_nanos / self.avg_pgc_interval_nanos);
            self.pgc_overhead = average(self.pgc_overhead, recent, 0.5);
        }
    }

    /// Updates statistics and resizes the nursery. `live` is an upper bound of live bytes.
    pub fn on_pgc_end(
        &mut self,
        pgc_nanos: u64,
        pgc: &PgcResult,
        free_regions: usize,
        live: usize,
        gmp_active: bool,
    ) {
        self.recent_pgc_nanos = pgc_nanos as f64;
        self.avg_pgc_nanos = if self.avg_pgc_nanos == 0.0 {
            pgc_nanos as f64
        } else {
            average(self.avg_pgc_nanos, pgc_nanos as f64, 0.5)
        };
        self.live_after_pgc = live;
        self.avg_bytes_copied = average(self.avg_bytes_copied, pgc.bytes_copied as f64, 0.5);
        self.avg_bytes_discarded =
            average(self.avg_bytes_discarded, pgc.bytes_discarded as f64, 0.5);
        let survivor_regions = pgc.survivor_regions + pgc.in_place_bytes.div_ceil(REGION_BYTES);
        self.avg_survivor_regions =
            average(self.avg_survivor_regions, survivor_regions as f64, 0.5);
        self.last_survivor_regions = survivor_regions;
        if pgc.nursery_regions > 0 {
            let rate =
                pgc.nursery_survived_bytes as f64 / (pgc.nursery_regions * REGION_BYTES) as f64;
            self.nursery_survival_rate = average(self.nursery_survival_rate, rate.min(1.0), 0.5);
        }
        if pgc.aborted && gmp_active {
            self.aborted_during_gmp = true;
        }
        self.free_at_last_gc = free_regions;
        if !self.skip_consumption {
            let consumed = pgc.survivor_regions as f64 - pgc.non_nursery_evacuated as f64;
            self.consumption_rate = average(self.consumption_rate, consumed, 0.8);
        }
        self.skip_consumption = false;
        self.pgcs_since_gmp += 1;
        self.resize_nursery();
        self.limit_nursery(free_regions);
        let work = std::mem::take(&mut self.current_macro_defrag_work);
        self.avg_macro_defrag_work = average(self.avg_macro_defrag_work, work as f64, 0.8);
        self.update_pgc_time_model();
    }

    /// Leave room for the copy reserve.
    fn limit_nursery(&mut self, free_regions: usize) {
        let cap = free_regions.saturating_sub(self.copy_reserve_regions());
        self.nursery_regions = self.ideal_nursery.min(usize::max(cap, 1));
    }

    /// CPU overhead equivalent of a pause. Near and above the target pause time it asks for a
    /// smaller nursery.
    fn pause_overhead(&self, pause_millis: f64, overhead: f64, expanded: bool) -> f64 {
        let min = OVERHEAD_MIN * 100.0;
        let max = OVERHEAD_MAX * 100.0;
        let target = self.config.target_pause_millis as f64;
        let mapped = if expanded {
            let middle = (min + max) / 2.0;
            if pause_millis <= target {
                middle
            } else {
                f64::min(100.0, 1.0156f64.powf(pause_millis - target) + middle - 1.0)
            }
        } else {
            // Minimum overhead at the target, maximum 20 ms above it.
            let slope = (min - max) / 20.0;
            f64::min(
                slope * pause_millis + (min - slope * target),
                overhead * 100.0,
            )
        };
        mapped / 100.0
    }

    fn combined_overhead(&self, pause_millis: f64, overhead: f64, expanded: bool) -> f64 {
        average(
            self.pause_overhead(pause_millis, overhead, expanded),
            overhead,
            PAUSE_OVERHEAD_WEIGHT,
        )
    }

    /// Nursery size change that steers overhead into the target band while the heap can grow.
    fn nursery_change_for_growing_heap(&self) -> isize {
        let step = ((NURSERY_STEP_FRACTION * self.ideal_nursery as f64).ceil() as usize)
            .clamp(NURSERY_STEP_REGIONS.0, NURSERY_STEP_REGIONS.1) as isize;
        let overhead =
            self.combined_overhead(self.recent_pgc_nanos / 1e6, self.pgc_overhead, false);
        if overhead < OVERHEAD_MIN {
            -step
        } else if overhead > OVERHEAD_MAX {
            step
        } else {
            0
        }
    }

    fn predicted_pgc_millis(&self, nursery: f64, change: f64) -> f64 {
        let ratio = ((nursery + change) / 1e9 + 1.0) / (nursery / 1e9 + 1.0);
        let delta = ratio.ln() / self.pgc_time_factor.ln();
        f64::max(self.avg_pgc_nanos / 1e6 + delta, MIN_PGC_MILLIS)
    }

    fn update_pgc_time_model(&mut self) {
        let x1 = REGION_BYTES as f64 / 1e9;
        let x2 = (self.nursery_regions * REGION_BYTES) as f64 / 1e9;
        let y2 = self.avg_pgc_nanos / 1e6;
        if x1 < x2 && MIN_PGC_MILLIS < y2 {
            self.pgc_time_factor = ((x1 + 1.0) / (x2 + 1.0)).powf(1.0 / (MIN_PGC_MILLIS - y2));
        }
    }

    /// With a full-size heap, a bigger nursery means more global marks. Returns the change with the
    /// best predicted overhead.
    fn nursery_change_for_expanded_heap(&self) -> isize {
        if self.pgcs_since_gmp == 0 || self.avg_pgc_interval_nanos == 0.0 {
            return 0;
        }
        let nursery = (self.ideal_nursery * REGION_BYTES) as f64;
        let pgc = self.avg_pgc_nanos;
        let interval = f64::max(0.0, self.avg_pgc_interval_nanos - pgc);
        let tenure = if self.gmp_work_nanos == 0.0 {
            let heap = (self.heap.current * REGION_BYTES) as f64;
            heap - nursery
                - self.live_after_pgc as f64
                - self.avg_survivor_regions * REGION_BYTES as f64
        } else {
            self.free_tenure_bytes as f64
        };
        let tenure = f64::max(1.0, tenure * 0.75);
        let gmp = if self.gmp_work_nanos == 0.0 {
            // Assume marks are expensive until one is measured.
            20.0 * pgc
        } else {
            self.gmp_work_nanos
        };
        let overhead = |change: f64| {
            let collections = self.pgcs_per_gmp as f64 * (tenure - change) / tenure;
            let between = interval * (nursery + change) / nursery;
            let pause_millis = self.predicted_pgc_millis(nursery, change);
            let pause = pause_millis * 1e6;
            let active = gmp + pause * collections;
            let total = gmp + (pause + between) * collections;
            let cpu = if total > 0.0 { active / total } else { 0.0 };
            (pause_millis, cpu)
        };
        let (_, cpu) = overhead(0.0);
        let current = self.combined_overhead(pgc / 1e6, cpu, true);
        let (mut best, mut best_change) = (current, 0.0);
        let step = (tenure + nursery) / NURSERY_SAMPLES as f64;
        for i in 0..NURSERY_SAMPLES {
            let change = tenure - step * i as f64;
            let (pause_millis, cpu) = overhead(change);
            let predicted = self.combined_overhead(pause_millis, cpu, true);
            if predicted < best && predicted < current * NURSERY_IMPROVEMENT_FILTER {
                (best, best_change) = (predicted, change);
            }
        }
        (best_change / REGION_BYTES as f64) as isize
    }

    /// Resizes the nursery after a PGC, blending both rules by heap growth.
    fn resize_nursery(&mut self) {
        let above = f64::max(0.0, self.heap.expanded() - HEAP_EXPANDED);
        let swept = std::mem::take(&mut self.swept_since_pgc);
        let change = if above == 0.0 {
            self.nursery_change_for_growing_heap() as f64
        } else if swept || self.pgcs_since_gmp % PGCS_PER_NURSERY_CHANGE == 0 {
            let speed = if swept { 0.5 } else { 0.25 };
            let expanded = self.nursery_change_for_expanded_heap() as f64 * speed;
            let growing = self.nursery_change_for_growing_heap() as f64;
            average(growing, expanded, 1.0 - above / (1.0 - HEAP_EXPANDED))
        } else {
            0.0
        };
        self.ideal_nursery = (self.ideal_nursery as isize + change as isize)
            .clamp(self.min_nursery as isize, self.max_nursery as isize)
            as usize;
    }

    /// Regions reserved for copying. 25% over the survivor count plus one, at most half of the free
    /// regions. A larger reserve on a full heap would cause endless GCs.
    pub fn copy_reserve_regions(&self) -> usize {
        let s = f64::max(self.avg_survivor_regions, self.last_survivor_regions as f64);
        let want = (s * 1.25).ceil() as usize + 1;
        want.min(usize::max(1, self.free_at_last_gc / 2))
    }

    /// Nursery regions to mark in place to avoid running out of survivor space. Used after an abort
    /// when free regions are short.
    pub fn nursery_regions_to_mark_in_place(&self, free_regions: usize) -> usize {
        let short = self.avg_survivor_regions - free_regions as f64;
        if !(self.aborted_during_gmp || self.first_pgc_after_gmp) || short <= 0.0 {
            0
        } else if self.nursery_survival_rate > 0.0 {
            (short / self.nursery_survival_rate) as usize
        } else {
            self.nursery_regions
        }
    }

    /// Unused fraction of copy destinations, and the emptiness worth defragmenting.
    pub fn avg_copy_forward_emptiness(&self) -> f64 {
        let total = self.avg_bytes_copied + self.avg_bytes_discarded;
        if total > 0.0 {
            self.avg_bytes_discarded / total
        } else {
            0.0
        }
    }

    /// Bytes wasted per byte copied.
    pub fn bytes_discarded_per_byte_copied(&self) -> f64 {
        if self.avg_bytes_copied > 0.0 {
            self.avg_bytes_discarded / self.avg_bytes_copied
        } else {
            0.0
        }
    }

    /// Bytes per PGC to move out of old regions to keep up with consumption.
    pub fn desired_compact_work(&self) -> usize {
        (self.bytes_compacted_to_free_ratio
            * f64::max(0.0, self.consumption_rate)
            * REGION_BYTES as f64) as usize
            + self.avg_macro_defrag_work as usize
    }

    /// PGCs until free memory runs out, or `None` if it isn't shrinking.
    pub fn pgcs_remaining(&self) -> Option<usize> {
        if self.consumption_rate <= 0.0 {
            return None;
        }
        let have = (self.free_at_last_gc + self.defragment_recoverable_regions) as f64;
        let need = self.ideal_nursery as f64 + self.avg_survivor_regions;
        Some(if have > need {
            ((have - need) / self.consumption_rate) as usize
        } else {
            0
        })
    }

    /// Bytes the next mark must scan.
    fn estimated_bytes_to_scan(&self) -> f64 {
        let live = self.live_after_pgc as f64;
        let growth = f64::max(0.0, live - self.live_after_sweep as f64);
        live - growth * (1.0 - f64::max(0.0, self.occupancy_trend))
    }

    fn remaining_scan_nanos(&self) -> f64 {
        let remaining = f64::max(
            0.0,
            self.estimated_bytes_to_scan() - self.gmp_bytes_scanned as f64,
        );
        remaining * self.scan_nanos_per_byte / self.config.threads as f64
    }

    /// Pause budget of the next increment, or `None` if the mark must finish now.
    pub fn increment_nanos(&self) -> Option<u64> {
        let remaining = self.pgcs_remaining();
        if remaining == Some(0) {
            return None;
        }
        let desired = u64::max(
            (self.avg_pgc_nanos * INCREMENT_PGC_FRACTION) as u64,
            MIN_INCREMENT_NANOS,
        );
        let needed = remaining.map_or(0, |n| (self.remaining_scan_nanos() / n as f64) as u64);
        Some(u64::max(desired, needed))
    }

    /// Bytes to mark concurrently before the next mark point.
    pub fn bytes_for_next_increment(&self) -> usize {
        match self.increment_nanos() {
            Some(nanos) if self.scan_nanos_per_byte > 0.0 => usize::max(
                REGION_BYTES,
                (nanos as f64 / self.scan_nanos_per_byte * self.config.threads as f64) as usize,
            ),
            _ => usize::MAX,
        }
    }

    /// Records marking work.
    pub fn on_marking_done(&mut self, bytes: usize, thread_nanos: u64, concurrent: bool) {
        self.gmp_bytes_scanned = self.gmp_bytes_scanned.saturating_add(bytes);
        if concurrent {
            self.gmp_concurrent_nanos += thread_nanos;
        }
        if bytes > 0 && thread_nanos > 0 {
            let rate = thread_nanos as f64 / bytes as f64;
            self.scan_nanos_per_byte = if self.scan_nanos_per_byte == 0.0 {
                rate
            } else {
                average(self.scan_nanos_per_byte, rate, 0.5)
            };
        }
    }

    /// Estimates mark points left before a global mark must start. Call after a PGC.
    pub fn update_intermission(&mut self) {
        if self.intermission == 0 {
            return;
        }
        let Some(remaining) = self.pgcs_remaining() else {
            self.intermission = UNKNOWN_INTERMISSION;
            return;
        };
        let increment = self.increment_nanos().unwrap_or(u64::MAX) as f64;
        let scan =
            self.estimated_bytes_to_scan() * self.scan_nanos_per_byte / self.config.threads as f64;
        // One more to end the mark.
        let required = (scan / increment).ceil() as usize + 1;
        let headroom =
            (self.kickoff_headroom_bytes as f64 / REGION_BYTES as f64 / self.consumption_rate)
                .ceil() as usize;
        self.intermission = remaining.saturating_sub(required.saturating_add(headroom));
    }

    pub fn on_gmp_start(&mut self, now_nanos: u64) {
        let interval = now_nanos.saturating_sub(self.previous_gmp_start_nanos) as f64;
        // Last mark's work over the time between marks.
        let work = (self.gmp_pause_nanos + self.gmp_concurrent_nanos) as f64;
        if self.previous_gmp_start_nanos != 0 && work > 0.0 && work < interval {
            self.gmp_work_nanos = work;
        } else if self.gmp_work_nanos == 0.0 {
            self.gmp_work_nanos = 5.0 * self.avg_pgc_nanos;
        }
        self.previous_gmp_start_nanos = self.gmp_start_nanos;
        self.gmp_start_nanos = now_nanos;
        self.gmp_pause_nanos = 0;
        self.gmp_concurrent_nanos = 0;
        self.gmp_bytes_scanned = 0;
        self.intermission = 0;
    }

    /// A global mark pause ended.
    pub fn on_gmp_pause(&mut self, nanos: u64) {
        self.gmp_pause_nanos += nanos;
    }

    pub fn on_gmp_end(&mut self) {
        self.live_before_sweep = self.live_after_pgc;
        self.pgcs_per_gmp = usize::max(1, self.pgcs_since_gmp);
        self.pgcs_since_gmp = 0;
        self.intermission = UNKNOWN_INTERMISSION;
        self.skip_consumption = true;
        self.first_pgc_after_gmp = true;
        self.swept_since_pgc = true;
        self.aborted_during_gmp = false;
    }

    /// After the first PGC following a mark, measures how much dead data stayed dead.
    pub fn update_occupancy_trend(&mut self) {
        let previous = self.live_after_sweep;
        self.live_after_sweep = self.live_after_pgc;
        let grown = self.live_before_sweep as f64 - previous as f64;
        self.occupancy_trend = if grown != 0.0 {
            (self.live_after_sweep as f64 - previous as f64) / grown
        } else {
            1.0
        };
    }

    /// Nothing to compact after a global GC.
    pub fn on_global_gc_end(&mut self, free_regions: usize, live: usize) {
        self.bytes_compacted_to_free_ratio = 0.0;
        self.skip_consumption = true;
        self.first_pgc_after_gmp = false;
        self.aborted_during_gmp = false;
        self.intermission = UNKNOWN_INTERMISSION;
        self.free_at_last_gc = free_regions;
        self.live_after_pgc = live;
        self.limit_nursery(free_regions);
        self.restart_taxation();
    }
}

/// Result of a PGC for [`RegionalScheduler::on_pgc_end`].
#[derive(Debug, Default)]
pub struct PgcResult {
    pub survivor_regions: usize,
    pub in_place_bytes: usize,
    pub non_nursery_evacuated: usize,
    pub bytes_copied: usize,
    pub bytes_discarded: usize,
    /// Nursery regions collected and their surviving bytes.
    pub nursery_regions: usize,
    pub nursery_survived_bytes: usize,
    pub aborted: bool,
}
