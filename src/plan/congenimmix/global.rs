use super::gc_work::*;
use super::tenure::{TenureConfig, TenurePolicy};
use crate::global_state::GcStatus;
use crate::plan::concurrent::global::ConcurrentPlan;
use crate::plan::concurrent::Pause;
use crate::plan::generational::global::GenerationalPlan;
use crate::plan::global::{BasePlan, CommonPlan, CreateGeneralPlanArgs, CreateSpecificPlanArgs};
use crate::plan::{AllocationSemantics, Plan, PlanConstraints};
use crate::policy::copyspace::CopySpace;
use crate::policy::immix::defrag::StatsForDefrag;
use crate::policy::immix::{ImmixSpace, ImmixSpaceArgs, TRACE_KIND_DEFRAG, TRACE_KIND_FAST};
use crate::policy::space::Space;
use crate::scheduler::*;
use crate::util::alloc::allocators::AllocatorSelector;
use crate::util::constants::LOG_BYTES_IN_PAGE;
use crate::util::copy::*;
use crate::util::gray_pool::GrayPool;
use crate::util::heap::gc_trigger::SpaceStats;
use crate::util::heap::VMRequest;
use crate::util::metadata::log_bit::UnlogBitsOperation;
use crate::util::metadata::side_metadata::spec_defs::{CONGENIMMIX_AGE, CONGENIMMIX_MARK};
use crate::util::{Address, ObjectReference, VMWorkerThread};
use crate::vm::slot::MemorySlice;
use crate::vm::{ActivePlan, Collection, ObjectModel, VMBinding};
use crate::MMTK;
use atomic::Atomic;
use enum_map::EnumMap;
use mmtk_macros::{HasSpaces, PlanTraceObject};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const INITIAL_LIVE_FACTOR: f64 = 0.7;
const INITIAL_NON_LEAF_FACTOR: f64 = 0.4;
const LIVE_PART_HISTORY_WEIGHT: f64 = 0.8;
const KICKOFF_THRESHOLD_BOOST: f64 = 1.10;
const OVER_TRACING_BOOST: f64 = 2.0;
/// Trace-rate bounds, as factors of `congenimmix_concurrent_level`.
const TRACE_RATE_MIN_FACTOR: f64 = 1.0 / 2.0;
const TRACE_RATE_MAX_FACTOR: f64 = 2.0;
const TLH_MAXIMUM_SIZE: usize = 128 * 1024;
/// Longest a mutator waits for marking in one allocation slow path.
const MAX_TAX_WAIT: Duration = Duration::from_millis(5);

/// State updated in pause hooks (single-threaded) and read by mutators.
#[derive(Debug)]
struct CycleStats {
    /// Concurrent-mark model, see `retune_kickoff`.
    bytes_to_trace: usize,
    live_factor: f64,
    non_leaf_factor: f64,
    kickoff_threshold: usize,
    kickoff_buffer: usize,
    old_size_at_global: usize,
    old_free_at_global: usize,
    traced_before_final: usize,
    final_was_exhausted: bool,
    last_scavenge_end: Option<Instant>,
    pause_start: Option<Instant>,
    gc_time_since_global: Duration,
    last_global_end: Option<Instant>,
    avg_gc_ratio: f64,
    excessive_level: u8,
    free_before_global: usize,
}

#[derive(HasSpaces, PlanTraceObject)]
pub struct ConcurrentGenImmix<VM: VMBinding> {
    #[space]
    #[copy_semantics(CopySemantics::PromoteToMature)]
    pub nursery0: CopySpace<VM>,
    #[space]
    #[copy_semantics(CopySemantics::PromoteToMature)]
    pub nursery1: CopySpace<VM>,
    #[post_scan]
    #[space]
    #[copy_semantics(CopySemantics::Mature)]
    pub tenure: ImmixSpace<VM>,
    #[parent]
    pub common: CommonPlan<VM>,

    /// `true` if `nursery1` is the allocate space.
    hi: AtomicBool,
    gc_full_heap: AtomicBool,
    /// Percolate: the next collection is global.
    next_gc_full_heap: AtomicBool,
    /// The next global collection defragments.
    next_gc_aggressive: AtomicBool,
    kickoff_requested: AtomicBool,
    last_gc_was_defrag: AtomicBool,
    current_pause: Atomic<Option<Pause>>,
    previous_pause: Atomic<Option<Pause>>,
    concurrent_marking_active: AtomicBool,
    concurrent_mark_enabled: bool,

    pub(super) remset: GrayPool,
    pub(super) region_remset: Mutex<Vec<Vec<VM::VMMemorySlice>>>,

    pub(super) tenure_mask: AtomicU16,
    pub(super) tenure_policy: Mutex<TenurePolicy>,
    survivor_permille: AtomicUsize,
    /// Allocate plus survivor space, in pages.
    nursery_pages: AtomicUsize,
    nursery_min_pages: AtomicUsize,
    /// Pages resident in the allocate space after the last pause, plus some free room.
    allocate_floor_pages: AtomicUsize,

    promoted_bytes: AtomicUsize,
    scavenge_epoch: AtomicUsize,
    scavenge_survivor_budget: AtomicUsize,
    promotion_limit: AtomicUsize,
    backout: AtomicBool,
    failed_tenure_flag: AtomicBool,
    scavenges_since_percolate: AtomicUsize,
    next_scavenge_will_percolate: AtomicBool,

    traced_bytes: AtomicUsize,
    tax_last_pages: AtomicUsize,
    tax_owed: AtomicUsize,
    stats: Mutex<CycleStats>,
}

pub const CONCURRENT_GEN_IMMIX_CONSTRAINTS: PlanConstraints = PlanConstraints {
    moves_objects: true,
    needs_log_bit: true,
    generational: true,
    barrier: crate::BarrierSelector::SATBBarrier,
    may_trace_duplicate_edges: true,
    max_non_los_default_alloc_bytes: crate::util::rust_util::min_of_usize(
        crate::policy::immix::MAX_IMMIX_OBJECT_SIZE,
        crate::plan::plan_constraints::MAX_NON_LOS_ALLOC_BYTES_COPYING_PLAN,
    ),
    needs_prepare_mutator: true,
    ..PlanConstraints::default()
};

impl<VM: VMBinding> Plan for ConcurrentGenImmix<VM> {
    fn constraints(&self) -> &'static PlanConstraints {
        &CONCURRENT_GEN_IMMIX_CONSTRAINTS
    }

    fn create_copy_config(&'static self) -> CopyConfig<Self::VM> {
        use enum_map::enum_map;
        CopyConfig {
            copy_mapping: enum_map! {
                CopySemantics::Nursery => CopySelector::CopySpace(0),
                CopySemantics::PromoteToMature => CopySelector::ImmixHybrid(0),
                CopySemantics::Mature => CopySelector::ImmixHybrid(0),
                _ => CopySelector::Unused,
            },
            space_mapping: vec![
                (CopySelector::CopySpace(0), &self.nursery0),
                (CopySelector::ImmixHybrid(0), &self.tenure),
            ],
            constraints: &CONCURRENT_GEN_IMMIX_CONSTRAINTS,
        }
    }

    fn collection_required(&self, space_full: bool, space: Option<SpaceStats<Self::VM>>) -> bool {
        let marking = self.concurrent_marking_in_progress();
        if marking {
            if self.common.base.scheduler.work_buckets[WorkBucketStage::Concurrent].is_drained() {
                return true;
            }
            self.pay_allocation_tax();
        }
        if self.allocate_space().reserved_pages() >= self.allocate_budget_pages() {
            return true;
        }
        let triggered_by_nursery = space
            .is_some_and(|s| s.0.common().descriptor == self.allocate_space().common().descriptor);
        if space_full && !triggered_by_nursery {
            self.next_gc_full_heap.store(true, Ordering::SeqCst);
        }
        if self.base().collection_required(self, space_full) {
            return true;
        }
        if self.concurrent_mark_enabled
            && !marking
            && self.previous_pause() != Some(Pause::InitialMark)
            && self.potential_free_bytes() < self.stats.lock().unwrap().kickoff_threshold
        {
            self.kickoff_requested.store(true, Ordering::SeqCst);
            return true;
        }
        false
    }

    fn schedule_collection(&'static self, scheduler: &GCWorkScheduler<VM>) {
        let global = &self.base().global_state;
        let user = global.is_user_triggered_collection();
        let attempts = global.cur_collection_attempts.load(Ordering::SeqCst);
        // A global GC marks the nursery in place, so a failed retry after one scavenges first.
        let retry_global = attempts > 1 && !self.last_collection_full_heap();
        let global_gc = user || retry_global || self.next_gc_full_heap.load(Ordering::SeqCst);
        // The scavenge after a global GC frees the nursery, so it does not percolate.
        let percolate = if self.last_collection_full_heap() {
            None
        } else {
            self.percolate_reason()
        };
        if let Some((reason, aggressive)) = percolate {
            info!("ConcurrentGenImmix: percolate ({reason})");
            if aggressive {
                self.next_gc_aggressive.store(true, Ordering::SeqCst);
            }
        }
        let marking = self.concurrent_marking_in_progress();
        let pause = if marking {
            let drained = scheduler.work_buckets[WorkBucketStage::Concurrent].is_drained();
            if drained || global_gc || percolate.is_some() {
                Pause::FinalMark
            } else {
                Pause::Nursery
            }
        } else if global_gc || percolate.is_some() {
            Pause::Full
        } else if self.kickoff_requested.swap(false, Ordering::SeqCst)
            && !self.last_collection_full_heap()
        {
            Pause::InitialMark
        } else {
            Pause::Nursery
        };
        self.kickoff_requested.store(false, Ordering::SeqCst);
        if pause == Pause::Nursery {
            self.scavenges_since_percolate
                .fetch_add(1, Ordering::SeqCst);
        } else if pause != Pause::InitialMark {
            self.scavenges_since_percolate.store(0, Ordering::SeqCst);
        }
        self.current_pause.store(Some(pause), Ordering::SeqCst);
        self.gc_full_heap
            .store(pause != Pause::Nursery, Ordering::SeqCst);
        info!("ConcurrentGenImmix: {:?}", pause);

        match pause {
            Pause::Nursery => {
                self.set_ref_closure_buckets_enabled(true);
                scheduler.schedule_common_work::<ConcurrentGenImmixNurseryContext<VM>>(self);
                scheduler.work_buckets[WorkBucketStage::Closure]
                    .add(ConcurrentGenImmixProcessRemset::<VM>::default());
            }
            Pause::InitialMark => self.schedule_initial_mark(scheduler),
            Pause::FinalMark => self.schedule_final_mark(scheduler),
            Pause::Full => {
                self.set_ref_closure_buckets_enabled(true);
                let in_defrag = self.tenure.decide_whether_to_defrag(
                    global.is_emergency_collection()
                        || self.next_gc_aggressive.load(Ordering::SeqCst),
                    true,
                    attempts,
                    user,
                    *self.base().options.full_heap_system_gc,
                );
                if in_defrag {
                    scheduler
                        .schedule_common_work::<ConcurrentGenImmixFullContext<VM, TRACE_KIND_DEFRAG>>(self);
                } else {
                    scheduler
                        .schedule_common_work::<ConcurrentGenImmixFullContext<VM, TRACE_KIND_FAST>>(
                            self,
                        );
                }
            }
            Pause::RefCount | Pause::Increment => unreachable!(),
        }
    }

    fn get_allocator_mapping(&self) -> &'static EnumMap<AllocationSemantics, AllocatorSelector> {
        &super::mutator::ALLOCATOR_MAPPING
    }

    fn prepare(&mut self, tls: VMWorkerThread) {
        let pause = self.current_pause().unwrap();
        match pause {
            Pause::Nursery => {
                self.allocate_space().prepare(true);
                self.survivor_space().prepare(false);
                if !self.concurrent_marking_in_progress() {
                    self.common.los.prepare(false);
                }
                self.set_old_spaces_all_live(true);
                self.tenure_mask.store(
                    self.tenure_policy.lock().unwrap().tenure_mask(),
                    Ordering::SeqCst,
                );
                self.promoted_bytes.store(0, Ordering::SeqCst);
                self.scavenge_epoch.fetch_add(1, Ordering::SeqCst);
                self.scavenge_survivor_budget
                    .store(self.survivor_budget_pages(), Ordering::SeqCst);
                self.promotion_limit
                    .store(self.tenure_free_bytes(), Ordering::SeqCst);
                self.backout.store(false, Ordering::SeqCst);
            }
            Pause::InitialMark => {
                let stats = StatsForDefrag::new(self);
                self.tenure
                    .prepare(true, Some(stats), UnlogBitsOperation::NoOp);
                self.common.prepare(tls, true);
            }
            Pause::FinalMark => {}
            Pause::Full => {
                self.tenure.prepare(
                    true,
                    Some(StatsForDefrag::new(self)),
                    UnlogBitsOperation::NoOp,
                );
                self.common.prepare(tls, true);
                self.set_nursery_marking_in_place(true);
            }
            Pause::RefCount | Pause::Increment => unreachable!(),
        }
    }

    fn prepare_worker(&self, worker: &mut GCWorker<VM>) {
        unsafe { worker.get_copy_context_mut().copy[0].assume_init_mut() }
            .rebind(self.survivor_space());
    }

    fn release(&mut self, tls: VMWorkerThread) {
        let pause = self.current_pause().unwrap();
        match pause {
            Pause::Nursery => {
                self.allocate_space().release();
                if !self.concurrent_marking_in_progress() {
                    // Forget array slices in the young large objects about to be freed.
                    let dying = self.common.los.unreached_young_ranges();
                    if !dying.is_empty() {
                        use crate::vm::slot::MemorySlice;
                        self.region_remset.lock().unwrap().retain_mut(|chunk| {
                            chunk.retain(|s| !dying.iter().any(|r| r.contains(&s.start())));
                            !chunk.is_empty()
                        });
                    }
                    self.common.los.release(false);
                }
                self.set_old_spaces_all_live(false);
                self.hi
                    .store(!self.hi.load(Ordering::SeqCst), Ordering::SeqCst);
            }
            Pause::InitialMark => {
                // SATB: every old object takes the barrier on its first write in this cycle.
                // Done after the kickoff trace, which uses the unlog bits.
                self.tenure.set_side_log_bits();
                self.common.get_nonmoving().set_side_log_bits();
                self.common.set_side_log_bits();
                self.clear_nursery_marks();
            }
            Pause::FinalMark => {
                self.remset
                    .filter_map_in_place(|o| if o.is_live() { Some(o) } else { None });
                self.region_remset.lock().unwrap().retain_mut(|chunk| {
                    chunk.retain(|s| s.object().is_none_or(|o| o.is_live()));
                    !chunk.is_empty()
                });
                self.tenure.release(true, UnlogBitsOperation::NoOp);
                self.common.release(tls, true);
                self.clear_nursery_marks();
            }
            Pause::Full => {
                // Mutators flush their barrier buffers during root scanning, after prepare.
                // Rebuilt after the closure.
                let _ = self.remset.take_all();
                self.region_remset.lock().unwrap().clear();
                self.tenure.release(true, UnlogBitsOperation::BulkSet);
                self.common.release(tls, true);
                self.set_nursery_marking_in_place(false);
                self.clear_nursery_marks();
            }
            Pause::RefCount | Pause::Increment => unreachable!(),
        }
        for w in &self.common.base.scheduler.worker_group.workers_shared {
            let result = w
                .designated_work
                .push(Box::new(FlushConcurrentGenImmixStats));
            debug_assert!(result.is_ok());
        }
    }

    fn on_pause_start(&self, mmtk: &'static MMTK<VM>) {
        let pause = self.current_pause().unwrap();
        let marking = self.concurrent_marking_in_progress();
        self.stats.lock().unwrap().pause_start = Some(Instant::now());
        match pause {
            Pause::Full => {
                debug_assert!(!marking);
                self.stats.lock().unwrap().free_before_global = self.get_available_pages();
            }
            Pause::InitialMark => debug_assert!(!marking),
            Pause::Nursery => {}
            Pause::FinalMark => {
                debug_assert!(marking);
                for mutator in <VM as VMBinding>::VMActivePlan::mutators() {
                    mutator.barrier.flush();
                }
                {
                    let mut s = self.stats.lock().unwrap();
                    s.free_before_global = self.get_available_pages();
                    s.traced_before_final = self.traced_bytes.load(Ordering::SeqCst);
                    s.final_was_exhausted =
                        mmtk.scheduler.work_buckets[WorkBucketStage::Concurrent].is_drained();
                }
                self.set_concurrent_marking_state(false);
                let leftover =
                    mmtk.scheduler.work_buckets[WorkBucketStage::Concurrent].drain_all_packets();
                mmtk.scheduler.work_buckets[WorkBucketStage::FinishConcurrentWork]
                    .bulk_add(leftover);
            }
            Pause::RefCount | Pause::Increment => unreachable!(),
        }
        let starts_cycle = matches!(pause, Pause::Full | Pause::InitialMark)
            || (pause == Pause::Nursery && !marking);
        if starts_cycle {
            mmtk.gc_trigger.policy.on_gc_start(mmtk);
        }
    }

    fn on_pause_end(&mut self, mmtk: &'static MMTK<VM>, tls: VMWorkerThread) {
        let pause = self.current_pause().unwrap();
        self.last_gc_was_defrag
            .store(self.tenure.end_of_gc(), Ordering::Relaxed);
        let now = Instant::now();
        let pause_time = {
            let mut s = self.stats.lock().unwrap();
            let t = s.pause_start.take().map_or(Duration::ZERO, |p| now - p);
            // Explicit GCs count as mutator time.
            if !self.base().global_state.is_user_triggered_collection() {
                s.gc_time_since_global += t;
            }
            t
        };

        match pause {
            Pause::Nursery => self.end_scavenge(now, pause_time),
            Pause::InitialMark => {
                self.traced_bytes.store(0, Ordering::SeqCst);
                self.tax_owed.store(0, Ordering::SeqCst);
                self.tax_last_pages
                    .store(self.allocate_space().reserved_pages(), Ordering::SeqCst);
                self.set_concurrent_marking_state(true);
            }
            Pause::FinalMark => {
                let b = &mmtk.scheduler.work_buckets[WorkBucketStage::Concurrent];
                assert!(b.is_empty(), "Concurrent bucket not empty after FinalMark");
                self.end_global(true, now);
            }
            Pause::Full => self.end_global(false, now),
            Pause::RefCount | Pause::Increment => unreachable!(),
        }

        self.common.on_pause_end(tls);
        let min_free = (TLH_MAXIMUM_SIZE >> LOG_BYTES_IN_PAGE)
            + self.nursery_pages() * *self.base().options.congenimmix_survivor_min_percent / 100;
        self.allocate_floor_pages.store(
            self.allocate_space().reserved_pages() + min_free,
            Ordering::SeqCst,
        );
        let ends_cycle = matches!(pause, Pause::Full | Pause::FinalMark)
            || (pause == Pause::Nursery && !self.concurrent_marking_in_progress());
        if ends_cycle {
            mmtk.gc_trigger.policy.on_gc_end(mmtk);
        }
        self.previous_pause.store(Some(pause), Ordering::SeqCst);
        self.current_pause.store(None, Ordering::SeqCst);
    }

    fn last_collection_was_exhaustive(&self) -> bool {
        self.previous_pause() == Some(Pause::Full)
            && self
                .tenure
                .is_last_gc_exhaustive(self.last_gc_was_defrag.load(Ordering::Relaxed))
    }

    fn current_gc_may_move_object(&self) -> bool {
        matches!(
            self.current_pause(),
            Some(Pause::Nursery) | Some(Pause::Full)
        )
    }

    fn get_collection_reserved_pages(&self) -> usize {
        // Copies cannot fail, so reserve room for the whole allocate space to survive.
        self.allocate_space().reserved_pages() + self.tenure.defrag_headroom_pages()
    }

    fn get_used_pages(&self) -> usize {
        self.nursery0.reserved_pages()
            + self.nursery1.reserved_pages()
            + self.tenure.reserved_pages()
            + self.common.get_used_pages()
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
    fn generational(&self) -> Option<&dyn GenerationalPlan<VM = VM>> {
        Some(self)
    }
    fn concurrent(&self) -> Option<&dyn ConcurrentPlan<VM = VM>> {
        Some(self)
    }
    fn notify_emergency_collection(&self) {
        // After a global GC, the nursery (marked in place) still has to be scavenged.
        if !self.last_collection_full_heap() {
            self.next_gc_full_heap.store(true, Ordering::SeqCst);
        }
        self.next_gc_aggressive.store(true, Ordering::SeqCst);
    }

    fn on_collection_initialized(&'static self, _mmtk: &'static MMTK<VM>) {
        // New old-space objects start logged, so the scavenger scans them.
        {
            use crate::plan::global::HasSpaces;
            let nurseries = [
                self.nursery0.common().descriptor,
                self.nursery1.common().descriptor,
            ];
            self.for_each_space(&mut |space: &dyn Space<VM>| {
                if !nurseries.contains(&space.common().descriptor) {
                    space.set_allocate_logged(true);
                }
            });
        }
        let heap = self
            .base()
            .gc_trigger
            .policy
            .get_current_heap_size_in_pages();
        let options = &self.base().options;
        let min = usize::max(1, heap * *options.congenimmix_nursery_min_percent / 100);
        self.nursery_min_pages.store(min, Ordering::SeqCst);
        self.nursery_pages.store(min, Ordering::SeqCst);
        let mut policy = self.tenure_policy.lock().unwrap();
        *policy = TenurePolicy::new(
            policy.config,
            *options.congenimmix_initial_tenure_age,
            min << LOG_BYTES_IN_PAGE,
        );
        self.survivor_permille
            .store((policy.survivor_ratio * 1000.0) as usize, Ordering::SeqCst);
        self.tenure_mask
            .store(policy.tenure_mask(), Ordering::SeqCst);
        drop(policy);
        self.retune_kickoff(None);
    }
}

impl<VM: VMBinding> GenerationalPlan for ConcurrentGenImmix<VM> {
    fn is_current_gc_nursery(&self) -> bool {
        !self.gc_full_heap.load(Ordering::SeqCst)
    }
    fn is_object_in_nursery(&self, object: ObjectReference) -> bool {
        self.nursery0.in_space(object) || self.nursery1.in_space(object)
    }
    fn is_address_in_nursery(&self, addr: Address) -> bool {
        self.nursery0.address_in_space(addr) || self.nursery1.address_in_space(addr)
    }
    fn get_mature_physical_pages_available(&self) -> usize {
        self.tenure.available_physical_pages()
    }
    fn get_mature_reserved_pages(&self) -> usize {
        self.tenure.reserved_pages()
    }
    fn last_collection_full_heap(&self) -> bool {
        matches!(
            self.previous_pause(),
            Some(Pause::Full) | Some(Pause::FinalMark)
        )
    }
    fn force_full_heap_collection(&self) {
        self.next_gc_full_heap.store(true, Ordering::SeqCst);
    }
}

impl<VM: VMBinding> ConcurrentPlan for ConcurrentGenImmix<VM> {
    fn concurrent_work_in_progress(&self) -> bool {
        self.concurrent_marking_in_progress()
    }
    fn current_pause(&self) -> Option<Pause> {
        self.current_pause.load(Ordering::SeqCst)
    }
    fn on_concurrent_work_interrupted(&self) {
        self.common.base.scheduler.work_buckets[WorkBucketStage::Concurrent].set_enabled(false);
    }
    fn on_concurrent_work_drained(&self) {}
}

impl<VM: VMBinding> ConcurrentGenImmix<VM> {
    pub fn new(args: CreateGeneralPlanArgs<VM>) -> Self {
        let spec = crate::util::metadata::extract_side_metadata(&[
            *VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC,
        ]);
        let mut plan_args = CreateSpecificPlanArgs {
            global_args: args,
            constraints: &CONCURRENT_GEN_IMMIX_CONSTRAINTS,
            global_side_metadata_specs:
                crate::util::metadata::side_metadata::SideMetadataContext::new_global_specs(&spec),
        };
        let options = plan_args.global_args.options.clone();

        let nursery0 = CopySpace::new_with_local_specs(
            plan_args.get_nursery_space_args("nursery0", true, false, VMRequest::discontiguous()),
            false,
            vec![CONGENIMMIX_AGE, CONGENIMMIX_MARK],
        )
        .with_in_place_mark(CONGENIMMIX_MARK);
        let nursery1 = CopySpace::new_with_local_specs(
            plan_args.get_nursery_space_args("nursery1", true, false, VMRequest::discontiguous()),
            false,
            vec![CONGENIMMIX_AGE, CONGENIMMIX_MARK],
        )
        .with_in_place_mark(CONGENIMMIX_MARK);
        let tenure = ImmixSpace::new(
            plan_args.get_mature_space_args("tenure", true, false, VMRequest::discontiguous()),
            ImmixSpaceArgs {
                mixed_age: false,
                never_move_objects: false,
            },
        );
        let common = CommonPlan::new(plan_args);
        // Size the nursery now: allocation may start before `initialize_collection`, and a
        // one-page nursery would ask for a collection that cannot run yet.
        let heap = common
            .base
            .gc_trigger
            .policy
            .get_current_heap_size_in_pages();
        let nursery_min = usize::max(1, heap * *options.congenimmix_nursery_min_percent / 100);

        let config = TenureConfig {
            strategy_fixed: *options.congenimmix_tenure_fixed,
            fixed_age: *options.congenimmix_tenure_fixed_age as u8,
            strategy_adaptive: *options.congenimmix_tenure_adaptive,
            strategy_lookback: *options.congenimmix_tenure_lookback,
            strategy_history: *options.congenimmix_tenure_history,
            survival_threshold: *options.congenimmix_tenure_survival_threshold_percent as f64
                / 100.0,
            tilt: *options.congenimmix_tilt,
            survivor_min: *options.congenimmix_survivor_min_percent as f64 / 100.0,
            survivor_max: *options.congenimmix_survivor_max_percent as f64 / 100.0,
            tilt_max_change: *options.congenimmix_tilt_max_change_percent as f64 / 100.0,
            gc_threads: *options.threads,
            dnss: *options.congenimmix_dnss,
        };
        // The nursery size is known in `on_collection_initialized`.
        let policy = TenurePolicy::new(
            config,
            *options.congenimmix_initial_tenure_age,
            nursery_min << LOG_BYTES_IN_PAGE,
        );
        let survivor_permille = (policy.survivor_ratio * 1000.0) as usize;
        let mask = policy.tenure_mask();

        ConcurrentGenImmix {
            nursery0,
            nursery1,
            tenure,
            common,
            hi: AtomicBool::new(false),
            gc_full_heap: AtomicBool::new(false),
            next_gc_full_heap: AtomicBool::new(false),
            next_gc_aggressive: AtomicBool::new(false),
            kickoff_requested: AtomicBool::new(false),
            last_gc_was_defrag: AtomicBool::new(false),
            current_pause: Atomic::new(None),
            previous_pause: Atomic::new(None),
            concurrent_marking_active: AtomicBool::new(false),
            concurrent_mark_enabled: *options.congenimmix_concurrent_mark,
            remset: GrayPool::default(),
            region_remset: Mutex::new(vec![]),
            tenure_mask: AtomicU16::new(mask),
            tenure_policy: Mutex::new(policy),
            survivor_permille: AtomicUsize::new(survivor_permille),
            nursery_pages: AtomicUsize::new(nursery_min),
            nursery_min_pages: AtomicUsize::new(nursery_min),
            allocate_floor_pages: AtomicUsize::new(0),
            promoted_bytes: AtomicUsize::new(0),
            scavenge_epoch: AtomicUsize::new(0),
            scavenge_survivor_budget: AtomicUsize::new(0),
            promotion_limit: AtomicUsize::new(usize::MAX),
            backout: AtomicBool::new(false),
            failed_tenure_flag: AtomicBool::new(false),
            scavenges_since_percolate: AtomicUsize::new(0),
            next_scavenge_will_percolate: AtomicBool::new(false),
            traced_bytes: AtomicUsize::new(0),
            tax_last_pages: AtomicUsize::new(0),
            tax_owed: AtomicUsize::new(0),
            stats: Mutex::new(CycleStats {
                bytes_to_trace: 0,
                live_factor: INITIAL_LIVE_FACTOR,
                non_leaf_factor: INITIAL_NON_LEAF_FACTOR,
                kickoff_threshold: 0,
                kickoff_buffer: 0,
                old_size_at_global: 0,
                old_free_at_global: 0,
                traced_before_final: 0,
                final_was_exhausted: false,
                last_scavenge_end: None,
                pause_start: None,
                gc_time_since_global: Duration::ZERO,
                last_global_end: None,
                avg_gc_ratio: 0.0,
                excessive_level: 0,
                free_before_global: 0,
            }),
        }
    }

    pub fn allocate_space(&self) -> &CopySpace<VM> {
        if self.hi.load(Ordering::SeqCst) {
            &self.nursery1
        } else {
            &self.nursery0
        }
    }

    pub fn survivor_space(&self) -> &CopySpace<VM> {
        if self.hi.load(Ordering::SeqCst) {
            &self.nursery0
        } else {
            &self.nursery1
        }
    }

    fn nursery_max_pages(&self) -> usize {
        let heap = self
            .base()
            .gc_trigger
            .policy
            .get_current_heap_size_in_pages();
        usize::max(
            self.nursery_min_pages.load(Ordering::Relaxed),
            heap * *self.base().options.congenimmix_nursery_max_percent / 100,
        )
    }

    fn nursery_pages(&self) -> usize {
        usize::min(
            self.nursery_pages.load(Ordering::Relaxed),
            self.nursery_max_pages(),
        )
    }

    fn survivor_budget_pages(&self) -> usize {
        usize::max(
            1,
            self.nursery_pages() * self.survivor_permille.load(Ordering::Relaxed) / 1000,
        )
    }

    /// `nursery * (1 - survivor ratio)`. Includes the survivors of the last scavenge.
    fn allocate_budget_pages(&self) -> usize {
        let budget =
            self.nursery_pages() * (1000 - self.survivor_permille.load(Ordering::Relaxed)) / 1000;
        usize::max(
            1,
            usize::max(budget, self.allocate_floor_pages.load(Ordering::Relaxed)),
        )
    }

    pub(super) fn survivor_space_full(&self) -> bool {
        self.survivor_space().reserved_pages()
            >= self.scavenge_survivor_budget.load(Ordering::Relaxed)
    }

    /// Returns `false` if the tenure space is full. Workers claim in chunks.
    pub(super) fn reserve_promotion(&self, bytes: usize) -> bool {
        const CHUNK: usize = 256 * 1024;
        thread_local! {
            static LOCAL: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
        }
        let epoch = self.scavenge_epoch.load(Ordering::Relaxed);
        let (e, left) = LOCAL.get();
        let left = if e == epoch { left } else { 0 };
        if left >= bytes {
            LOCAL.set((epoch, left - bytes));
            return true;
        }
        let limit = self.promotion_limit.load(Ordering::Relaxed);
        for claim in [usize::max(CHUNK, bytes), bytes] {
            let before = self.promoted_bytes.fetch_add(claim, Ordering::Relaxed);
            if before + claim <= limit {
                LOCAL.set((epoch, left + claim - bytes));
                return true;
            }
            self.promoted_bytes.fetch_sub(claim, Ordering::Relaxed);
        }
        LOCAL.set((epoch, left));
        false
    }

    /// Neither survivor nor tenure space had room. The next collection is global.
    pub(super) fn raise_backout(&self) {
        self.backout.store(true, Ordering::Relaxed);
    }

    fn set_nursery_marking_in_place(&self, marking: bool) {
        self.nursery0.set_marking_in_place(marking);
        self.nursery1.set_marking_in_place(marking);
    }

    fn clear_nursery_marks(&self) {
        self.nursery0.bzero_metadata(&CONGENIMMIX_MARK);
        self.nursery1.bzero_metadata(&CONGENIMMIX_MARK);
    }

    fn set_old_spaces_all_live(&self, all_live: bool) {
        self.tenure.set_all_live(all_live);
        self.common.get_los().set_all_live(all_live);
        self.common.get_nonmoving().set_all_live(all_live);
    }

    fn end_scavenge(&self, now: Instant, pause_time: Duration) {
        let nursery = self.nursery_pages() << LOG_BYTES_IN_PAGE;
        let survivors = self.allocate_space().reserved_pages() << LOG_BYTES_IN_PAGE;
        let mut policy = self.tenure_policy.lock().unwrap();
        policy.on_scavenge_end(nursery, survivors);
        let last = *policy.last();
        self.survivor_permille
            .store((policy.survivor_ratio * 1000.0) as usize, Ordering::SeqCst);
        let interval = {
            let mut s = self.stats.lock().unwrap();
            let interval = s
                .last_scavenge_end
                .map_or(Duration::ZERO, |e| now.saturating_duration_since(e));
            s.last_scavenge_end = Some(now);
            interval
        };
        let new_nursery = policy.resize_nursery(
            self.nursery_pages(),
            self.nursery_min_pages.load(Ordering::Relaxed),
            self.nursery_max_pages(),
            pause_time.as_micros() as u64,
            interval.as_micros() as u64,
        );
        self.nursery_pages.store(new_nursery, Ordering::SeqCst);
        let avg_tenure = policy.avg_tenure_bytes as usize;
        trace!("ConcurrentGenImmix tenure policy: {:?}", *policy);
        drop(policy);

        let threshold = *self.base().options.congenimmix_failed_tenure_threshold;
        if last.failed_tenure_count > 0 && last.failed_tenure_bytes >= threshold {
            self.failed_tenure_flag.store(true, Ordering::SeqCst);
        }
        let will_percolate = self.failed_tenure_flag.load(Ordering::SeqCst)
            || self.backout.load(Ordering::SeqCst)
            || self.tenure_free_bytes() < avg_tenure;
        self.next_scavenge_will_percolate
            .store(will_percolate, Ordering::SeqCst);
        if self.concurrent_marking_in_progress() {
            let pages = self.allocate_space().reserved_pages();
            self.tax_last_pages.store(pages, Ordering::SeqCst);
        }
    }

    fn tenure_free_bytes(&self) -> usize {
        let nursery_used = self.nursery0.reserved_pages() + self.nursery1.reserved_pages();
        let old_used = self.get_used_pages().saturating_sub(nursery_used);
        let old_size = self.get_total_pages().saturating_sub(self.nursery_pages());
        usize::min(
            self.tenure.available_physical_pages(),
            old_size.saturating_sub(old_used),
        ) << LOG_BYTES_IN_PAGE
    }

    fn old_size_bytes(&self) -> usize {
        self.get_total_pages().saturating_sub(self.nursery_pages()) << LOG_BYTES_IN_PAGE
    }

    /// Why the next collection must be global, and whether it is aggressive.
    fn percolate_reason(&self) -> Option<(&'static str, bool)> {
        let aggressive = self.scavenges_since_percolate.load(Ordering::SeqCst) <= 1;
        if self.backout.load(Ordering::SeqCst) {
            return Some(("aborted scavenge", false));
        }
        if self.failed_tenure_flag.load(Ordering::SeqCst) {
            return Some(("failed tenure", aggressive));
        }
        let policy = self.tenure_policy.lock().unwrap();
        let avg_tenure = policy.avg_tenure_bytes as usize;
        drop(policy);
        let free = self.tenure_free_bytes();
        if free < avg_tenure {
            return Some(("insufficient tenure space", false));
        }
        if !self.concurrent_mark_enabled && self.stats.lock().unwrap().old_size_at_global > 0 {
            let s = self.stats.lock().unwrap();
            let (old_at_global, free_at_global) = (s.old_size_at_global, s.old_free_at_global);
            drop(s);
            let mid = (30.0 + 60.0) / 200.0;
            if avg_tenure > free && free_at_global as f64 > old_at_global as f64 * mid {
                return Some(("prevent tenure expand", false));
            }
            let old = self.old_size_bytes();
            let prev_used = old_at_global.saturating_sub(free_at_global);
            if old > old_at_global && (old as f64 * 0.6) < old.saturating_sub(prev_used) as f64 {
                return Some(("met projected tenure max free", false));
            }
        }
        None
    }

    fn end_global(&self, concurrent: bool, now: Instant) {
        let old = self.old_size_bytes();
        let free = self.tenure_free_bytes();
        let user = self.base().global_state.is_user_triggered_collection();
        {
            let mut s = self.stats.lock().unwrap();
            // Only a completed concurrent cycle updates the model.
            if concurrent && !user && old > 0 {
                let live = old.saturating_sub(free);
                s.live_factor = weighted(s.live_factor, live as f64 / old as f64);
                let mut traced = s.traced_before_final;
                if !s.final_was_exhausted {
                    traced = self.traced_bytes.load(Ordering::SeqCst);
                }
                if live > 0 {
                    s.non_leaf_factor = weighted(s.non_leaf_factor, traced as f64 / live as f64);
                }
            }
            s.old_size_at_global = old;
            s.old_free_at_global = free;
        }
        let traced = concurrent.then(|| {
            let s = self.stats.lock().unwrap();
            (
                s.traced_before_final,
                self.traced_bytes.load(Ordering::SeqCst),
                s.final_was_exhausted,
            )
        });
        self.retune_kickoff(if user { None } else { traced });
        self.check_excessive_gc(now);

        let compact = concurrent && self.should_compact(old, free);
        self.next_gc_full_heap.store(compact, Ordering::SeqCst);
        if !compact {
            self.next_gc_aggressive.store(false, Ordering::SeqCst);
            self.failed_tenure_flag.store(false, Ordering::SeqCst);
        }
        self.backout.store(false, Ordering::SeqCst);
        self.next_scavenge_will_percolate
            .store(false, Ordering::SeqCst);
    }

    /// A concurrent cycle cannot defragment, so a Full GC follows it.
    fn should_compact(&self, old: usize, free: usize) -> bool {
        self.next_gc_aggressive.load(Ordering::SeqCst)
            || self.failed_tenure_flag.load(Ordering::SeqCst)
            || (old > 0 && (free as f64) < old as f64 * 0.04)
    }

    /// `traced` is (concurrent bytes, total bytes, exhausted).
    fn retune_kickoff(&self, traced: Option<(usize, usize, bool)>) {
        let old = self.old_size_bytes();
        let mut s = self.stats.lock().unwrap();
        let estimate = (old as f64 * s.live_factor * s.non_leaf_factor) as usize;
        s.bytes_to_trace = match traced {
            _ if s.kickoff_threshold == 0 => estimate,
            Some((concurrent, _, true)) => {
                weighted(s.bytes_to_trace as f64, concurrent as f64) as usize
            }
            Some((_, total, false)) => total,
            None => estimate,
        };
        let level = usize::max(1, *self.base().options.congenimmix_concurrent_level);
        let ko = s.bytes_to_trace / level;
        s.kickoff_threshold = (ko as f64 * KICKOFF_THRESHOLD_BOOST) as usize;
        s.kickoff_buffer = s.kickoff_threshold - ko;
    }

    /// Global collections that take most of the time and free almost nothing escalate to an
    /// aggressive collection, then to out of memory.
    fn check_excessive_gc(&self, now: Instant) {
        let opts = &self.base().options;
        let mut s = self.stats.lock().unwrap();
        if self.base().global_state.is_user_triggered_collection()
            || self.base().gc_trigger.policy.can_heap_size_grow()
        {
            return;
        }
        let elapsed = s.last_global_end.map(|e| now.saturating_duration_since(e));
        s.last_global_end = Some(now);
        let gc = std::mem::take(&mut s.gc_time_since_global);
        let Some(elapsed) = elapsed.filter(|e| !e.is_zero()) else {
            return;
        };
        let ratio = 100.0 * gc.as_secs_f64() / elapsed.as_secs_f64();
        s.avg_gc_ratio = ratio * 0.95 + s.avg_gc_ratio * 0.05;
        if s.avg_gc_ratio <= *opts.congenimmix_excessive_gc_ratio as f64 {
            return;
        }
        let reclaimed = self
            .get_available_pages()
            .saturating_sub(s.free_before_global);
        let total = usize::max(1, self.get_total_pages());
        if reclaimed * 100 > total * *opts.congenimmix_excessive_gc_free_percent {
            return;
        }
        if s.excessive_level == 0 {
            s.excessive_level = 1;
            self.next_gc_aggressive.store(true, Ordering::SeqCst);
        } else {
            s.excessive_level = 0;
            drop(s);
            warn!("ConcurrentGenImmix: excessive GC");
            <VM as VMBinding>::VMCollection::out_of_memory(
                crate::util::VMThread::UNINITIALIZED,
                crate::util::alloc::AllocationError::HeapOutOfMemory,
            );
        }
    }

    pub fn concurrent_marking_in_progress(&self) -> bool {
        self.concurrent_marking_active.load(Ordering::Acquire)
    }

    pub(super) fn is_concurrent_marking_active(&self) -> bool {
        self.concurrent_marking_active.load(Ordering::SeqCst)
    }

    pub(super) fn current_pause_kind(&self) -> Option<Pause> {
        self.current_pause.load(Ordering::SeqCst)
    }

    pub(super) fn add_traced_bytes(&self, bytes: usize) {
        self.traced_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    fn previous_pause(&self) -> Option<Pause> {
        self.previous_pause.load(Ordering::SeqCst)
    }

    #[cfg(all(test, feature = "mock_test"))]
    pub fn last_pause(&self) -> Option<Pause> {
        self.previous_pause()
    }

    fn set_concurrent_marking_state(&self, active: bool) {
        use crate::plan::global::HasSpaces;
        self.for_each_space(&mut |space: &dyn Space<VM>| space.set_allocate_as_live(active));
        self.concurrent_marking_active
            .store(active, Ordering::SeqCst);
    }

    fn set_ref_closure_buckets_enabled(&self, enabled: bool) {
        let s = &self.common.base.scheduler;
        s.work_buckets[WorkBucketStage::VMRefClosure].set_enabled(enabled);
        s.work_buckets[WorkBucketStage::WeakRefClosure].set_enabled(enabled);
        s.work_buckets[WorkBucketStage::FinalRefClosure].set_enabled(enabled);
        s.work_buckets[WorkBucketStage::SoftRefClosure].set_enabled(enabled);
        s.work_buckets[WorkBucketStage::PhantomRefClosure].set_enabled(enabled);
    }

    /// Free bytes expected before the old space fills.
    fn potential_free_bytes(&self) -> usize {
        let policy = self.tenure_policy.lock().unwrap();
        if policy.scavenges == 0 {
            return usize::MAX;
        }
        let promo = if policy.avg_tenure_bytes == 0.0 {
            1
        } else {
            usize::max(1, policy.expected_promotion_bytes())
        };
        let initial_free = policy.avg_initial_free as usize;
        drop(policy);
        let headroom = self.stats.lock().unwrap().old_free_at_global as f64
            * *self.base().options.congenimmix_kickoff_headroom_percent as f64
            / 100.0;
        let mut remaining = if self.next_scavenge_will_percolate.load(Ordering::SeqCst) {
            0
        } else {
            self.tenure_free_bytes() / promo
        };
        remaining = remaining.saturating_sub(f64::max(headroom / promo as f64, 1.0) as usize);
        let nursery_free = self
            .allocate_budget_pages()
            .saturating_sub(self.allocate_space().reserved_pages())
            << LOG_BYTES_IN_PAGE;
        nursery_free.saturating_add(initial_free.saturating_mul(remaining))
    }

    fn pay_allocation_tax(&self) {
        if !*self.base().options.congenimmix_allocation_tax
            || crate::scheduler::current_worker_ordinal().is_some()
        {
            return;
        }
        let pages = self.allocate_space().reserved_pages();
        let last = self.tax_last_pages.swap(pages, Ordering::Relaxed);
        let allocated = pages.saturating_sub(last) << LOG_BYTES_IN_PAGE;
        if allocated == 0 {
            return;
        }
        let (target, buffer) = {
            let s = self.stats.lock().unwrap();
            (s.bytes_to_trace, s.kickoff_buffer)
        };
        let normal = *self.base().options.congenimmix_concurrent_level as f64;
        let done = self.traced_bytes.load(Ordering::Relaxed);
        let remaining_free = self.potential_free_bytes().saturating_sub(buffer);
        let rate = if remaining_free > 0 && done < target {
            let mut rate = (target - done) as f64 / remaining_free as f64;
            if rate > normal {
                rate = f64::min(
                    rate + (rate - normal) * OVER_TRACING_BOOST,
                    normal * TRACE_RATE_MAX_FACTOR,
                );
            } else {
                rate = f64::max(rate, normal * TRACE_RATE_MIN_FACTOR);
            }
            rate
        } else {
            normal * TRACE_RATE_MAX_FACTOR
        };
        let owed = self
            .tax_owed
            .fetch_add((allocated as f64 * rate) as usize, Ordering::Relaxed)
            + (allocated as f64 * rate) as usize;
        let start = Instant::now();
        let concurrent = &self.common.base.scheduler.work_buckets[WorkBucketStage::Concurrent];
        while self.traced_bytes.load(Ordering::Relaxed) < owed
            && start.elapsed() < MAX_TAX_WAIT
            && self.base().global_state.gc_status.load() == GcStatus::InConcurrentGC
            && !concurrent.is_drained()
        {
            std::thread::yield_now();
        }
    }

    fn schedule_initial_mark(&'static self, scheduler: &GCWorkScheduler<VM>) {
        use crate::scheduler::gc_work::{Prepare, Release, StopMutators};
        self.set_ref_closure_buckets_enabled(false);
        scheduler.work_buckets[WorkBucketStage::Unconstrained]
            .add(StopMutators::<ConcurrentGenImmixInitialMarkContext<VM>>::new());
        scheduler.work_buckets[WorkBucketStage::Prepare].add(Prepare::<
            ConcurrentGenImmixInitialMarkContext<VM>,
        >::new(self));
        scheduler.work_buckets[WorkBucketStage::Closure].add(ConcurrentGenImmixScanRemset::<
            ConcurrentGenImmixKickoffTrace<VM>,
        >::default());
        scheduler.work_buckets[WorkBucketStage::Release].add(Release::<
            ConcurrentGenImmixInitialMarkContext<VM>,
        >::new(self));
    }

    fn schedule_final_mark(&'static self, scheduler: &GCWorkScheduler<VM>) {
        use crate::plan::tracing::gc_work::weakref::VMProcessWeakRefs;
        use crate::scheduler::gc_work::{Release, StopMutators};
        self.set_ref_closure_buckets_enabled(true);
        // Rescan the roots and the remembered set, and mark the nursery in place.
        scheduler.work_buckets[WorkBucketStage::Unconstrained]
            .add(StopMutators::<ConcurrentGenImmixFinalMarkContext<VM>>::new());
        scheduler.work_buckets[WorkBucketStage::Closure]
            .add(ConcurrentGenImmixScanRemset::<FinalMarkTrace<VM>>::default());
        scheduler.work_buckets[WorkBucketStage::Release]
            .add(Release::<ConcurrentGenImmixFinalMarkContext<VM>>::new(self));
        #[cfg(feature = "sanity")]
        {
            use crate::util::sanity::sanity_checker::ScheduleSanityGC;
            scheduler.work_buckets[WorkBucketStage::Final].add(ScheduleSanityGC::<Self>::new(self));
        }
        if !*self.base().options.no_reference_types {
            use crate::util::reference_processor::{
                PhantomRefProcessing, RefEnqueue, SoftRefProcessing, WeakRefProcessing,
            };
            scheduler.work_buckets[WorkBucketStage::SoftRefClosure]
                .add(SoftRefProcessing::<FinalMarkTrace<VM>>::new());
            scheduler.work_buckets[WorkBucketStage::WeakRefClosure]
                .add(WeakRefProcessing::<VM>::new());
            scheduler.work_buckets[WorkBucketStage::PhantomRefClosure]
                .add(PhantomRefProcessing::<VM>::new());
            scheduler.work_buckets[WorkBucketStage::Release].add(RefEnqueue::<VM>::new());
        }
        if !*self.base().options.no_finalizer {
            use crate::util::finalizable_processor::Finalization;
            scheduler.work_buckets[WorkBucketStage::FinalRefClosure]
                .add(Finalization::<FinalMarkTrace<VM>>::new());
        }
        scheduler.work_buckets[WorkBucketStage::VMRefClosure]
            .set_sentinel(Box::new(VMProcessWeakRefs::<FinalMarkTrace<VM>>::new()));
    }
}

fn weighted(avg: f64, x: f64) -> f64 {
    avg * LIVE_PART_HISTORY_WEIGHT + x * (1.0 - LIVE_PART_HISTORY_WEIGHT)
}
