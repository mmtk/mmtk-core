use super::collection_set::{self, CompactGroups, CsConfig};
use super::gc_work::*;
use super::scheduling::{HeapShape, Increment, PgcResult, RegionalScheduler, SchedulerConfig};
use crate::plan::concurrent::global::ConcurrentPlan;
use crate::plan::concurrent::Pause;
use crate::plan::global::{BasePlan, CommonPlan, CreateGeneralPlanArgs, CreateSpecificPlanArgs};
use crate::plan::{AllocationSemantics, Plan, PlanConstraints};
use crate::policy::regionspace::{
    cards, flags, Region, RegionPhase, RegionSpace, RegionState, MAX_REGION_OBJECT_SIZE,
};
use crate::policy::space::Space;
use crate::scheduler::*;
use crate::util::alloc::allocators::AllocatorSelector;
use crate::util::copy::*;
use crate::util::deadline::{now_nanos, DeadlineClock};
use crate::util::gray_pool::GrayPool;
use crate::util::heap::gc_trigger::SpaceStats;
use crate::util::heap::VMRequest;
use crate::util::linear_scan::Region as RegionTrait;
use crate::util::metadata::side_metadata::spec_defs::{
    REGIONAL_CARD_TABLE, REGIONAL_PGC_MARK, REGIONAL_REMEMBERED_CARDS,
};
use crate::util::metadata::side_metadata::SideMetadataContext;
use crate::util::{Address, ObjectReference, VMWorkerThread};
use crate::vm::{ObjectModel, VMBinding};
use crate::MMTK;
use atomic::Atomic;
use enum_map::EnumMap;
use mmtk_macros::{HasSpaces, PlanTraceObject};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(HasSpaces, PlanTraceObject)]
pub struct Regional<VM: VMBinding> {
    #[space]
    #[copy_semantics(CopySemantics::Mature)]
    pub regions: RegionSpace<VM>,
    #[parent]
    pub common: CommonPlan<VM>,

    /// Use the SATB barrier instead of card marking. Always set without `regional_cards`.
    pub(super) satb: bool,
    /// The mark ran out of work. With SATB it can now end.
    pub(super) gmp_exhausted: AtomicBool,

    current_pause: Atomic<Option<Pause>>,
    previous_pause: Atomic<Option<Pause>>,
    next_gc_full: AtomicBool,
    /// This pause was scheduled by a taxation point.
    taxed: AtomicBool,
    /// The last FinalMark ran to free memory, so a retry runs a global GC.
    forced_final_mark: AtomicBool,
    /// Marking budget until the next global mark point.
    pub(super) gmp_budget: AtomicUsize,
    /// Deadline of the current mark increment.
    pub(super) gmp_deadline: DeadlineClock,
    /// Marking bytes and thread time not yet reported to the scheduler.
    gmp_scanned_bytes: AtomicUsize,
    pub(super) gmp_scan_nanos: AtomicU64,
    /// Tells GMP packets to stop for a pause.
    pub(super) gmp_yield: AtomicBool,
    pub(super) gmp_unmarked: GrayPool,
    pub(super) gmp_gray: GrayPool,
    /// Running GMP drivers. A driver may still mark after the pools are empty.
    pub(super) gmp_drivers_active: AtomicUsize,
    collection_set: Mutex<Vec<Region>>,
    pub(super) sched: Mutex<RegionalScheduler>,
    /// Survival statistics per age.
    groups: Mutex<CompactGroups>,
    /// Nursery regions in the last collection set.
    nursery_collected: AtomicUsize,
    /// Other regions the last collection evacuated.
    non_nursery_evacuated: AtomicUsize,
    pause_start_nanos: AtomicU64,
    /// Initial heap size in regions.
    initial_heap_regions: usize,
    cs_config: CsConfig,
    /// Pause counters.
    pub(crate) stats: RegionalStats,
}

/// Pause counters.
#[derive(Default)]
pub(crate) struct RegionalStats {
    pub nursery: AtomicUsize,
    pub full: AtomicUsize,
    pub initial_mark: AtomicUsize,
    pub increment: AtomicUsize,
    pub final_mark: AtomicUsize,
    /// Regions freed by all FinalMarks.
    pub gmp_freed_regions: AtomicUsize,
}

pub const REGIONAL_CONSTRAINTS: PlanConstraints = PlanConstraints {
    moves_objects: true,
    max_non_los_default_alloc_bytes: MAX_REGION_OBJECT_SIZE,
    max_non_los_copy_bytes: MAX_REGION_OBJECT_SIZE,
    barrier: crate::BarrierSelector::CardMarkingBarrier,
    may_trace_duplicate_edges: true,
    needs_prepare_mutator: true,
    ..PlanConstraints::default()
};

/// Constraints with `regional_satb_barrier`.
pub const REGIONAL_SATB_CONSTRAINTS: PlanConstraints = PlanConstraints {
    barrier: crate::BarrierSelector::SATBBarrier,
    needs_log_bit: true,
    ..REGIONAL_CONSTRAINTS
};

fn constraints(satb: bool) -> &'static PlanConstraints {
    if satb {
        &REGIONAL_SATB_CONSTRAINTS
    } else {
        &REGIONAL_CONSTRAINTS
    }
}

impl<VM: VMBinding> Plan for Regional<VM> {
    fn constraints(&self) -> &'static PlanConstraints {
        constraints(self.satb)
    }

    fn create_copy_config(&'static self) -> CopyConfig<VM> {
        use enum_map::enum_map;
        CopyConfig {
            copy_mapping: enum_map! {
                CopySemantics::Mature => CopySelector::Region(0),
                CopySemantics::DefaultCopy => CopySelector::Region(0),
                _ => CopySelector::Unused,
            },
            space_mapping: vec![(CopySelector::Region(0), &self.regions)],
            constraints: constraints(self.satb),
        }
    }

    fn collection_required(&self, space_full: bool, _space: Option<SpaceStats<VM>>) -> bool {
        self.taxation_due() || self.base().collection_required(self, space_full)
    }

    fn schedule_collection(&'static self, scheduler: &GCWorkScheduler<VM>) {
        let gs = &self.base().global_state;
        let user = gs.is_user_triggered_collection();
        let attempts = gs.cur_collection_attempts.load(Ordering::SeqCst);
        let taxed = self.taxation_due();

        // Escalate only after a collection that tried to free memory. Otherwise every global mark
        // would become a global GC.
        let retry = attempts > 1
            && match self.previous_pause() {
                Some(Pause::Nursery) | Some(Pause::Full) => true,
                Some(Pause::FinalMark) => self.forced_final_mark.load(Ordering::SeqCst),
                _ => false,
            };
        let emergency = retry || self.next_gc_full.load(Ordering::SeqCst);
        let increment = self.sched.lock().unwrap().next_increment;
        let pause = if user {
            // A requested GC is global and replaces a running mark.
            Pause::Full
        } else if self.gmp_active() {
            if emergency && self.previous_pause() != Some(Pause::FinalMark) {
                // Finishing the mark frees dead regions without copying.
                Pause::FinalMark
            } else if emergency {
                Pause::Full
            } else if taxed && increment == Increment::GlobalMark {
                if self.gmp_drained() {
                    Pause::FinalMark
                } else {
                    Pause::Increment
                }
            } else {
                Pause::Nursery
            }
        } else if emergency {
            Pause::Full
        } else if taxed && increment == Increment::GlobalMark {
            Pause::InitialMark
        } else {
            Pause::Nursery
        };
        self.taxed.store(taxed, Ordering::SeqCst);
        self.forced_final_mark
            .store(pause == Pause::FinalMark && emergency, Ordering::SeqCst);
        self.current_pause.store(Some(pause), Ordering::SeqCst);
        let counter = match pause {
            Pause::Nursery => &self.stats.nursery,
            Pause::Full => &self.stats.full,
            Pause::InitialMark => &self.stats.initial_mark,
            Pause::Increment => &self.stats.increment,
            _ => &self.stats.final_mark,
        };
        counter.fetch_add(1, Ordering::SeqCst);
        info!("Regional: {:?}", pause);
        match pause {
            Pause::Nursery => {
                scheduler.schedule_common_work::<RegionalPgcContext<VM>>(self);
            }
            Pause::Full => scheduler.schedule_common_work::<RegionalFullContext<VM>>(self),
            Pause::InitialMark => {
                use crate::scheduler::gc_work::{Prepare, StopMutators};
                scheduler.work_buckets[WorkBucketStage::Unconstrained]
                    .add(StopMutators::<RegionalGmpContext<VM>>::new());
                scheduler.work_buckets[WorkBucketStage::Prepare]
                    .add(Prepare::<RegionalGmpContext<VM>>::new(self));
            }
            Pause::Increment => {
                use crate::scheduler::gc_work::StopMutators;
                scheduler.work_buckets[WorkBucketStage::Unconstrained]
                    .add(StopMutators::<RegionalGmpContext<VM>>::new_no_scan_roots());
                for _ in 0..*self.base().options.threads {
                    scheduler.work_buckets[WorkBucketStage::Closure]
                        .add_no_notify(GmpDriver::<VM>::increment());
                }
            }
            Pause::FinalMark => {
                scheduler.schedule_common_work::<RegionalGmpContext<VM>>(self);
                scheduler.work_buckets[WorkBucketStage::Closure]
                    .add(GmpFinalRescan::<VM>::default());
            }
            Pause::RefCount => unreachable!(),
        }
        self.set_ref_closure_buckets_enabled(!matches!(
            pause,
            Pause::InitialMark | Pause::Increment
        ));
    }

    /// The binding links pending references without a barrier, so the next PGC must scan them.
    fn references_enqueued(&self, references: &[ObjectReference]) {
        for &r in references {
            cards::dirty_object(r);
        }
    }

    fn get_allocator_mapping(&self) -> &'static EnumMap<AllocationSemantics, AllocatorSelector> {
        &super::mutator::ALLOCATOR_MAPPING
    }

    fn prepare(&mut self, tls: VMWorkerThread) {
        let pause = self.current_pause().unwrap();
        debug_assert_eq!(self.gmp_drivers_active.load(Ordering::SeqCst), 0);
        match pause {
            Pause::Nursery | Pause::Full => self.prepare_copy_forward(pause == Pause::Full, tls),
            Pause::InitialMark => {
                // Nothing is marked yet, so older dirty cards don't matter.
                self.regions.prepare_gmp();
                self.gmp_exhausted.store(false, Ordering::SeqCst);
                if self.satb {
                    // SATB must see every store into snapshot objects.
                    self.regions.set_log_bits();
                    self.common.set_side_log_bits();
                    self.common.nonmoving.set_side_log_bits();
                }

                // New nursery regions are implicitly live for this mark.
                self.regions.reset_nursery();
                if !self.satb {
                    let mut e = cards::ObjectBitEnumerator(|o: ObjectReference| {
                        cards::clear_bits(cards::card_start(o.to_raw_address()), cards::GMP_DIRTY)
                    });
                    enumerate_common_spaces(self, &mut e);
                }
                self.common.prepare(tls, true);
            }
            Pause::FinalMark => {
                self.regions
                    .phase
                    .store(RegionPhase::GmpFinal, Ordering::SeqCst);
            }
            _ => unreachable!(),
        }
    }

    fn release(&mut self, tls: VMWorkerThread) {
        let pause = self.current_pause().unwrap();
        match pause {
            Pause::Nursery | Pause::Full => self.release_copy_forward(pause == Pause::Full, tls),
            Pause::FinalMark => {
                debug_assert!(self.gmp_unmarked.is_empty() && self.gmp_gray.is_empty());
                self.schedule_gmp_sweep();
                self.clear_dead_common_object_bits();
                self.common.release(tls, true);
                #[cfg(feature = "vo_bit")]
                self.common.scrub_dead_immortal_objects();
            }
            Pause::InitialMark | Pause::Increment => {} // Release is not scheduled
            _ => unreachable!(),
        }
        self.regions
            .phase
            .store(RegionPhase::Mutator, Ordering::SeqCst);
    }

    fn on_pause_start(&self, mmtk: &'static MMTK<VM>) {
        let now = now_nanos();
        self.pause_start_nanos.store(now, Ordering::SeqCst);
        // Concurrent drivers already stopped before the pause.
        let _ = mmtk.scheduler.work_buckets[WorkBucketStage::Concurrent].drain_all_packets();
        let pause = self.current_pause().unwrap();
        // A PGC treats everything outside the regions as live.
        self.common.set_uncollected(pause == Pause::Nursery);
        let marking = self.gmp_active();
        {
            let mut s = self.sched.lock().unwrap();
            self.report_marking(&mut s, true);
            if pause == Pause::Nursery {
                s.on_pgc_start(now);
            }
            if pause == Pause::Increment {
                match s.increment_nanos() {
                    Some(nanos) => self.gmp_deadline.arm(Duration::from_nanos(nanos)),
                    None => {
                        // Almost out of memory, so finish the mark now.
                        self.gmp_deadline.disarm();
                        self.gmp_budget.store(usize::MAX, Ordering::SeqCst);
                    }
                }
            }
        }
        if pause == Pause::InitialMark || (!marking && pause != Pause::Increment) {
            mmtk.gc_trigger.policy.on_gc_start(mmtk);
        }
    }

    fn on_pause_end(&mut self, mmtk: &'static MMTK<VM>, tls: VMWorkerThread) {
        let pause = self.current_pause().unwrap();
        let pause_nanos = now_nanos() - self.pause_start_nanos.load(Ordering::SeqCst);
        let taxed = self.taxed.load(Ordering::SeqCst);
        let free = self.free_regions();
        let heap = self.heap_shape(mmtk);
        self.regions.rscl.set_heap_regions(heap.current);
        {
            let mut s = self.sched.lock().unwrap();
            s.set_heap(heap);
            self.report_marking(&mut s, false);
            match pause {
                Pause::Nursery | Pause::Full => {
                    let rs = &self.regions;
                    let result = PgcResult {
                        survivor_regions: rs.survivor_regions_this_gc.swap(0, Ordering::SeqCst),
                        in_place_bytes: rs.in_place_bytes.load(Ordering::SeqCst),
                        non_nursery_evacuated: self.non_nursery_evacuated.load(Ordering::SeqCst),
                        bytes_copied: rs.copied_bytes.load(Ordering::SeqCst),
                        bytes_discarded: rs.discarded_bytes.load(Ordering::SeqCst),
                        nursery_regions: self.nursery_collected.load(Ordering::SeqCst),
                        nursery_survived_bytes: rs.survived_by_age[0].load(Ordering::SeqCst),
                        aborted: rs.pgc_abort.load(Ordering::SeqCst),
                    };
                    let regions = self.regions.regions();
                    let live = regions.iter().map(|r| r.measured_live_bytes()).sum();
                    if pause == Pause::Nursery {
                        let survived: Vec<usize> = rs
                            .survived_by_age
                            .iter()
                            .map(|a| a.load(Ordering::SeqCst))
                            .collect();
                        self.groups.lock().unwrap().after_copy_forward(&survived);
                        s.on_pgc_end(pause_nanos, &result, free, live, self.gmp_active());
                        if std::mem::take(&mut s.first_pgc_after_gmp) {
                            self.calculate_pgc_compaction_rate(&mut s, &regions, free);
                            s.update_occupancy_trend();
                        }
                    }
                    self.estimate_reclaimable_regions(&mut s, &regions);
                    if pause == Pause::Full {
                        s.on_global_gc_end(free, live);
                        self.next_gc_full.store(false, Ordering::SeqCst);
                    } else if !self.gmp_active() {
                        s.update_intermission();
                    }
                    debug!(
                        "Regional: {:?}, {} free, nursery budget {}, desired compact work {}",
                        result,
                        free,
                        s.nursery_regions,
                        s.desired_compact_work()
                    );
                }
                Pause::InitialMark => {
                    s.on_gmp_start(now_nanos());
                    s.on_gmp_pause(pause_nanos);
                }
                Pause::Increment => s.on_gmp_pause(pause_nanos),
                Pause::FinalMark => {
                    s.on_gmp_pause(pause_nanos);
                    s.on_gmp_end();
                }
                Pause::RefCount => unreachable!(),
            }
            if taxed && pause != Pause::Full {
                s.advance_taxation();
            }
            // An unscheduled pause keeps the taxation point unless it emptied the nursery.
            if taxed || matches!(pause, Pause::Nursery | Pause::Full) {
                self.regions
                    .nursery_regions_since_taxation
                    .store(0, Ordering::SeqCst);
            }
            if matches!(pause, Pause::InitialMark | Pause::Increment) {
                // Move the next increment's work to concurrent marking.
                let budget = if *self.base().options.regional_concurrent_gmp {
                    s.bytes_for_next_increment()
                } else {
                    usize::MAX
                };
                self.gmp_budget.store(budget, Ordering::SeqCst);
            }
        }
        if pause == Pause::InitialMark {
            self.set_allocate_as_live_common(true);
        }
        if pause == Pause::FinalMark {
            self.set_allocate_as_live_common(false);
        }
        if self.gmp_active() {
            // Resume concurrent marking.
            self.gmp_yield.store(false, Ordering::SeqCst);
            if *self.base().options.regional_concurrent_gmp
                && self.gmp_budget.load(Ordering::SeqCst) > 0
            {
                let n = *self.base().options.concurrent_threads;
                for _ in 0..n {
                    mmtk.scheduler.work_buckets[WorkBucketStage::Concurrent]
                        .add_no_notify(GmpDriver::<VM>::concurrent());
                }
            }
        }
        self.common.on_pause_end(tls);
        self.common.set_uncollected(false);
        if !self.gmp_active() {
            mmtk.gc_trigger.policy.on_gc_end(mmtk);
        }
        self.previous_pause.store(Some(pause), Ordering::SeqCst);
        self.current_pause.store(None, Ordering::SeqCst);
    }

    fn root_scanning_stage(&self) -> WorkBucketStage {
        WorkBucketStage::Closure
    }

    fn current_gc_may_move_object(&self) -> bool {
        matches!(
            self.current_pause(),
            Some(Pause::Nursery) | Some(Pause::Full)
        )
    }

    fn get_collection_reserved_pages(&self) -> usize {
        let s = self.sched.lock().unwrap();
        s.copy_reserve_regions() * self.regions.region_cost_pages()
    }

    fn get_used_pages(&self) -> usize {
        self.regions.reserved_pages() + self.common.get_used_pages()
    }

    fn last_collection_was_exhaustive(&self) -> bool {
        self.previous_pause() == Some(Pause::Full)
    }

    fn notify_emergency_collection(&self) {
        self.next_gc_full.store(true, Ordering::SeqCst);
    }

    fn base(&self) -> &BasePlan<VM> {
        &self.common.base
    }
    fn base_mut(&mut self) -> &mut BasePlan<VM> {
        &mut self.common.base
    }
    fn common(&self) -> &CommonPlan<VM> {
        &self.common
    }
    fn concurrent(&self) -> Option<&dyn ConcurrentPlan<VM = VM>> {
        Some(self)
    }
}

impl<VM: VMBinding> ConcurrentPlan for Regional<VM> {
    fn concurrent_work_in_progress(&self) -> bool {
        self.gmp_active()
    }
    fn current_pause(&self) -> Option<Pause> {
        self.current_pause.load(Ordering::SeqCst)
    }
    fn on_concurrent_work_interrupted(&self) {
        self.gmp_yield.store(true, Ordering::SeqCst);
        self.common.base.scheduler.work_buckets[WorkBucketStage::Concurrent].set_enabled(false);
    }
    fn on_concurrent_work_drained(&self) {}
}

impl<VM: VMBinding> Regional<VM> {
    pub fn new(args: CreateGeneralPlanArgs<VM>) -> Self {
        let options = args.options.clone();
        // Without card marking, unlogged objects are found through their object bits, and stores
        // into new objects aren't seen. Only a snapshot mark tolerates that.
        let satb = !cfg!(feature = "regional_cards") || *options.regional_satb_barrier;
        assert!(
            !satb || VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC.is_on_side(),
            "Regional's snapshot barrier sets log bits in bulk and needs them on the side"
        );
        #[cfg(not(feature = "regional_cards"))]
        assert!(
            VM::VMObjectModel::LOCAL_MARK_BIT_SPEC.is_on_side(),
            "Regional finds marked objects through side mark bits without `regional_cards`"
        );
        let mut specs = vec![REGIONAL_CARD_TABLE, REGIONAL_REMEMBERED_CARDS];
        #[cfg(not(feature = "regional_cards"))]
        specs.push(crate::util::metadata::side_metadata::spec_defs::REGIONAL_REMEMBERED_OBJECTS);
        if satb {
            specs.extend(crate::util::metadata::extract_side_metadata(&[
                *VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC,
            ]));
        }
        let mut plan_args = CreateSpecificPlanArgs {
            global_args: args,
            constraints: constraints(satb),
            global_side_metadata_specs: SideMetadataContext::new_global_specs(&specs),
        };
        let max_age = *options.regional_max_age as u8;
        let regions = RegionSpace::new(
            plan_args.get_normal_space_args(
                crate::policy::regionspace::REGION_SPACE_NAME,
                true,
                false,
                VMRequest::discontiguous(),
            ),
            max_age,
        );
        let mut common = CommonPlan::new(plan_args);
        common.remember_new_objects(satb);
        let initial_heap_regions = usize::max(
            4,
            common
                .base
                .gc_trigger
                .policy
                .get_current_heap_size_in_pages()
                / Region::PAGES,
        );
        let max_heap_regions = usize::max(
            initial_heap_regions,
            common.base.gc_trigger.policy.get_max_heap_size_in_pages() / Region::PAGES,
        );
        let sched = RegionalScheduler::new(
            HeapShape {
                current: initial_heap_regions,
                initial: initial_heap_regions,
                max: max_heap_regions,
            },
            SchedulerConfig {
                nursery_min_percent: *options.regional_nursery_min_percent,
                nursery_max_percent: *options.regional_nursery_max_percent,
                target_pause_millis: *options.regional_target_pause_millis,
                threads: usize::max(1, *options.threads),
            },
            now_nanos(),
        );
        regions.rscl.set_heap_regions(initial_heap_regions);

        Regional {
            regions,
            common,
            satb,
            gmp_exhausted: AtomicBool::new(false),
            current_pause: Atomic::new(None),
            previous_pause: Atomic::new(None),
            next_gc_full: AtomicBool::new(false),
            taxed: AtomicBool::new(false),
            forced_final_mark: AtomicBool::new(false),
            gmp_budget: AtomicUsize::new(usize::MAX),
            gmp_deadline: DeadlineClock::default(),
            gmp_scanned_bytes: AtomicUsize::new(0),
            gmp_scan_nanos: AtomicU64::new(0),
            nursery_collected: AtomicUsize::new(0),
            gmp_yield: AtomicBool::new(false),
            gmp_unmarked: GrayPool::default(),
            gmp_gray: GrayPool::default(),
            gmp_drivers_active: AtomicUsize::new(0),
            collection_set: Mutex::new(vec![]),
            sched: Mutex::new(sched),
            groups: Mutex::new(CompactGroups::new(max_age)),
            non_nursery_evacuated: AtomicUsize::new(0),
            pause_start_nanos: AtomicU64::new(0),
            initial_heap_regions,
            cs_config: CsConfig {
                young_max_age: *options.regional_young_max_age as u8,
                max_age,
                dcss_budget_percent: *options.regional_dcss_budget_percent,
                core_sampling_percent: *options.regional_core_sampling_percent,
                fragmentation_target_percent: *options.regional_fragmentation_target_percent,
            },
            stats: RegionalStats::default(),
        }
    }

    /// Requests a global mark at the next mark point.
    #[cfg(all(test, feature = "mock_test"))]
    pub(crate) fn request_gmp_kickoff(&self) {
        self.sched.lock().unwrap().request_global_mark();
    }

    fn taxation_due(&self) -> bool {
        let threshold = self.sched.lock().unwrap().threshold_regions;
        self.regions
            .nursery_regions_since_taxation
            .load(Ordering::SeqCst)
            >= threshold
    }

    fn heap_shape(&self, mmtk: &'static MMTK<VM>) -> HeapShape {
        let policy = &mmtk.gc_trigger.policy;
        let current = usize::max(4, policy.get_current_heap_size_in_pages() / Region::PAGES);
        HeapShape {
            current,
            initial: self.initial_heap_regions,
            max: usize::max(current, policy.get_max_heap_size_in_pages() / Region::PAGES),
        }
    }

    /// Spends `bytes` of the marking budget. Returns `true` when it runs out.
    pub(super) fn gmp_spend_budget(&self, bytes: usize) -> bool {
        self.gmp_scanned_bytes.fetch_add(bytes, Ordering::Relaxed);
        let previous = self
            .gmp_budget
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |b| {
                Some(b.saturating_sub(bytes))
            })
            .unwrap();
        previous <= bytes
    }

    fn report_marking(&self, s: &mut RegionalScheduler, concurrent: bool) {
        let bytes = self.gmp_scanned_bytes.swap(0, Ordering::SeqCst);
        let nanos = self.gmp_scan_nanos.swap(0, Ordering::SeqCst);
        s.on_marking_done(bytes, nanos, concurrent);
    }

    /// Drops the running mark. A global GC replaces it.
    fn abort_gmp(&mut self) {
        self.gmp_unmarked.take_all();
        self.gmp_gray.take_all();
        self.regions.abort_gmp();
        self.set_allocate_as_live_common(false);
    }

    pub(super) fn gmp_active(&self) -> bool {
        self.regions.gmp_active.load(Ordering::SeqCst)
    }

    fn gmp_drained(&self) -> bool {
        let empty = self.gmp_unmarked.is_empty() && self.gmp_gray.is_empty();
        self.gmp_drivers_active.load(Ordering::SeqCst) == 0
            && (empty || (self.satb && self.gmp_exhausted.load(Ordering::SeqCst)))
            && self.common.base.scheduler.work_buckets[WorkBucketStage::Concurrent].is_drained()
    }

    fn previous_pause(&self) -> Option<Pause> {
        self.previous_pause.load(Ordering::SeqCst)
    }

    fn free_regions(&self) -> usize {
        self.get_total_pages().saturating_sub(self.get_used_pages())
            / self.regions.region_cost_pages()
    }

    fn set_allocate_as_live_common(&self, live: bool) {
        use crate::plan::global::HasSpaces;
        self.common
            .for_each_space(&mut |s: &dyn Space<VM>| s.set_allocate_as_live(live));
    }

    /// Sweeps the regions in parallel [`GmpSweep`] packets, in the `Release` bucket.
    fn schedule_gmp_sweep(&self) {
        let regions = self.regions.regions();
        self.groups.lock().unwrap().before_sweep(&regions);
        if regions.is_empty() {
            self.finish_gmp_sweep(&[], 0);
            return;
        }
        let scheduler = &self.common.base.scheduler;
        // Several packets per worker, since the cost of a region varies.
        let per_packet = regions.len().div_ceil(scheduler.num_workers() * 8);
        let swept = regions
            .iter()
            .copied()
            .filter(|r| !r.has_flag(flags::GMP_ALLOCATED))
            .collect();
        let sweep = Arc::new(GmpSweepState::new(
            swept,
            regions.len().div_ceil(per_packet),
        ));
        let packets = regions
            .chunks(per_packet)
            .map(|c| {
                Box::new(GmpSweep::<VM>::new(c.to_vec(), sweep.clone())) as Box<dyn GCWork<VM>>
            })
            .collect();
        scheduler.work_buckets[WorkBucketStage::Release].bulk_add(packets);
    }

    /// Runs once all regions are swept. `swept` had no allocation during the mark.
    pub(super) fn finish_gmp_sweep(&self, swept: &[Region], freed: usize) {
        let mut survived = vec![0; self.cs_config.max_age as usize + 1];
        for r in swept {
            if r.state() != RegionState::Free {
                survived[r.age() as usize] += r.live_bytes();
            }
        }
        self.groups.lock().unwrap().after_copy_forward(&survived);
        // The sweep may have freed the allocation region.
        self.regions.reset_nursery();
        self.regions.finish_gmp();
        self.stats
            .gmp_freed_regions
            .fetch_add(freed, Ordering::SeqCst);
        info!("Regional: GMP freed {} regions", freed);
    }

    fn set_ref_closure_buckets_enabled(&self, enabled: bool) {
        let s = &self.common.base.scheduler;
        for st in [
            WorkBucketStage::VMRefClosure,
            WorkBucketStage::WeakRefClosure,
            WorkBucketStage::FinalRefClosure,
            WorkBucketStage::SoftRefClosure,
            WorkBucketStage::PhantomRefClosure,
        ] {
            s.work_buckets[st].set_enabled(enabled);
        }
    }

    /// Whether `src` to `target` crosses regions and `target` may be collected later.
    #[inline(always)]
    /// Clears the object bits of dead objects outside the regions, whose memory their space may
    /// reuse. Call before the spaces release. Spaces clear VO bits themselves.
    fn clear_dead_common_object_bits(&self) {
        if cfg!(feature = "regional_cards") {
            return;
        }
        let mut dead = vec![];
        let mut e = cards::ObjectBitEnumerator(|o: ObjectReference| {
            if cards::has_object_bit(o) && !o.is_live() {
                dead.push(o);
            }
        });
        enumerate_common_spaces(self, &mut e);
        for o in dead {
            cards::clear_object_bit(o);
        }
    }

    pub(super) fn is_cross_region_ref(
        &self,
        src: ObjectReference,
        target: ObjectReference,
    ) -> bool {
        if !self.regions.in_space(target) {
            return false; // LOS/immortal targets never move in a PGC
        }
        !self.regions.in_space(src) || Region::containing(src) != Region::containing(target)
    }

    fn prepare_copy_forward(&mut self, full: bool, tls: VMWorkerThread) {
        if full && self.gmp_active() {
            self.abort_gmp();
        }
        let regions = self.regions.regions();
        let live_known = regions
            .iter()
            .filter(|r| r.has_flag(flags::LIVE_KNOWN))
            .count();
        let cs = if full {
            regions.clone()
        } else {
            self.select_collection_set(&regions)
        };

        let capped = cfg!(test)
            && !full
            && crate::policy::regionspace::TEST_CAPPED_PGCS
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
        if !capped {
            self.select_evacuation(&cs, full);
        }

        let clean = if self.gmp_active() {
            cards::PGC_DIRTY
        } else {
            cards::PGC_DIRTY | cards::GMP_DIRTY
        };
        self.nursery_collected.store(
            cs.iter()
                .filter(|r| r.state() == RegionState::Nursery)
                .count(),
            Ordering::SeqCst,
        );
        for r in cs.iter() {
            r.set_flag(flags::IN_CS);
            cards::clear_bits_in_range(r.start(), r.end(), clean);
        }
        if !full {
            self.groups.lock().unwrap().before_copy_forward(&regions);
        }
        for r in cs.iter() {
            r.set_live_bytes(0);
        }
        let rs = &self.regions;
        for a in rs.survived_by_age.iter() {
            a.store(0, Ordering::SeqCst);
        }
        rs.copied_bytes.store(0, Ordering::SeqCst);
        rs.discarded_bytes.store(0, Ordering::SeqCst);
        rs.in_place_bytes.store(0, Ordering::SeqCst);
        self.regions.count_live_bytes.store(full, Ordering::SeqCst);
        self.regions.reset_nursery();
        self.regions.prepare_destinations();
        self.regions.pgc_abort.store(false, Ordering::SeqCst);
        let mut budget = self.free_regions();
        if capped {
            budget = budget.min(2);
        }
        self.regions
            .copy_budget_regions
            .store(budget as isize, Ordering::SeqCst);
        self.regions
            .phase
            .store(RegionPhase::CopyForward, Ordering::SeqCst);
        if full {
            // A global GC rebuilds the RSCLs.
            self.regions.rscl.clear_all();
            self.common.prepare(tls, true);
        } else {
            if self.satb && self.gmp_active() {
                self.common.base.scheduler.work_buckets[WorkBucketStage::Closure]
                    .add(GmpPoolRoots::<VM>::default());
            }

            let scheduler = &self.common.base.scheduler;
            let rscl_cards = self.regions.rscl.cards_of(&cs);
            let scan_all = rscl_cards.is_none();
            if scan_all {
                info!("Regional: a collection-set region's RSCL overflowed; scanning every card");
            }
            let outside: Vec<Region> = regions
                .into_iter()
                .filter(|r| !r.has_flag(flags::IN_CS))
                .collect();
            for chunk in outside.chunks(16) {
                scheduler.work_buckets[WorkBucketStage::Closure]
                    .add(ScanRegionCards::<VM>::new(chunk.to_vec(), scan_all));
            }
            scheduler.work_buckets[WorkBucketStage::Closure]
                .add(ScanCommonSpaceCards::<VM>::new(scan_all));
            if let Some(list) = rscl_cards {
                let list: Vec<Address> = list
                    .into_iter()
                    .filter(|&c| {
                        if self.regions.address_in_space(c) {
                            let r = Region::from_unaligned_address(c);
                            r.state() != RegionState::Free && !r.has_flag(flags::IN_CS)
                        } else {
                            true
                        }
                    })
                    .collect();
                for chunk in list.chunks(256) {
                    scheduler.work_buckets[WorkBucketStage::Closure]
                        .add(ScanCardList::<VM>::new(chunk.to_vec()));
                }
            }
        }
        info!(
            "Regional: collection set {} regions, {} of them not young (full = {}); {} regions live-known",
            cs.len(),
            cs.iter().filter(|r| !r.is_young(self.cs_config.young_max_age)).count(),
            full,
            live_known
        );
        *self.collection_set.lock().unwrap() = cs;
    }

    /// Selects young regions, profitable old regions (see [`collection_set::select`]) and
    /// defragmentation targets.
    fn select_collection_set(&self, regions: &[Region]) -> Vec<Region> {
        let mut groups = self.groups.lock().unwrap();
        groups.before_collect(regions);
        let mut cs = collection_set::select(regions, &self.cs_config);
        let desired = self.sched.lock().unwrap().desired_compact_work();
        let survivors = groups.estimate_required_survivor_bytes(&cs);
        let free = self.free_regions() * Region::BYTES;
        // Compact as much as fits.
        let compact = desired.min(free.saturating_sub(survivors));
        if compact == 0 {
            info!(
                "Regional: no defragmentation ({} survivor bytes expected, {} free)",
                survivors, free
            );
        } else {
            let before = cs.len();
            let moved =
                collection_set::select_defragment(regions, &mut cs, &groups, compact, |r| {
                    self.regions.destinations.hole_bytes(r)
                });
            if cs.len() > before {
                debug!(
                    "Regional: defragmenting {} regions ({} bytes, desired {})",
                    cs.len() - before,
                    moved,
                    desired
                );
            }
        }
        cs
    }

    /// After the first PGC that follows a GMP, picks defragmentation targets and derives the
    /// compaction rate and kickoff headroom.
    fn calculate_pgc_compaction_rate(
        &self,
        s: &mut RegionalScheduler,
        regions: &[Region],
        free_regions: usize,
    ) {
        let groups = self.groups.lock().unwrap();
        let threshold = s.avg_copy_forward_emptiness();
        let mut defragmented = 0.0;
        let mut live_collectable = 0.0;
        for r in regions {
            r.clear_flag(flags::DEFRAG_TARGET);
            if !r.rs_accurate() {
                continue;
            }
            let live = r.measured_live_bytes();
            let free = Region::BYTES - live;
            let emptiness = free as f64 / Region::BYTES as f64;
            if emptiness > threshold {
                let wsr = groups.groups[r.age() as usize].weighted_survival;
                let wasted = (1.0 - wsr) * (1.0 - emptiness);
                defragmented += free as f64 * (1.0 - wasted);
                live_collectable += live as f64 * (1.0 - wasted);
                r.set_flag(flags::DEFRAG_TARGET);
            }
        }
        let free_memory = (free_regions * Region::BYTES) as f64 + defragmented;
        let mut reserved =
            (s.nursery_regions as f64 + s.avg_survivor_regions) * Region::BYTES as f64;
        let estimated = f64::max(0.0, free_memory - reserved);
        s.free_tenure_bytes = estimated as usize;
        s.kickoff_headroom_bytes = (estimated
            * *self.base().options.regional_kickoff_headroom_percent as f64
            / 100.0) as usize;
        reserved += s.kickoff_headroom_bytes as f64;
        let estimated = f64::max(0.0, free_memory - reserved);
        let recoverable = estimated - live_collectable * s.bytes_discarded_per_byte_copied();
        s.bytes_compacted_to_free_ratio = if recoverable > 0.0 {
            live_collectable / recoverable
        } else {
            (self.regions.regions_in_use() + free_regions + 1) as f64
        };
    }

    /// Estimates the free regions defragmentation can recover.
    fn estimate_reclaimable_regions(&self, s: &mut RegionalScheduler, regions: &[Region]) {
        let emptiness = s.avg_copy_forward_emptiness();
        let mut per_age = vec![0usize; self.cs_config.max_age as usize + 1];
        for r in regions {
            if r.has_flag(flags::DEFRAG_TARGET) && r.rs_accurate() {
                let live = r.measured_live_bytes();
                let lost = (live as f64 * emptiness) as usize;
                per_age[r.age() as usize] += (Region::BYTES - live).saturating_sub(lost);
            }
        }
        s.defragment_recoverable_regions = per_age.iter().map(|b| b / Region::BYTES).sum();
    }

    /// Evacuates only what free regions can hold, nursery first, then sparsest. Marks the rest
    /// `NO_EVACUATE`.
    fn select_evacuation(&self, cs: &[Region], full: bool) {
        let free = self.free_regions();
        let nursery_rate = {
            let s = self.sched.lock().unwrap();
            let survivors = f64::max(s.avg_survivor_regions, s.last_survivor_regions as f64);
            f64::min(1.0, survivors / s.nursery_regions.max(1) as f64)
        };
        // Each age may leave one partial region.
        let mut ages: Vec<u8> = cs.iter().map(|r| r.age()).collect();
        ages.sort_unstable();
        ages.dedup();
        let ages = ages.len();
        let estimate = |r: &Region| -> usize {
            if r.has_flag(flags::LIVE_KNOWN)
                || (r.state() != RegionState::Nursery && r.live_bytes() > 0)
            {
                r.live_bytes()
            } else if r.state() == RegionState::Nursery {
                (Region::BYTES as f64 * nursery_rate) as usize
            } else {
                Region::BYTES
            }
        };
        let mut sorted: Vec<(usize, Region)> = cs.iter().map(|r| (estimate(r), *r)).collect();
        // Nursery first in a PGC, then sparsest.
        sorted.sort_by_key(|(e, r)| (full || r.state() != RegionState::Nursery, *e));
        // A global GC may leave a partial region per age. A PGC needs one available.
        let margin = if full {
            usize::min(ages, free / 2) + 1
        } else {
            1
        };
        let mut allowed = free.saturating_sub(margin) * Region::BYTES;
        let mut pinned = 0;
        let mut nursery_in_place = if full {
            0
        } else {
            self.sched
                .lock()
                .unwrap()
                .nursery_regions_to_mark_in_place(free)
        };
        for (e, r) in sorted {
            if nursery_in_place > 0 && r.state() == RegionState::Nursery {
                nursery_in_place -= 1;
                r.set_flag(flags::NO_EVACUATE);
                pinned += 1;
                continue;
            }
            // A PGC always evacuates the nursery, which is mostly garbage.
            let must_evacuate = !full && r.state() == RegionState::Nursery;
            if must_evacuate {
                allowed = allowed.saturating_sub(e);
            } else if e <= allowed {
                allowed -= e;
            } else {
                r.set_flag(flags::NO_EVACUATE);
                pinned += 1;
            }
        }
        if pinned > 0 {
            info!(
                "Regional: marking {} of {} collection-set regions in place ({} free regions, full = {})",
                pinned,
                cs.len(),
                free,
                full
            );
        }
    }

    fn release_copy_forward(&mut self, full: bool, tls: VMWorkerThread) {
        // Release the card claims.
        for c in self.regions.rscl.take_claimed() {
            cards::clear_bits(c, cards::SCANNED);
        }
        let cs = std::mem::take(&mut *self.collection_set.lock().unwrap());
        let gmp = self.gmp_active();
        if gmp {
            // Forward pending GMP entries of moved objects and drop dead ones.
            let fixup = |o: ObjectReference| {
                if !self.regions.in_space(o)
                    || !Region::containing(o).has_flag(flags::IN_CS)
                    || REGIONAL_PGC_MARK.load_atomic::<u8>(o.to_raw_address(), Ordering::SeqCst)
                        != 0
                {
                    Some(o)
                } else if crate::util::object_forwarding::is_forwarded::<VM>(o) {
                    Some(crate::util::object_forwarding::read_forwarding_pointer::<VM>(o))
                } else {
                    None
                }
            };
            self.gmp_unmarked.filter_map_in_place(fixup);
            self.gmp_gray.filter_map_in_place(fixup);
        }
        if !full {
            let (entries, overflowed) = self.regions.rscl.stats();
            debug!("Regional: RSCL {entries} entries, {overflowed} overflowed regions");
        }
        let mut kept = 0;
        let mut non_nursery_evacuated = 0;
        for r in cs {
            if r.has_flag(flags::MARKED_IN_PLACE) {
                // Keep the region and hide dead objects. During a GMP, also clear their GMP mark.
                let gmp_mark = VM::VMObjectModel::LOCAL_MARK_BIT_SPEC;
                let pgc_live = |o: ObjectReference| {
                    REGIONAL_PGC_MARK.load_atomic::<u8>(o.to_raw_address(), Ordering::SeqCst) != 0
                };
                let clear_gmp_mark = |o: ObjectReference| {
                    gmp_mark.store_atomic::<VM, u8>(o, 0, None, Ordering::SeqCst)
                };
                self.regions.scrub_region(r, |o| {
                    let live = pgc_live(o);
                    if !live && gmp && cfg!(feature = "regional_cards") {
                        clear_gmp_mark(o);
                    }
                    live
                });
                if gmp && !cfg!(feature = "regional_cards") {
                    // Object bits don't cover every object, so find marked ones.
                    let mut dead = vec![];
                    RegionSpace::<VM>::for_each_gmp_marked(r, |o| {
                        if !pgc_live(o) {
                            dead.push(o);
                        }
                    });
                    dead.into_iter().for_each(clear_gmp_mark);
                }
                REGIONAL_PGC_MARK.bzero_metadata(r.start(), Region::BYTES);
                r.clear_flag(
                    flags::IN_CS | flags::MARKED_IN_PLACE | flags::LIVE_KNOWN | flags::NO_EVACUATE,
                );
                r.set_state(RegionState::Old);
                kept += 1;
            } else {
                if r.state() != RegionState::Nursery {
                    non_nursery_evacuated += 1;
                }
                self.regions.release_region(r);
            }
        }
        self.non_nursery_evacuated
            .store(non_nursery_evacuated, Ordering::SeqCst);
        // Age the survivors.
        let max_age = self.cs_config.max_age;
        let mut sched = self.sched.lock().unwrap();
        let discard_ratio = sched.bytes_discarded_per_byte_copied();
        let emptiness = sched.avg_copy_forward_emptiness();
        for r in self.regions.regions() {
            if r.state() == RegionState::Survivor {
                r.set_state(RegionState::Old);
            }
            if full {
                r.set_age(max_age); // Global GC survivors are old.
                r.set_flag(flags::LIVE_KNOWN);
                // Nothing left to defragment.
                r.clear_flag(flags::DEFRAG_TARGET);
            } else {
                let previous = r.age();
                r.set_age(u8::min(previous.saturating_add(1), max_age));
                if r.age() == max_age
                    && r.rs_accurate()
                    && r.has_flag(flags::LIVE_KNOWN)
                    && ((Region::BYTES - r.measured_live_bytes()) as f64)
                        < Region::BYTES as f64 * emptiness
                {
                    // Full old regions are not collected, so drop their RSCL.
                    self.regions.rscl.overflow(r);
                }
                if previous < max_age && r.age() == max_age && r.rs_accurate() {
                    // Max-age regions can be merged, so count them as defragmentation work.
                    let live = r.measured_live_bytes();
                    let free = Region::BYTES - live;
                    let recoverable = free.saturating_sub((live as f64 * discard_ratio) as usize);
                    sched.current_macro_defrag_work += usize::min(recoverable, live);
                }
            }
        }
        drop(sched);
        if full {
            // All regions are max age. Carried destinations would age new survivors at once.
            self.regions.destinations.clear();
        } else {
            // Carry unused region ends to the next GC. Without this a small heap loses a region per
            // age on each GC.
            let young_max_age = self.cs_config.young_max_age;
            self.regions
                .destinations
                .finish_collection(|r| r.is_young(young_max_age));
        }
        self.regions.count_live_bytes.store(false, Ordering::SeqCst);
        self.regions.flush_page_resource();
        if full {
            self.clear_dead_common_object_bits();
            self.common.release(tls, true);
            #[cfg(feature = "vo_bit")]
            self.common.scrub_dead_immortal_objects();
        }
        if kept > 0 {
            info!(
                "Regional: {} collection-set regions kept (marked in place)",
                kept
            );
        }
    }
}
