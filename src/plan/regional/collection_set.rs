//! PGC collection-set selection.

use crate::policy::regionspace::{flags, Region, RegionState, PROJECTED_UNINIT};
use crate::util::linear_scan::Region as RegionTrait;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug)]
pub struct CsConfig {
    pub young_max_age: u8,
    pub max_age: u8,
    pub dcss_budget_percent: usize,
    pub core_sampling_percent: usize,
    pub fragmentation_target_percent: usize,
}

/// Survival rate of regions of one age (a compact group).
#[derive(Clone, Debug)]
pub struct GroupStats {
    pub historical_survival: f64,
    pub weighted_survival: f64,
    pub projected_survival: f64,
    measured_cs: usize,
    measured_group: usize,
    projected_cs: usize,
    projected_prev_cs: usize,
    projected_group: usize,
}

impl Default for GroupStats {
    fn default() -> Self {
        Self {
            historical_survival: 1.0,
            weighted_survival: 1.0,
            projected_survival: 1.0,
            measured_cs: 0,
            measured_group: 0,
            projected_cs: 0,
            projected_prev_cs: 0,
            projected_group: 0,
        }
    }
}

pub struct CompactGroups {
    pub groups: Vec<GroupStats>,
    /// Projected live bytes before this PGC decayed them.
    prev: HashMap<Region, usize>,
}

impl CompactGroups {
    pub fn new(max_age: u8) -> Self {
        Self {
            groups: vec![GroupStats::default(); max_age as usize + 1],
            prev: HashMap::new(),
        }
    }

    /// Resets per-PGC counters and decays projected live bytes. Runs before selection.
    pub fn before_collect(&mut self, regions: &[Region]) {
        for g in self.groups.iter_mut() {
            g.measured_cs = 0;
            g.measured_group = 0;
            g.projected_cs = 0;
            g.projected_prev_cs = 0;
            g.projected_group = 0;
        }
        self.prev.clear();
        for r in regions {
            if r.projected_live_bytes() == PROJECTED_UNINIT {
                r.set_projected_live_bytes(r.measured_live_bytes());
            }
            let p = r.projected_live_bytes();
            self.prev.insert(*r, p);
            let rate = self.groups[r.age() as usize].projected_survival;
            r.set_projected_live_bytes((p as f64 * rate) as usize);
        }
    }

    /// Runs after selection, once `IN_CS` is set.
    pub fn before_copy_forward(&mut self, regions: &[Region]) {
        for r in regions {
            let g = &mut self.groups[r.age() as usize];
            let measured = r.measured_live_bytes();
            let projected = r.projected_live_bytes();
            g.measured_group += measured;
            g.projected_group += projected;
            if r.has_flag(flags::IN_CS) {
                g.measured_cs += measured;
                g.projected_cs += projected;
                g.projected_prev_cs += self.prev.get(r).copied().unwrap_or(projected);
            }
        }
    }

    /// Surviving bytes of collection-set regions of this age.
    pub fn after_copy_forward(&mut self, survived: &[usize]) {
        let mut updated = false;
        for (age, g) in self.groups.iter_mut().enumerate() {
            if g.measured_cs == 0 {
                continue;
            }
            updated = true;
            let after = survived[age];
            let w_new = if g.measured_group > 0 && g.measured_cs < g.measured_group {
                g.measured_cs as f64 / g.measured_group as f64
            } else {
                1.0
            };
            let this = f64::min(1.0, after as f64 / g.measured_cs as f64);
            g.historical_survival = (1.0 - w_new) * g.historical_survival + w_new * this;
            if g.projected_cs > 0 {
                let mut this = if g.projected_prev_cs > 0 {
                    f64::min(1.0, after as f64 / g.projected_prev_cs as f64)
                } else {
                    0.5
                };
                if this == 0.0 {
                    this = 0.01;
                }
                let w = if g.projected_group > 0 {
                    0.2 * g.projected_cs as f64 / g.projected_group as f64
                } else {
                    1.0
                };
                g.projected_survival = w * this + (1.0 - w) * g.projected_survival;
            }
        }
        if updated {
            let mut older = 1.0;
            for g in self.groups.iter_mut().rev() {
                let w = f64::min(
                    0.7 * older + 0.3 * g.historical_survival,
                    g.historical_survival,
                );
                g.weighted_survival = w;
                older = w;
            }
        }
    }

    /// FinalMark counts every marked region as collected.
    pub fn before_sweep(&mut self, regions: &[Region]) {
        for g in self.groups.iter_mut() {
            g.measured_cs = 0;
            g.measured_group = 0;
            g.projected_cs = 0;
            g.projected_prev_cs = 0;
            g.projected_group = 0;
        }
        for r in regions {
            let g = &mut self.groups[r.age() as usize];
            let measured = r.measured_live_bytes();
            let projected = r.projected_live_bytes();
            let projected = if projected == PROJECTED_UNINIT {
                measured
            } else {
                projected
            };
            g.measured_group += measured;
            g.projected_group += projected;
            if !r.has_flag(flags::GMP_ALLOCATED) {
                g.measured_cs += measured;
                g.projected_cs += projected;
                g.projected_prev_cs += projected;
            }
        }
    }

    pub fn estimate_required_survivor_bytes(&self, cs: &[Region]) -> usize {
        cs.iter()
            .map(|r| {
                let rate = self.groups[r.age() as usize].historical_survival;
                (r.measured_live_bytes() as f64 * rate) as usize
            })
            .sum()
    }
}

fn projected_reclaimable(r: &Region) -> usize {
    r.measured_live_bytes()
        .saturating_sub(r.projected_live_bytes())
}

/// Selects young regions, high rate-of-return regions and core samples.
pub fn select(regions: &[Region], cfg: &CsConfig) -> Vec<Region> {
    let mut cs = vec![];
    // Regions by age.
    let mut groups: Vec<Vec<Region>> = vec![vec![]; cfg.max_age as usize + 1];
    let mut candidates = vec![];
    for &r in regions {
        if r.state() == RegionState::Free {
            continue;
        }
        if !r.rs_accurate() {
            debug_assert!(r.state() != RegionState::Nursery);
            continue;
        }
        if r.is_young(cfg.young_max_age) {
            cs.push(r);
        } else if r.age() < cfg.max_age {
            // `select_defragment` handles max-age regions.
            candidates.push(r);
        }
        groups[r.age() as usize].push(r);
    }
    let young = cs.len();

    // Rate of return.
    candidates.sort_by_key(|r| std::cmp::Reverse(projected_reclaimable(r)));
    let mut selected_group = vec![false; groups.len()];
    let mut budget = young * cfg.dcss_budget_percent / 100;
    for r in candidates {
        if budget == 0
            || projected_reclaimable(&r) * 100 <= Region::BYTES * cfg.fragmentation_target_percent
        {
            break;
        }
        cs.push(r);
        selected_group[r.age() as usize] = true;
        budget -= 1;
    }

    // Core sampling. Age groups without a rate-of-return region get a share of the budget by size,
    // at least one region each.
    let mut budget = young * cfg.core_sampling_percent / 100;
    let mut samples: Vec<usize> = (0..groups.len())
        .filter(|&a| {
            a > cfg.young_max_age as usize
                && a < cfg.max_age as usize
                && !selected_group[a]
                && !groups[a].is_empty()
        })
        .collect();
    let total: usize = samples.iter().map(|&a| groups[a].len()).sum();
    samples.sort_by_key(|&a| std::cmp::Reverse(groups[a].len()));
    for a in samples {
        if budget == 0 {
            break;
        }
        let list = &groups[a];
        let group_budget = ((budget as f64 * list.len() as f64 / total as f64) as usize)
            .min(list.len())
            .max(1);
        // Spread samples across the group's list, newest first.
        let mut remaining = group_budget;
        let mut index = 0;
        for r in list.iter().rev() {
            if remaining == 0 {
                break;
            }
            index += group_budget;
            if index >= list.len() {
                cs.push(*r);
                remaining -= 1;
            }
            index %= list.len();
        }
        budget = budget.saturating_sub(group_budget - remaining);
    }
    cs
}

/// Adds defragmentation targets to `cs`, best compact score first, until about `desired_work` bytes
/// will move. Returns the bytes to move.
pub fn select_defragment(
    regions: &[Region],
    cs: &mut Vec<Region>,
    stats: &CompactGroups,
    desired_work: usize,
    hole_bytes: impl Fn(Region) -> usize,
) -> usize {
    const MAX_SORTED_REGIONS: usize = 1024;
    let free_of = |r: &Region| Region::BYTES - r.measured_live_bytes();
    let mut recoverable = vec![0usize; stats.groups.len()];
    let mut sorted: Vec<(f64, Region)> = vec![];
    for &r in regions {
        if !r.has_flag(flags::DEFRAG_TARGET) || !r.rs_accurate() || r.state() == RegionState::Free {
            continue;
        }
        let age = r.age() as usize;
        if cs.contains(&r) {
            recoverable[age] += free_of(&r);
            continue;
        }
        let emptiness = free_of(&r) as f64 / Region::BYTES as f64;
        let wasted = (1.0 - stats.groups[age].weighted_survival) * (1.0 - emptiness);
        let unusable = free_of(&r).saturating_sub(hole_bytes(r));
        let score = 100.0 * (unusable as f64 / Region::BYTES as f64) * (1.0 - wasted);
        if score > 0.0 {
            sorted.push((score, r));
            recoverable[age] += free_of(&r);
        }
    }
    sorted.sort_by(|a, b| b.0.total_cmp(&a.0));
    sorted.truncate(MAX_SORTED_REGIONS);
    // Drop regions that don't change how many whole regions the group recovers.
    let mut keep = vec![true; sorted.len()];
    for (i, (_, r)) in sorted.iter().enumerate().rev() {
        let age = r.age() as usize;
        let before = recoverable[age];
        if (before - free_of(r)) / Region::BYTES == before / Region::BYTES {
            recoverable[age] -= free_of(r);
            keep[i] = false;
        }
    }
    let mut moved = 0;
    for (i, (_, r)) in sorted.into_iter().enumerate() {
        if !keep[i] {
            continue;
        }
        let live = r.measured_live_bytes();
        let last = moved + live > desired_work;
        cs.push(r);
        r.clear_flag(flags::DEFRAG_TARGET);
        moved += live;
        if last {
            break;
        }
    }
    moved
}
