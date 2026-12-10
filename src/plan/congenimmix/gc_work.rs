use super::global::ConcurrentGenImmix;
use super::tenure::{record_copy, CopyOutcome, MAX_AGE, WORKER_AGE_STATS};
use crate::plan::concurrent::Pause;
use crate::plan::generational::gc_work::ProcessModBuf;
use crate::plan::generational::global::GenerationalPlan;
use crate::plan::tracing::gc_work::closure::{ProcessNodes, ProcessSlots};
use crate::plan::tracing::{Trace, UnsupportedTrace};
use crate::plan::{ObjectQueue, PlanTraceObject};
use crate::policy::gc_work::TraceKind;
use crate::policy::immix::TRACE_KIND_FAST;
use crate::policy::space::Space;
use crate::scheduler::{GCWork, GCWorkContext, GCWorker, WorkBucketStage};
use crate::util::copy::CopySemantics;
use crate::util::metadata::side_metadata::spec_defs::{CONGENIMMIX_AGE, CONGENIMMIX_MARK};
use crate::util::{ObjectReference, VMThread, VMWorkerThread};
use crate::vm::slot::{MemorySlice, Slot};
use crate::vm::{ObjectModel, Scanning, VMBinding};
use crate::MMTK;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::sync::atomic::Ordering;

const GRAY_FLUSH: usize = 4096;

thread_local! {
    /// Gray objects found in InitialMark.
    static WORKER_GRAY: RefCell<Vec<ObjectReference>> = const { RefCell::new(Vec::new()) };
    /// Old objects to re-remember if they still point into the nursery.
    static WORKER_RESCAN: RefCell<Vec<ObjectReference>> = const { RefCell::new(Vec::new()) };
    static WORKER_TRACED: Cell<usize> = const { Cell::new(0) };
}

fn rescan_later(object: ObjectReference) {
    WORKER_RESCAN.with(|r| r.borrow_mut().push(object));
}

fn remember_if_points_to_nursery<VM: VMBinding>(
    plan: &'static ConcurrentGenImmix<VM>,
    objects: Vec<ObjectReference>,
) {
    let mut remembered = vec![];
    for object in objects {
        let points_to_nursery = if <VM as VMBinding>::VMScanning::support_slot_enqueuing(
            VMWorkerThread(VMThread::UNINITIALIZED),
            object,
        ) {
            let mut found = false;
            object.iterate_fields::<VM, _>(VMThread::UNINITIALIZED, |s: VM::VMSlot| {
                if let Some(target) = s.load() {
                    found |= plan.is_object_in_nursery(target);
                }
            });
            found
        } else {
            true
        };
        if points_to_nursery {
            VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC.store_atomic::<VM, u8>(
                object,
                0,
                None,
                Ordering::SeqCst,
            );
            remembered.push(object);
        }
    }
    plan.remset.push(remembered);
}

fn record_gray<VM: VMBinding>(plan: &'static ConcurrentGenImmix<VM>, object: ObjectReference) {
    let full = WORKER_GRAY.with(|g| {
        let mut g = g.borrow_mut();
        g.push(object);
        (g.len() >= GRAY_FLUSH).then(|| std::mem::take(&mut *g))
    });
    if let Some(objects) = full {
        push_gray(plan, objects);
    }
}

pub(super) fn push_gray<VM: VMBinding>(
    plan: &'static ConcurrentGenImmix<VM>,
    objects: Vec<ObjectReference>,
) {
    if !objects.is_empty() {
        plan.common.base.scheduler.work_buckets[WorkBucketStage::Concurrent]
            .add_no_notify(ConcurrentGenImmixConcurrentTrace::<VM>::new(objects, false));
    }
}

/// Returns `true` if this call marked `object`.
#[inline]
fn mark_nursery(object: ObjectReference) -> bool {
    CONGENIMMIX_MARK.fetch_or_atomic::<u8>(object.to_raw_address(), 1, Ordering::SeqCst) == 0
}

#[inline]
fn is_unlogged<VM: VMBinding>(object: ObjectReference) -> bool {
    VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC.is_unlogged::<VM>(object, Ordering::SeqCst)
}

#[inline]
fn set_unlogged<VM: VMBinding>(object: ObjectReference) {
    VM::VMObjectModel::GLOBAL_LOG_BIT_SPEC.mark_as_unlogged::<VM>(object, Ordering::SeqCst);
}

pub struct ConcurrentGenImmixNurseryTrace<VM: VMBinding> {
    plan: &'static ConcurrentGenImmix<VM>,
}

impl<VM: VMBinding> Clone for ConcurrentGenImmixNurseryTrace<VM> {
    fn clone(&self) -> Self {
        Self { plan: self.plan }
    }
}

impl<VM: VMBinding> ConcurrentGenImmixNurseryTrace<VM> {
    fn choose(
        plan: &ConcurrentGenImmix<VM>,
        object: ObjectReference,
        age: u8,
    ) -> (CopySemantics, CopyOutcome) {
        let bytes = VM::VMObjectModel::get_current_size(object);
        let wants_tenure = plan.tenure_mask.load(Ordering::Relaxed) & (1u16 << age) != 0;
        let (flip, tenure) = (CopySemantics::Nursery, CopySemantics::PromoteToMature);
        if wants_tenure {
            if plan.reserve_promotion(bytes) {
                (tenure, CopyOutcome::Tenure)
            } else if !plan.survivor_space_full() {
                (flip, CopyOutcome::FailedTenure)
            } else {
                plan.raise_backout();
                (tenure, CopyOutcome::Tenure)
            }
        } else if !plan.survivor_space_full() {
            (flip, CopyOutcome::Flip)
        } else if plan.reserve_promotion(bytes) {
            (tenure, CopyOutcome::FailedFlip)
        } else {
            plan.raise_backout();
            (flip, CopyOutcome::Flip)
        }
    }
}

impl<VM: VMBinding> Trace for ConcurrentGenImmixNurseryTrace<VM> {
    type VM = VM;

    fn from_mmtk(mmtk: &'static MMTK<VM>) -> Self {
        Self {
            plan: mmtk
                .get_plan()
                .downcast_ref::<ConcurrentGenImmix<VM>>()
                .unwrap(),
        }
    }

    fn trace_object<Q: ObjectQueue>(
        &self,
        worker: &mut GCWorker<VM>,
        object: ObjectReference,
        queue: &mut Q,
    ) -> ObjectReference {
        let plan = self.plan;
        let from = plan.allocate_space();
        if from.in_space(object) {
            let outcome = Cell::new(CopyOutcome::Flip);
            let choose = |o: ObjectReference| {
                let age = CONGENIMMIX_AGE.load_atomic::<u8>(o.to_raw_address(), Ordering::Relaxed);
                let (semantics, out) = Self::choose(plan, o, age);
                outcome.set(out);
                semantics
            };
            let after_copy = |old: ObjectReference, new: ObjectReference, sem: CopySemantics| {
                let age =
                    CONGENIMMIX_AGE.load_atomic::<u8>(old.to_raw_address(), Ordering::Relaxed);
                if matches!(sem, CopySemantics::Nursery) {
                    CONGENIMMIX_AGE.store_atomic::<u8>(
                        new.to_raw_address(),
                        u8::min(age + 1, MAX_AGE),
                        Ordering::Relaxed,
                    );
                }
                record_copy(age, VM::VMObjectModel::get_current_size(new), outcome.get());
            };
            return from.trace_object_with(queue, object, worker, choose, after_copy);
        }
        if plan.is_object_in_nursery(object) {
            return object;
        }
        let mut enqueued = false;
        let los = plan.common.get_los();
        if !plan.concurrent_marking_in_progress() && los.in_space(object) {
            los.trace_object(
                &mut |o: ObjectReference| {
                    enqueued = true;
                    queue.enqueue(o);
                },
                object,
            );
        }
        if !is_unlogged::<VM>(object) {
            set_unlogged::<VM>(object);
            if !enqueued {
                queue.enqueue(object);
            }
        }
        object
    }

    fn post_scan_object(&self, object: ObjectReference) {
        if !self.plan.is_object_in_nursery(object) {
            rescan_later(object);
        }
        self.plan.post_scan_object(object);
    }

    fn may_move_objects() -> bool {
        true
    }
}

/// InitialMark trace. Greys the old objects the nursery reaches, as the barrier skips nursery
/// objects.
pub struct ConcurrentGenImmixKickoffTrace<VM: VMBinding> {
    plan: &'static ConcurrentGenImmix<VM>,
}

impl<VM: VMBinding> Clone for ConcurrentGenImmixKickoffTrace<VM> {
    fn clone(&self) -> Self {
        Self { plan: self.plan }
    }
}

impl<VM: VMBinding> Trace for ConcurrentGenImmixKickoffTrace<VM> {
    type VM = VM;

    fn from_mmtk(mmtk: &'static MMTK<VM>) -> Self {
        Self {
            plan: mmtk
                .get_plan()
                .downcast_ref::<ConcurrentGenImmix<VM>>()
                .unwrap(),
        }
    }

    fn trace_object<Q: ObjectQueue>(
        &self,
        _worker: &mut GCWorker<VM>,
        object: ObjectReference,
        queue: &mut Q,
    ) -> ObjectReference {
        if self.plan.is_object_in_nursery(object) {
            if mark_nursery(object) {
                queue.enqueue(object);
            }
            return object;
        }
        if !is_unlogged::<VM>(object) {
            set_unlogged::<VM>(object);
            rescan_later(object);
            queue.enqueue(object);
        }
        record_gray(self.plan, object);
        object
    }

    fn post_scan_object(&self, object: ObjectReference) {
        self.plan.post_scan_object(object);
    }

    fn may_move_objects() -> bool {
        false
    }
}

/// FinalMark and Full trace. `REBUILD` rebuilds the remembered set.
pub struct ConcurrentGenImmixGlobalTrace<VM: VMBinding, const KIND: TraceKind, const REBUILD: bool>
{
    plan: &'static ConcurrentGenImmix<VM>,
}

impl<VM: VMBinding, const KIND: TraceKind, const R: bool> Clone
    for ConcurrentGenImmixGlobalTrace<VM, KIND, R>
{
    fn clone(&self) -> Self {
        Self { plan: self.plan }
    }
}

impl<VM: VMBinding, const KIND: TraceKind, const REBUILD: bool> Trace
    for ConcurrentGenImmixGlobalTrace<VM, KIND, REBUILD>
{
    type VM = VM;

    fn from_mmtk(mmtk: &'static MMTK<VM>) -> Self {
        Self {
            plan: mmtk
                .get_plan()
                .downcast_ref::<ConcurrentGenImmix<VM>>()
                .unwrap(),
        }
    }

    fn trace_object<Q: ObjectQueue>(
        &self,
        worker: &mut GCWorker<VM>,
        object: ObjectReference,
        queue: &mut Q,
    ) -> ObjectReference {
        if self.plan.is_object_in_nursery(object) {
            if mark_nursery(object) {
                queue.enqueue(object);
            }
            return object;
        }
        self.plan.trace_object::<Q, KIND>(queue, object, worker)
    }

    fn post_scan_object(&self, object: ObjectReference) {
        if REBUILD && !self.plan.is_object_in_nursery(object) {
            rescan_later(object);
        }
        self.plan.post_scan_object(object);
    }

    fn may_move_objects() -> bool {
        ConcurrentGenImmix::<VM>::may_move_objects::<KIND>()
    }
}

pub type FinalMarkTrace<VM> = ConcurrentGenImmixGlobalTrace<VM, TRACE_KIND_FAST, false>;

/// Concurrent marking. Does not scan the nursery.
pub struct ConcurrentGenImmixConcurrentTrace<VM: VMBinding> {
    objects: Vec<ObjectReference>,
    already_marked: bool,
    _p: PhantomData<VM>,
}

unsafe impl<VM: VMBinding> Send for ConcurrentGenImmixConcurrentTrace<VM> {}

impl<VM: VMBinding> ConcurrentGenImmixConcurrentTrace<VM> {
    const OVERFLOW: usize = 1024;

    pub fn new(objects: Vec<ObjectReference>, already_marked: bool) -> Self {
        Self {
            objects,
            already_marked,
            _p: PhantomData,
        }
    }
}

impl<VM: VMBinding> GCWork<VM> for ConcurrentGenImmixConcurrentTrace<VM> {
    fn do_work(&mut self, worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk
            .get_plan()
            .downcast_ref::<ConcurrentGenImmix<VM>>()
            .unwrap();
        let tls = worker.tls;
        let mut queue = VecDeque::new();
        let objects = std::mem::take(&mut self.objects);
        let mark = |o: ObjectReference,
                    queue: &mut VecDeque<ObjectReference>,
                    worker: &mut GCWorker<VM>| {
            if plan.is_object_in_nursery(o) {
                return o;
            }
            plan.trace_object::<_, TRACE_KIND_FAST>(&mut |x| queue.push_back(x), o, worker)
        };
        if self.already_marked {
            queue.extend(objects);
        } else {
            for o in objects {
                mark(o, &mut queue, worker);
            }
        }
        let mut traced = 0usize;
        while let Some(object) = queue.pop_back() {
            let mut children = vec![];
            crate::util::scanning_helper::visit_children_non_moving::<VM>(tls, object, &mut |c| {
                children.push(c);
                c
            });
            for c in children {
                mark(c, &mut queue, worker);
            }
            plan.post_scan_object(object);
            traced += VM::VMObjectModel::get_current_size(object);
            if queue.len() >= 2 * Self::OVERFLOW {
                let half: Vec<_> = queue.drain(..Self::OVERFLOW).collect();
                let stage = if plan.current_pause_kind() == Some(Pause::FinalMark) {
                    WorkBucketStage::FinishConcurrentWork
                } else {
                    WorkBucketStage::Concurrent
                };
                worker.add_work(stage, Self::new(half, true));
            }
        }
        plan.add_traced_bytes(traced);
    }
}

pub struct ConcurrentGenImmixNurseryContext<VM: VMBinding>(PhantomData<VM>);
impl<VM: VMBinding> GCWorkContext for ConcurrentGenImmixNurseryContext<VM> {
    type VM = VM;
    type PlanType = ConcurrentGenImmix<VM>;
    type DefaultTrace = ConcurrentGenImmixNurseryTrace<VM>;
    type PinningTrace = UnsupportedTrace<VM>;
}

pub struct ConcurrentGenImmixInitialMarkContext<VM: VMBinding>(PhantomData<VM>);
impl<VM: VMBinding> GCWorkContext for ConcurrentGenImmixInitialMarkContext<VM> {
    type VM = VM;
    type PlanType = ConcurrentGenImmix<VM>;
    type DefaultTrace = ConcurrentGenImmixKickoffTrace<VM>;
    type PinningTrace = ConcurrentGenImmixKickoffTrace<VM>;
}

pub struct ConcurrentGenImmixFinalMarkContext<VM: VMBinding>(PhantomData<VM>);
impl<VM: VMBinding> GCWorkContext for ConcurrentGenImmixFinalMarkContext<VM> {
    type VM = VM;
    type PlanType = ConcurrentGenImmix<VM>;
    type DefaultTrace = FinalMarkTrace<VM>;
    type PinningTrace = FinalMarkTrace<VM>;
}

pub struct ConcurrentGenImmixFullContext<VM: VMBinding, const KIND: TraceKind>(PhantomData<VM>);
impl<VM: VMBinding, const KIND: TraceKind> GCWorkContext
    for ConcurrentGenImmixFullContext<VM, KIND>
{
    type VM = VM;
    type PlanType = ConcurrentGenImmix<VM>;
    type DefaultTrace = ConcurrentGenImmixGlobalTrace<VM, KIND, true>;
    type PinningTrace = UnsupportedTrace<VM>;
}

pub struct ConcurrentGenImmixProcessRemset<VM: VMBinding>(PhantomData<VM>);
impl<VM: VMBinding> Default for ConcurrentGenImmixProcessRemset<VM> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

impl<VM: VMBinding> GCWork<VM> for ConcurrentGenImmixProcessRemset<VM> {
    fn do_work(&mut self, _worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk
            .get_plan()
            .downcast_ref::<ConcurrentGenImmix<VM>>()
            .unwrap();
        let bucket = &mmtk.scheduler.work_buckets[WorkBucketStage::Closure];
        for chunk in plan.remset.take_all() {
            if !chunk.is_empty() {
                bucket.add(ProcessModBuf::<ConcurrentGenImmixNurseryTrace<VM>>::new(
                    chunk,
                ));
            }
        }
        let regions = std::mem::take(&mut *plan.region_remset.lock().unwrap());
        for chunk in regions {
            if !chunk.is_empty() {
                bucket.add(ConcurrentGenImmixProcessRegions::<VM>::new(chunk));
            }
        }
    }
}

/// Slices that still point into the nursery stay remembered.
pub struct ConcurrentGenImmixProcessRegions<VM: VMBinding> {
    slices: Vec<VM::VMMemorySlice>,
}

impl<VM: VMBinding> ConcurrentGenImmixProcessRegions<VM> {
    pub fn new(slices: Vec<VM::VMMemorySlice>) -> Self {
        Self { slices }
    }
}

impl<VM: VMBinding> GCWork<VM> for ConcurrentGenImmixProcessRegions<VM> {
    fn do_work(&mut self, worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk
            .get_plan()
            .downcast_ref::<ConcurrentGenImmix<VM>>()
            .unwrap();
        let slots = self.slices.iter().flat_map(|s| s.iter_slots()).collect();
        GCWork::do_work(
            &mut ProcessSlots::<ConcurrentGenImmixNurseryTrace<VM>>::new(
                slots,
                WorkBucketStage::Closure,
                true,
            ),
            worker,
            mmtk,
        );
        let young: Vec<_> = std::mem::take(&mut self.slices)
            .into_iter()
            .filter(|s| {
                s.iter_slots()
                    .any(|slot| slot.load().is_some_and(|o| plan.is_object_in_nursery(o)))
            })
            .collect();
        if !young.is_empty() {
            plan.region_remset.lock().unwrap().push(young);
        }
    }
}

/// InitialMark and FinalMark: scans the remembered objects without consuming them.
pub struct ConcurrentGenImmixScanRemset<T: Trace>(PhantomData<T>);
impl<T: Trace> Default for ConcurrentGenImmixScanRemset<T> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

impl<T: Trace> GCWork<T::VM> for ConcurrentGenImmixScanRemset<T> {
    fn do_work(&mut self, _worker: &mut GCWorker<T::VM>, mmtk: &'static MMTK<T::VM>) {
        let plan = mmtk
            .get_plan()
            .downcast_ref::<ConcurrentGenImmix<T::VM>>()
            .unwrap();
        let only_live = plan.current_pause_kind() == Some(Pause::FinalMark);
        let mut objects = vec![];
        plan.remset.filter_map_in_place(|o| {
            if !only_live || o.is_live() {
                objects.push(o);
            }
            Some(o)
        });
        let bucket = &mmtk.scheduler.work_buckets[WorkBucketStage::Closure];
        for chunk in objects.chunks(512) {
            bucket.add(ProcessNodes::<T>::new(
                chunk.to_vec(),
                WorkBucketStage::Closure,
            ));
        }
    }
}

/// Designated work, one per worker, pushed in `ConcurrentGenImmix::release`.
pub struct FlushConcurrentGenImmixStats;

impl<VM: VMBinding> GCWork<VM> for FlushConcurrentGenImmixStats {
    fn do_work(&mut self, _worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk
            .get_plan()
            .downcast_ref::<ConcurrentGenImmix<VM>>()
            .unwrap();
        let local = WORKER_AGE_STATS.with(|s| std::mem::take(&mut *s.borrow_mut()));
        plan.tenure_policy.lock().unwrap().current.merge(&local);
        let gray = WORKER_GRAY.with(|g| std::mem::take(&mut *g.borrow_mut()));
        push_gray(plan, gray);
        let rescan = WORKER_RESCAN.with(|r| std::mem::take(&mut *r.borrow_mut()));
        if !rescan.is_empty() {
            remember_if_points_to_nursery(plan, rescan);
        }
    }
}
