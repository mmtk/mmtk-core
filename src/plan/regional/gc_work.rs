use super::global::Regional;
use crate::plan::tracing::{Trace, UnsupportedTrace};
use crate::plan::{ObjectQueue, PlanTraceObject};
use crate::policy::regionspace::{cards, flags, Region, RegionState};
use crate::policy::space::Space;
use crate::scheduler::gc_work::RootKind;
use crate::scheduler::{GCWork, GCWorkContext, GCWorker, WorkBucketStage};
use crate::util::deadline::now_nanos;
use crate::util::linear_scan::Region as RegionTrait;
use crate::util::{scanning_helper, Address, ObjectReference};
use crate::vm::slot::Slot;
use crate::vm::{ObjectModel, RootsWorkFactory, Scanning, VMBinding};
use crate::MMTK;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Copying trace for PGC (`FULL = false`) and global GC (`FULL = true`). A PGC treats non-region
/// objects as live. A global GC traces them.
pub struct RegionalCopyTrace<VM: VMBinding, const FULL: bool> {
    plan: &'static Regional<VM>,
}
impl<VM: VMBinding, const F: bool> Clone for RegionalCopyTrace<VM, F> {
    fn clone(&self) -> Self {
        Self { plan: self.plan }
    }
}
impl<VM: VMBinding, const FULL: bool> Trace for RegionalCopyTrace<VM, FULL> {
    type VM = VM;
    fn from_mmtk(mmtk: &'static MMTK<VM>) -> Self {
        Self {
            plan: mmtk.get_plan().downcast_ref::<Regional<VM>>().unwrap(),
        }
    }
    fn trace_object<Q: ObjectQueue>(
        &self,
        worker: &mut GCWorker<VM>,
        object: ObjectReference,
        queue: &mut Q,
    ) -> ObjectReference {
        if self.plan.regions.in_space(object) {
            return self.plan.regions.trace_copy_forward(queue, object, worker);
        }
        if FULL {
            return self
                .plan
                .common
                .trace_object::<Q, { crate::policy::immix::TRACE_KIND_FAST }>(
                    queue, object, worker,
                );
        }
        object
    }

    /// `ProcessSlots` doesn't classify cards, so dirty the card of each object from `ProcessNodes`.
    fn post_scan_object(&self, object: ObjectReference) {
        cards::dirty_object(object);
        if self.plan.satb {
            VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC.mark_as_unlogged::<VM>(object, Ordering::SeqCst);
        }

        if FULL {
            self.plan.post_scan_object(object);
        }
    }

    fn may_move_objects() -> bool {
        true
    }
}

/// GMP trace. Regions use the GMP mark, other spaces their own.
pub struct RegionalGmpTrace<VM: VMBinding> {
    plan: &'static Regional<VM>,
}
impl<VM: VMBinding> Clone for RegionalGmpTrace<VM> {
    fn clone(&self) -> Self {
        Self { plan: self.plan }
    }
}
impl<VM: VMBinding> Trace for RegionalGmpTrace<VM> {
    type VM = VM;

    fn from_mmtk(mmtk: &'static MMTK<VM>) -> Self {
        Self {
            plan: mmtk.get_plan().downcast_ref::<Regional<VM>>().unwrap(),
        }
    }

    fn trace_object<Q: ObjectQueue>(
        &self,
        worker: &mut GCWorker<VM>,
        object: ObjectReference,
        queue: &mut Q,
    ) -> ObjectReference {
        if self.plan.regions.in_space(object) {
            return self.plan.regions.trace_gmp(queue, object);
        }
        self.plan
            .common
            .trace_object::<Q, { crate::policy::immix::TRACE_KIND_FAST }>(queue, object, worker)
    }

    /// Like [`RegionalCopyTrace::post_scan_object`]. The next PGC scans the card and fills in the
    /// RSCL.
    fn post_scan_object(&self, object: ObjectReference) {
        cards::log_object(object);
        self.plan.post_scan_object(object);
    }

    /// Marks with [`GmpMark`]. `ProcessSlots` and `ProcessNodes` would spend one packet per level
    /// of a deep object graph.
    fn schedule_scan(
        worker: &mut GCWorker<VM>,
        objects: Vec<ObjectReference>,
        stage: WorkBucketStage,
    ) {
        let work = GmpMark::<VM>::new(objects, true, GmpMode::Weak(stage));
        worker.scheduler().work_buckets[stage].add(work);
    }

    fn may_move_objects() -> bool {
        false
    }
}

pub struct RegionalPgcContext<VM: VMBinding>(PhantomData<VM>);
impl<VM: VMBinding> GCWorkContext for RegionalPgcContext<VM> {
    type VM = VM;
    type PlanType = Regional<VM>;
    type DefaultTrace = RegionalCopyTrace<VM, false>;
    type PinningTrace = UnsupportedTrace<VM>;
    fn make_roots_work_factory(
        mmtk: &'static MMTK<VM>,
    ) -> impl RootsWorkFactory<<VM as VMBinding>::VMSlot> {
        RegionalCopyRootsFactory::<VM, false> { mmtk }
    }
}

pub struct RegionalFullContext<VM: VMBinding>(PhantomData<VM>);
impl<VM: VMBinding> GCWorkContext for RegionalFullContext<VM> {
    type VM = VM;
    type PlanType = Regional<VM>;
    type DefaultTrace = RegionalCopyTrace<VM, true>;
    type PinningTrace = UnsupportedTrace<VM>;
    fn make_roots_work_factory(
        mmtk: &'static MMTK<VM>,
    ) -> impl RootsWorkFactory<<VM as VMBinding>::VMSlot> {
        RegionalCopyRootsFactory::<VM, true> { mmtk }
    }
}

pub struct RegionalGmpContext<VM: VMBinding>(PhantomData<VM>);
impl<VM: VMBinding> GCWorkContext for RegionalGmpContext<VM> {
    type VM = VM;
    type PlanType = Regional<VM>;
    type DefaultTrace = RegionalGmpTrace<VM>;
    type PinningTrace = RegionalGmpTrace<VM>;
    fn make_roots_work_factory(
        mmtk: &'static MMTK<VM>,
    ) -> impl RootsWorkFactory<<VM as VMBinding>::VMSlot> {
        RegionalGmpRootsFactory::<VM> { mmtk }
    }
}

/// A tracing packet shares work above this many objects.
const SPLIT: usize = 4096;
/// Objects scanned between checks for idle workers.
const SHARE_INTERVAL: usize = 1024;

/// Splits the oldest entries off `queue` if it is large or a worker is idle.
fn split_for_sharing<VM: VMBinding>(
    mmtk: &MMTK<VM>,
    queue: &mut Vec<ObjectReference>,
    scanned: usize,
) -> Option<Vec<ObjectReference>> {
    let full = queue.len() > 2 * SPLIT;
    let wanted = scanned % SHARE_INTERVAL == 0
        && queue.len() > 1
        && mmtk.scheduler.worker_monitor.has_parked_workers();
    if full || wanted {
        let len = (queue.len() / 2).min(SPLIT);
        Some(queue.drain(..len).collect())
    } else {
        None
    }
}

/// Copy-forward closure. It knows each slot's holder, so it can maintain the remembered set.
pub struct RegionalScan<VM: VMBinding, const FULL: bool> {
    root_slots: Vec<VM::VMSlot>,
    objects: Vec<ObjectReference>,
}

impl<VM: VMBinding, const FULL: bool> RegionalScan<VM, FULL> {
    pub fn roots(slots: Vec<VM::VMSlot>) -> Self {
        Self {
            root_slots: slots,
            objects: vec![],
        }
    }
    pub fn objects(objects: Vec<ObjectReference>) -> Self {
        Self {
            root_slots: vec![],
            objects,
        }
    }

    /// Traces a slot, updates it and returns the new target.
    #[inline(always)]
    fn process_slot(
        trace: &RegionalCopyTrace<VM, FULL>,
        worker: &mut GCWorker<VM>,
        slot: VM::VMSlot,
        queue: &mut Vec<ObjectReference>,
    ) -> Option<ObjectReference> {
        let o = slot.load()?;
        let n = trace.trace_object(worker, o, &mut |e: ObjectReference| queue.push(e));
        if n != o {
            slot.store(n);
        }
        Some(n)
    }

    /// Scans `object` and adds its card to the RSCL of every other region it points into, which
    /// also gives it its object bit. `slots` is an empty buffer, reused between objects.
    pub(super) fn scan_one(
        plan: &'static Regional<VM>,
        trace: &RegionalCopyTrace<VM, FULL>,
        worker: &mut GCWorker<VM>,
        object: ObjectReference,
        queue: &mut Vec<ObjectReference>,
        slots: &mut Vec<VM::VMSlot>,
    ) {
        let tls = worker.tls;
        assert!(
            <VM::VMScanning as Scanning<VM>>::support_slot_enqueuing(tls, object),
            "Regional requires slot-enqueuing object scanning"
        );
        <VM::VMScanning as Scanning<VM>>::scan_object(tls, object, &mut |s: VM::VMSlot| {
            slots.push(s)
        });
        let card = cards::card_start(object.to_raw_address());
        let mut last: Option<Region> = None;
        for s in slots.drain(..) {
            if let Some(t) = Self::process_slot(trace, worker, s, queue) {
                if plan.is_cross_region_ref(object, t) {
                    let r = Region::containing(t);
                    if last.is_none() {
                        cards::set_object_bit(object);
                    }
                    if last != Some(r) {
                        last = Some(r);
                        rscl_record(plan, r, card);
                    }
                }
            }
        }
        if plan.satb {
            // The card is clean, so arm the barrier again.
            VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC.mark_as_unlogged::<VM>(object, Ordering::SeqCst);
        }
        if FULL {
            // See `RegionalCopyTrace::post_scan_object`.
            trace.post_scan_object(object);
        }
    }
}

impl<VM: VMBinding, const FULL: bool> GCWork<VM> for RegionalScan<VM, FULL> {
    fn do_work(&mut self, worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk.get_plan().downcast_ref::<Regional<VM>>().unwrap();
        let trace = RegionalCopyTrace::<VM, FULL>::from_mmtk(mmtk);
        let mut queue: Vec<ObjectReference> = std::mem::take(&mut self.objects);
        for s in std::mem::take(&mut self.root_slots) {
            Self::process_slot(&trace, worker, s, &mut queue);
        }
        let mut scanned = 0;
        let mut slots = vec![];
        while let Some(o) = queue.pop() {
            Self::scan_one(plan, &trace, worker, o, &mut queue, &mut slots);
            scanned += 1;
            if let Some(share) = split_for_sharing(mmtk, &mut queue, scanned) {
                mmtk.scheduler.work_buckets[WorkBucketStage::Closure].add(Self::objects(share));
            }
        }
        rscl_flush(plan);
    }
}

pub struct RegionalCopyRootsFactory<VM: VMBinding, const FULL: bool> {
    mmtk: &'static MMTK<VM>,
}
impl<VM: VMBinding, const F: bool> Clone for RegionalCopyRootsFactory<VM, F> {
    fn clone(&self) -> Self {
        Self { mmtk: self.mmtk }
    }
}
impl<VM: VMBinding, const FULL: bool> RootsWorkFactory<VM::VMSlot>
    for RegionalCopyRootsFactory<VM, FULL>
{
    fn create_process_roots_work_with_root_kind(
        &mut self,
        slots: Vec<VM::VMSlot>,
        _kind: RootKind,
    ) {
        self.mmtk.scheduler.work_buckets[WorkBucketStage::Closure]
            .add(RegionalScan::<VM, FULL>::roots(slots));
    }
    #[cfg(feature = "non_moving_root")]
    fn create_process_pinning_roots_work(&mut self, _nodes: Vec<ObjectReference>) {
        unimplemented!("Regional does not support pinning roots")
    }
    #[cfg(feature = "non_moving_root")]
    fn create_process_tpinning_roots_work(&mut self, _nodes: Vec<ObjectReference>) {
        unimplemented!("Regional does not support pinning roots")
    }
}

thread_local! {
    /// RSCL entries found by this worker.
    static RSCL_BUF: std::cell::RefCell<Vec<(Region, Address)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Cards this worker claimed in this PGC.
    static CLAIMED_BUF: std::cell::RefCell<Vec<Address>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[inline(always)]
fn rscl_record<VM: VMBinding>(plan: &Regional<VM>, region: Region, card: Address) {
    RSCL_BUF.with_borrow_mut(|b| {
        b.push((region, card));
        if b.len() >= 4096 {
            plan.regions.rscl.add_batch(b);
        }
    });
}

/// Publishes this worker's RSCL entries and claimed cards.
pub(super) fn rscl_flush<VM: VMBinding>(plan: &Regional<VM>) {
    RSCL_BUF.with_borrow_mut(|b| {
        if !b.is_empty() {
            plan.regions.rscl.add_batch(b);
        }
    });
    CLAIMED_BUF.with_borrow_mut(|b| {
        if !b.is_empty() {
            plan.regions.rscl.add_claimed(b);
        }
    });
}

/// Claims `card` and scans the objects starting in it.
fn scan_card<VM: VMBinding>(
    plan: &'static Regional<VM>,
    trace: &RegionalCopyTrace<VM, false>,
    worker: &mut GCWorker<VM>,
    card: Address,
    queue: &mut Vec<ObjectReference>,
) {
    let bits = if plan.gmp_active() {
        cards::PGC_DIRTY
    } else {
        cards::PGC_DIRTY | cards::GMP_DIRTY
    };
    if !cards::claim_and_clear(card, bits) {
        return;
    }
    CLAIMED_BUF.with_borrow_mut(|b| b.push(card));

    // Skip this GC's own copies. Their copier scans them, and they may be half-copied.
    if plan.regions.address_in_space(card)
        && Region::from_unaligned_address(card).state() == RegionState::Survivor
    {
        return;
    }

    let mut objs = vec![];
    cards::for_each_object_in_card(card, |o| objs.push(o));
    let mut slots = vec![];
    for o in objs {
        RegionalScan::<VM, false>::scan_one(plan, trace, worker, o, queue, &mut slots);
    }
}

fn spill_queue<VM: VMBinding>(worker: &mut GCWorker<VM>, queue: Vec<ObjectReference>) {
    if !queue.is_empty() {
        worker.add_work(
            WorkBucketStage::Closure,
            RegionalScan::<VM, false>::objects(queue),
        );
    }
}

/// Scans dirty and remembered cards of regions outside the collection set. `scan_all` scans every
/// card, for when an RSCL overflowed.
pub struct ScanRegionCards<VM: VMBinding> {
    pub regions: Vec<Region>,
    scan_all: bool,
    _p: PhantomData<VM>,
}
impl<VM: VMBinding> ScanRegionCards<VM> {
    pub fn new(regions: Vec<Region>, scan_all: bool) -> Self {
        Self {
            regions,
            scan_all,
            _p: PhantomData,
        }
    }
}
impl<VM: VMBinding> GCWork<VM> for ScanRegionCards<VM> {
    fn do_work(&mut self, worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk.get_plan().downcast_ref::<Regional<VM>>().unwrap();
        let trace = RegionalCopyTrace::<VM, false>::from_mmtk(mmtk);
        let mut queue = vec![];
        for r in std::mem::take(&mut self.regions) {
            debug_assert!(!r.has_flag(flags::IN_CS));
            let mut todo = vec![];
            if self.scan_all {
                let mut c = r.start();
                while c < r.end() {
                    todo.push(c);
                    c += cards::BYTES_IN_CARD;
                }
            } else {
                cards::for_each_card_with(r.start(), r.end(), cards::PGC_DIRTY, |c, _| {
                    todo.push(c)
                });
                cards::for_each_remembered_card(r.start(), r.end(), |c| todo.push(c));
            }
            for card in todo {
                scan_card(plan, &trace, worker, card, &mut queue);
            }
        }
        rscl_flush(plan);
        spill_queue(worker, queue);
    }
}

/// Same for LOS, immortal and non-moving objects.
pub struct ScanCommonSpaceCards<VM: VMBinding> {
    scan_all: bool,
    _p: PhantomData<VM>,
}
impl<VM: VMBinding> ScanCommonSpaceCards<VM> {
    pub fn new(scan_all: bool) -> Self {
        Self {
            scan_all,
            _p: PhantomData,
        }
    }
}
impl<VM: VMBinding> GCWork<VM> for ScanCommonSpaceCards<VM> {
    fn do_work(&mut self, worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk.get_plan().downcast_ref::<Regional<VM>>().unwrap();
        let trace = RegionalCopyTrace::<VM, false>::from_mmtk(mmtk);
        let scan_all = self.scan_all;
        let mut todo = vec![];
        {
            let mut e = cards::ObjectBitEnumerator(|o: ObjectReference| {
                let c = cards::card_start(o.to_raw_address());
                if scan_all || cards::load(c) & cards::PGC_DIRTY != 0 || cards::is_remembered(c) {
                    todo.push(c);
                }
            });
            enumerate_common_spaces(plan, &mut e);
        }
        todo.dedup();
        let mut queue = vec![];
        for card in todo {
            scan_card(plan, &trace, worker, card, &mut queue);
        }
        rscl_flush(plan);
        spill_queue(worker, queue);
    }
}

/// Scans the RSCL cards of collection-set regions.
pub struct ScanCardList<VM: VMBinding> {
    cards: Vec<Address>,
    _p: PhantomData<VM>,
}
impl<VM: VMBinding> ScanCardList<VM> {
    pub fn new(cards: Vec<Address>) -> Self {
        Self {
            cards,
            _p: PhantomData,
        }
    }
}
impl<VM: VMBinding> GCWork<VM> for ScanCardList<VM> {
    fn do_work(&mut self, worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk.get_plan().downcast_ref::<Regional<VM>>().unwrap();
        let trace = RegionalCopyTrace::<VM, false>::from_mmtk(mmtk);
        let mut queue = vec![];
        for card in std::mem::take(&mut self.cards) {
            scan_card(plan, &trace, worker, card, &mut queue);
        }
        rscl_flush(plan);
        spill_queue(worker, queue);
    }
}

/// Where a [`GmpMark`] packet runs. Decides when it stops.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GmpMode {
    /// Concurrent. Stops on a pause request or a spent budget.
    Concurrent,
    /// Increment pause. Stops at the deadline or on a spent budget.
    Increment,
    /// FinalMark. Runs to completion.
    Final,
    /// Like `Final`, for objects found by weak processing. Stays in that bucket.
    Weak(WorkBucketStage),
}

/// GMP marking. A packet that stops early returns its work to the plan's pools.
pub struct GmpMark<VM: VMBinding> {
    objects: Vec<ObjectReference>,
    already_marked: bool,
    mode: GmpMode,
    _p: PhantomData<VM>,
}
impl<VM: VMBinding> GmpMark<VM> {
    const YIELD_CHECK: usize = 256;
    pub fn new(objects: Vec<ObjectReference>, already_marked: bool, mode: GmpMode) -> Self {
        Self {
            objects,
            already_marked,
            mode,
            _p: PhantomData,
        }
    }
}
impl<VM: VMBinding> GCWork<VM> for GmpMark<VM> {
    fn do_work(&mut self, worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk.get_plan().downcast_ref::<Regional<VM>>().unwrap();
        let trace = RegionalGmpTrace::<VM>::from_mmtk(mmtk);
        let tls = worker.tls;
        let start = now_nanos();
        let mut stack = vec![];
        let initial = std::mem::take(&mut self.objects);
        if self.already_marked {
            stack = initial;
        } else {
            for o in initial {
                trace.trace_object(worker, o, &mut |e: ObjectReference| stack.push(e));
            }
        }
        let mut n = 0;
        let mut bytes = 0;
        while let Some(o) = stack.pop() {
            let card = cards::card_start(o.to_raw_address());
            let mut last: Option<Region> = None;
            scanning_helper::visit_children_non_moving::<VM>(tls, o, &mut |child| {
                // Rebuild overflowed remembered-set card lists.
                if plan.regions.in_space(child) {
                    let r = Region::containing(child);
                    if r.has_flag(flags::RS_REBUILDING)
                        && last != Some(r)
                        && plan.is_cross_region_ref(o, child)
                    {
                        if last.is_none() {
                            cards::set_object_bit(o);
                        }
                        last = Some(r);
                        rscl_record(plan, r, card);
                    }
                }
                trace.trace_object(worker, child, &mut |e: ObjectReference| stack.push(e))
            });
            if matches!(self.mode, GmpMode::Weak(_)) {
                // The binding may have stored into the object without a barrier.
                trace.post_scan_object(o);
            } else {
                // Mark Immix lines. See `RegionalCopyTrace::post_scan_object`.
                plan.post_scan_object(o);
            }
            bytes += VM::VMObjectModel::get_current_size(o);
            n += 1;
            if n % Self::YIELD_CHECK == 0 {
                let spent = plan.gmp_spend_budget(std::mem::take(&mut bytes));
                let stop = match self.mode {
                    GmpMode::Concurrent => spent || plan.gmp_yield.load(Ordering::Relaxed),
                    GmpMode::Increment => spent || plan.gmp_deadline.expired(),
                    GmpMode::Final | GmpMode::Weak(_) => false,
                };

                if stop {
                    plan.gmp_gray.push(std::mem::take(&mut stack));
                    break;
                }
            }

            let share = match self.mode {
                GmpMode::Concurrent if stack.len() <= 2 * SPLIT => None,
                _ => split_for_sharing(mmtk, &mut stack, n),
            };

            if let Some(share) = share {
                let bucket = &mmtk.scheduler.work_buckets[WorkBucketStage::Closure];
                match self.mode {
                    GmpMode::Concurrent => plan.gmp_gray.push(share),
                    GmpMode::Increment => {
                        plan.gmp_gray.push(share);
                        bucket.add(GmpDriver::<VM>::increment());
                    }
                    GmpMode::Final => bucket.add(GmpMark::<VM>::new(share, true, self.mode)),
                    GmpMode::Weak(stage) => mmtk.scheduler.work_buckets[stage]
                        .add(GmpMark::<VM>::new(share, true, self.mode)),
                }
            }
        }

        plan.gmp_spend_budget(bytes);
        plan.gmp_scan_nanos
            .fetch_add(now_nanos() - start, Ordering::Relaxed);
        rscl_flush(plan);
    }
}

/// Drains the mark pools until empty or told to stop.
pub struct GmpDriver<VM: VMBinding> {
    mode: GmpMode,
    _p: PhantomData<VM>,
}
impl<VM: VMBinding> GmpDriver<VM> {
    pub fn concurrent() -> Self {
        Self {
            mode: GmpMode::Concurrent,
            _p: PhantomData,
        }
    }
    pub fn increment() -> Self {
        Self {
            mode: GmpMode::Increment,
            _p: PhantomData,
        }
    }
}
impl<VM: VMBinding> GCWork<VM> for GmpDriver<VM> {
    fn do_work(&mut self, worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk.get_plan().downcast_ref::<Regional<VM>>().unwrap();
        plan.gmp_drivers_active.fetch_add(1, Ordering::SeqCst);
        while plan.gmp_budget.load(Ordering::Relaxed) > 0
            && match self.mode {
                GmpMode::Concurrent => !plan.gmp_yield.load(Ordering::Relaxed),
                _ => !plan.gmp_deadline.expired(),
            }
        {
            if let Some(chunk) = plan.gmp_unmarked.pop() {
                GmpMark::<VM>::new(chunk, false, self.mode).do_work(worker, mmtk);
            } else if let Some(chunk) = plan.gmp_gray.pop() {
                GmpMark::<VM>::new(chunk, true, self.mode).do_work(worker, mmtk);
            } else {
                // The next global mark point finishes the mark.
                plan.gmp_exhausted.store(true, Ordering::SeqCst);
                break;
            }
        }

        plan.gmp_drivers_active.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct GmpPoolRoots<VM: VMBinding>(PhantomData<VM>);
impl<VM: VMBinding> Default for GmpPoolRoots<VM> {
    fn default() -> Self {
        Self(PhantomData)
    }
}
impl<VM: VMBinding> GCWork<VM> for GmpPoolRoots<VM> {
    fn do_work(&mut self, worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk.get_plan().downcast_ref::<Regional<VM>>().unwrap();
        let trace = RegionalCopyTrace::<VM, false>::from_mmtk(mmtk);
        let mut queue = vec![];
        for pool in [&plan.gmp_unmarked, &plan.gmp_gray] {
            for mut chunk in pool.take_all() {
                for o in chunk.iter_mut() {
                    *o = trace.trace_object(worker, *o, &mut |e: ObjectReference| queue.push(e));
                }
                pool.push(chunk);
            }
        }
        spill_queue(worker, queue);
    }
}

/// GMP roots. InitialMark queues them for concurrent tracing. FinalMark rescans them.
pub struct RegionalGmpRootsFactory<VM: VMBinding> {
    mmtk: &'static MMTK<VM>,
}
impl<VM: VMBinding> Clone for RegionalGmpRootsFactory<VM> {
    fn clone(&self) -> Self {
        Self { mmtk: self.mmtk }
    }
}
impl<VM: VMBinding> RegionalGmpRootsFactory<VM> {
    fn add(&self, nodes: Vec<ObjectReference>) {
        if nodes.is_empty() {
            return;
        }
        let plan = self.mmtk.get_plan().downcast_ref::<Regional<VM>>().unwrap();
        use crate::plan::concurrent::global::ConcurrentPlan;

        if plan.current_pause() == Some(crate::plan::concurrent::Pause::InitialMark) {
            plan.gmp_unmarked.push(nodes);
        } else {
            self.mmtk.scheduler.work_buckets[WorkBucketStage::Closure].add(GmpMark::<VM>::new(
                nodes,
                false,
                GmpMode::Final,
            ));
        }
    }
}
impl<VM: VMBinding> RootsWorkFactory<VM::VMSlot> for RegionalGmpRootsFactory<VM> {
    fn create_process_roots_work_with_root_kind(
        &mut self,
        slots: Vec<VM::VMSlot>,
        _kind: RootKind,
    ) {
        self.add(slots.iter().filter_map(|s| s.load()).collect());
    }
    #[cfg(feature = "non_moving_root")]
    fn create_process_pinning_roots_work(&mut self, nodes: Vec<ObjectReference>) {
        self.add(nodes);
    }
    #[cfg(feature = "non_moving_root")]
    fn create_process_tpinning_roots_work(&mut self, nodes: Vec<ObjectReference>) {
        self.add(nodes);
    }
}

/// Marks what is left in the pools. The card barrier also needs marked objects in `GMP_DIRTY` cards
/// and all objects in `GMP_ALLOCATED` regions, so it needs `regional_cards`.
pub struct GmpFinalRescan<VM: VMBinding>(PhantomData<VM>);
impl<VM: VMBinding> Default for GmpFinalRescan<VM> {
    fn default() -> Self {
        Self(PhantomData)
    }
}
impl<VM: VMBinding> GCWork<VM> for GmpFinalRescan<VM> {
    fn do_work(&mut self, _worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk.get_plan().downcast_ref::<Regional<VM>>().unwrap();
        let bucket = &mmtk.scheduler.work_buckets[WorkBucketStage::Closure];
        for chunk in plan.gmp_unmarked.take_all() {
            bucket.add(GmpMark::<VM>::new(chunk, false, GmpMode::Final));
        }
        for chunk in plan.gmp_gray.take_all() {
            bucket.add(GmpMark::<VM>::new(chunk, true, GmpMode::Final));
        }
        if plan.satb {
            return;
        }

        let mut gray = vec![];
        let flush = |gray: &mut Vec<ObjectReference>| {
            if !gray.is_empty() {
                bucket.add(GmpMark::<VM>::new(
                    std::mem::take(gray),
                    true,
                    GmpMode::Final,
                ));
            }
        };
        for r in plan.regions.regions() {
            if r.has_flag(flags::GMP_ALLOCATED) {
                cards::for_each_object_in_range(r.start(), r.end(), |o| gray.push(o));
            } else {
                let mut cs = vec![];
                cards::for_each_card_with(r.start(), r.end(), cards::GMP_DIRTY, |c, _| cs.push(c));
                for c in cs {
                    cards::clear_bits(c, cards::GMP_DIRTY);
                    cards::for_each_object_in_card(c, |o| {
                        if VM::VMObjectModel::LOCAL_MARK_BIT_SPEC
                            .is_marked::<VM>(o, Ordering::SeqCst)
                        {
                            gray.push(o);
                        }
                    });
                }
            }
            if gray.len() > 4096 {
                flush(&mut gray);
            }
        }
        let mut common = vec![];
        {
            let mut e = cards::ObjectBitEnumerator(|o: ObjectReference| {
                let c = cards::card_start(o.to_raw_address());
                if cards::load(c) & cards::GMP_DIRTY != 0 && o.is_live() {
                    common.push(o);
                }
            });
            enumerate_common_spaces(plan, &mut e);
        }
        for o in common.iter() {
            cards::clear_bits(cards::card_start(o.to_raw_address()), cards::GMP_DIRTY);
        }
        gray.extend(common);
        flush(&mut gray);
    }
}

/// Shared by the [`GmpSweep`] packets of one FinalMark.
pub struct GmpSweepState {
    swept: Vec<Region>,
    pending: AtomicUsize,
    freed: AtomicUsize,
}
impl GmpSweepState {
    pub fn new(swept: Vec<Region>, packets: usize) -> Self {
        Self {
            swept,
            pending: AtomicUsize::new(packets),
            freed: AtomicUsize::new(0),
        }
    }
}

/// Sweeps some regions after a global mark. The last packet finishes the sweep.
pub struct GmpSweep<VM: VMBinding> {
    regions: Vec<Region>,
    state: Arc<GmpSweepState>,
    _p: PhantomData<VM>,
}
impl<VM: VMBinding> GmpSweep<VM> {
    pub fn new(regions: Vec<Region>, state: Arc<GmpSweepState>) -> Self {
        Self {
            regions,
            state,
            _p: PhantomData,
        }
    }
}
impl<VM: VMBinding> GCWork<VM> for GmpSweep<VM> {
    fn do_work(&mut self, _worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk.get_plan().downcast_ref::<Regional<VM>>().unwrap();
        let mut freed = 0;
        for &r in self.regions.iter() {
            freed += plan.regions.sweep_gmp_region(r) as usize;
        }
        self.state.freed.fetch_add(freed, Ordering::SeqCst);
        if self.state.pending.fetch_sub(1, Ordering::SeqCst) == 1 {
            let freed = self.state.freed.load(Ordering::SeqCst);
            plan.finish_gmp_sweep(&self.state.swept, freed);
        }
    }
}

/// Visits objects outside the regions during a GC.
pub(super) fn enumerate_common_spaces<VM: VMBinding>(
    plan: &Regional<VM>,
    e: &mut dyn crate::util::object_enum::ObjectEnumerator,
) {
    plan.common.get_los().enumerate_objects_in_gc(e);
    plan.common.get_immortal().enumerate_objects(e);
    plan.common.get_nonmoving().enumerate_objects(e);
    #[cfg(feature = "code_space")]
    {
        plan.common.base.code_space.enumerate_objects(e);
        plan.common.base.code_lo_space.enumerate_objects(e);
    }
    #[cfg(feature = "ro_space")]
    plan.common.base.ro_space.enumerate_objects(e);
    #[cfg(feature = "vm_space")]
    plan.common.base.vm_space.enumerate_objects(e);
}
