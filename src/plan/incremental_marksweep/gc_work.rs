use super::global::IncrementalMarkSweep;
use crate::plan::tracing::{PlanTrace, Trace};
use crate::policy::immix::TRACE_KIND_FAST;
use crate::scheduler::gc_work::RootKind;
use crate::scheduler::{GCWork, GCWorkContext, GCWorker, WorkBucketStage};
use crate::util::gray_pool::GrayPool;
use crate::util::{scanning_helper, ObjectReference};
use crate::vm::slot::Slot;
use crate::vm::{ObjectModel, RootsWorkFactory, VMBinding};
use crate::MMTK;
use std::marker::PhantomData;

/// Trace for every IncrementalMarkSweep pause.
pub type IncrementalMarkSweepTrace<VM> = PlanTrace<IncrementalMarkSweep<VM>, TRACE_KIND_FAST>;

/// STW full collection.
pub struct IncrementalMarkSweepSTWContext<VM: VMBinding>(PhantomData<VM>);
impl<VM: VMBinding> GCWorkContext for IncrementalMarkSweepSTWContext<VM> {
    type VM = VM;
    type PlanType = IncrementalMarkSweep<VM>;
    type DefaultTrace = IncrementalMarkSweepTrace<VM>;
    type PinningTrace = IncrementalMarkSweepTrace<VM>;
}

/// InitialMark / Increment / FinalMark.
pub struct IncrementalMarkSweepIncContext<VM: VMBinding>(PhantomData<VM>);
impl<VM: VMBinding> GCWorkContext for IncrementalMarkSweepIncContext<VM> {
    type VM = VM;
    type PlanType = IncrementalMarkSweep<VM>;
    type DefaultTrace = IncrementalMarkSweepTrace<VM>;
    type PinningTrace = IncrementalMarkSweepTrace<VM>;

    fn make_roots_work_factory(
        mmtk: &'static MMTK<VM>,
    ) -> impl RootsWorkFactory<<VM as VMBinding>::VMSlot> {
        IncrementalMarkSweepRootsFactory::<VM> { mmtk }
    }
}

pub struct IncrementalMarkSweepRootsFactory<VM: VMBinding> {
    mmtk: &'static MMTK<VM>,
}
impl<VM: VMBinding> Clone for IncrementalMarkSweepRootsFactory<VM> {
    fn clone(&self) -> Self {
        Self { mmtk: self.mmtk }
    }
}
impl<VM: VMBinding> IncrementalMarkSweepRootsFactory<VM> {
    fn add_nodes(&self, nodes: Vec<ObjectReference>) {
        if nodes.is_empty() {
            return;
        }
        #[cfg(feature = "sanity")]
        self.mmtk
            .sanity_checker
            .lock()
            .unwrap()
            .add_root_nodes(nodes.clone());
        self.mmtk.scheduler.work_buckets[WorkBucketStage::Closure].add(IncrementalMarkSweepMark::<
            VM,
        >::new(
            nodes,
            false,
            WorkBucketStage::Closure,
        ));
    }
}
impl<VM: VMBinding> RootsWorkFactory<VM::VMSlot> for IncrementalMarkSweepRootsFactory<VM> {
    fn create_process_roots_work_with_root_kind(
        &mut self,
        slots: Vec<VM::VMSlot>,
        _kind: RootKind,
    ) {
        self.add_nodes(slots.iter().filter_map(|s| s.load()).collect());
    }
    #[cfg(feature = "non_moving_root")]
    fn create_process_pinning_roots_work(&mut self, nodes: Vec<ObjectReference>) {
        self.add_nodes(nodes);
    }
    #[cfg(feature = "non_moving_root")]
    fn create_process_tpinning_roots_work(&mut self, nodes: Vec<ObjectReference>) {
        self.add_nodes(nodes);
    }
}

/// Time-bounded depth-first marking. Checks the deadline every
/// `incremental_marksweep_trace_cost_to_check_yield` cost units, where
/// `cost = 2 * objects + pointers`. On yield, spills the unscanned (marked) objects to the
/// gray pool.
pub struct IncrementalMarkSweepMark<VM: VMBinding> {
    objects: Vec<ObjectReference>,
    already_marked: bool,
    stage: WorkBucketStage,
    _p: PhantomData<VM>,
}

impl<VM: VMBinding> IncrementalMarkSweepMark<VM> {
    /// Split threshold: offload half of the stack to a new packet above this size.
    const OVERFLOW: usize = 8192;
    /// The size from which an object's children are traced by separate packets.
    const LARGE_OBJECT_BYTES: usize = 16 * 1024;
    /// How many objects we split work into if there is large object or yielding packet.
    const SPLIT_THRESHOLD: usize = 16 * 1024;

    pub fn new(
        objects: Vec<ObjectReference>,
        already_marked: bool,
        stage: WorkBucketStage,
    ) -> Self {
        Self {
            objects,
            already_marked,
            stage,
            _p: PhantomData,
        }
    }

    /// Give `objects` to the pool, and split them so later packets can parallelize better.
    fn spill(pool: &GrayPool, mut objects: Vec<ObjectReference>) {
        while !objects.is_empty() {
            let at = objects.len().saturating_sub(Self::SPLIT_THRESHOLD);
            pool.push(objects.split_off(at));
        }
    }
}

impl<VM: VMBinding> GCWork<VM> for IncrementalMarkSweepMark<VM> {
    fn do_work(&mut self, worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk
            .get_plan()
            .downcast_ref::<IncrementalMarkSweep<VM>>()
            .unwrap();
        let trace = IncrementalMarkSweepTrace::<VM>::from_mmtk(mmtk);
        let tls = worker.tls;
        let check_every = *mmtk
            .get_options()
            .incremental_marksweep_trace_cost_to_check_yield;

        let mut stack: Vec<ObjectReference> = Vec::new();
        let initial = std::mem::take(&mut self.objects);
        // Once the increment ends, spill queued packets without scanning
        if plan.increment_ending() {
            if self.already_marked {
                Self::spill(&plan.gray, initial);
            } else {
                Self::spill(&plan.satb, initial);
            }
            return;
        }

        let mut cost = 0usize;
        if self.already_marked {
            stack = initial;
        } else {
            let mut untraced = initial;
            let mut next = 0;
            while next < untraced.len() {
                trace.trace_object(worker, untraced[next], &mut |e: ObjectReference| {
                    stack.push(e)
                });
                next += 1;
                cost += 1;
                if cost > check_every {
                    cost = 0;
                    if plan.should_yield() {
                        Self::spill(&plan.satb, untraced.split_off(next));
                        Self::spill(&plan.gray, stack);
                        return;
                    }
                }
            }
        }

        while let Some(object) = stack.pop() {
            if VM::VMObjectModel::get_current_size(object) >= Self::LARGE_OBJECT_BYTES {
                let started = std::time::Instant::now();
                let mut children = Vec::new();
                scanning_helper::visit_children_non_moving::<VM>(tls, object, &mut |child| {
                    children.push(child);
                    child
                });
                trace.post_scan_object(object);
                cost += 2;
                debug!(
                    "IncrementalMarkSweep: large object {} has {} children, enumerated in {:?}",
                    object,
                    children.len(),
                    started.elapsed()
                );
                let mut packets: Vec<Box<dyn GCWork<VM>>> = Vec::new();
                while !children.is_empty() {
                    let at = children.len().saturating_sub(Self::SPLIT_THRESHOLD);
                    packets.push(Box::new(IncrementalMarkSweepMark::<VM>::new(
                        children.split_off(at),
                        false,
                        self.stage,
                    )));
                }
                worker.scheduler().work_buckets[self.stage].bulk_add(packets);
            } else {
                let mut pointers = 0usize;
                scanning_helper::visit_children_non_moving::<VM>(tls, object, &mut |child| {
                    pointers += 1;
                    trace.trace_object(worker, child, &mut |e: ObjectReference| stack.push(e))
                });
                trace.post_scan_object(object);
                cost += 2 + pointers;
            }
            if cost > check_every {
                cost = 0;
                if plan.should_yield() {
                    Self::spill(&plan.gray, stack);
                    return;
                }
            }
            if stack.len() >= Self::OVERFLOW {
                let half: Vec<ObjectReference> = stack.drain(..Self::OVERFLOW / 2).collect();
                worker.add_work(
                    self.stage,
                    IncrementalMarkSweepMark::<VM>::new(half, true, self.stage),
                );
            }
        }
    }
}

/// First packet of `Increment` / `FinalMark`: turns the pools into `IncrementalMarkSweepMark` packets.
pub struct IncrementalMarkSweepResumeMarking<VM: VMBinding> {
    stage: WorkBucketStage,
    _p: PhantomData<VM>,
}
impl<VM: VMBinding> IncrementalMarkSweepResumeMarking<VM> {
    pub fn new(stage: WorkBucketStage) -> Self {
        Self {
            stage,
            _p: PhantomData,
        }
    }
}
impl<VM: VMBinding> GCWork<VM> for IncrementalMarkSweepResumeMarking<VM> {
    fn do_work(&mut self, _worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk
            .get_plan()
            .downcast_ref::<IncrementalMarkSweep<VM>>()
            .unwrap();
        let mut packets: Vec<Box<dyn GCWork<VM>>> = Vec::new();

        for chunk in plan.satb.take_all() {
            packets.push(Box::new(IncrementalMarkSweepMark::<VM>::new(
                chunk, false, self.stage,
            )));
        }

        for chunk in plan.gray.take_all() {
            packets.push(Box::new(IncrementalMarkSweepMark::<VM>::new(
                chunk, true, self.stage,
            )));
        }
        mmtk.scheduler.work_buckets[self.stage].bulk_add(packets);
    }
}

/// Sweeps the blocks the last `FinalMark` left unswept, and frees those with no marked object.
/// Runs in a sweep increment until its deadline.
pub struct IncrementalMarkSweepSweep<VM: VMBinding>(PhantomData<VM>);
impl<VM: VMBinding> IncrementalMarkSweepSweep<VM> {
    pub fn new() -> Self {
        Self(PhantomData)
    }
}
impl<VM: VMBinding> GCWork<VM> for IncrementalMarkSweepSweep<VM> {
    fn do_work(&mut self, _worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk
            .get_plan()
            .downcast_ref::<IncrementalMarkSweep<VM>>()
            .unwrap();
        plan.ms.sweep_unswept_blocks(|| plan.should_yield());
    }
}

/// See [`IncrementalMarkSweep::on_marking_drained`].
pub struct IncrementalMarkSweepEndOfMarking<VM: VMBinding>(PhantomData<VM>);
impl<VM: VMBinding> IncrementalMarkSweepEndOfMarking<VM> {
    pub fn new() -> Self {
        Self(PhantomData)
    }
}
impl<VM: VMBinding> GCWork<VM> for IncrementalMarkSweepEndOfMarking<VM> {
    fn do_work(&mut self, worker: &mut GCWorker<VM>, mmtk: &'static MMTK<VM>) {
        let plan = mmtk
            .get_plan()
            .downcast_ref::<IncrementalMarkSweep<VM>>()
            .unwrap();
        plan.on_marking_drained(worker.scheduler());
    }
}
