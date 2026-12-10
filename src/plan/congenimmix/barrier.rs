//! ConcurrentGenImmix write barrier: SATB while marking, and an object remembered set. One
//! unlog bit serves both.

use super::gc_work::ConcurrentGenImmixConcurrentTrace;
use super::global::ConcurrentGenImmix;
use crate::plan::barriers::BarrierSemantics;
use crate::plan::concurrent::global::ConcurrentPlan;
use crate::plan::concurrent::Pause;
use crate::plan::generational::global::GenerationalPlan;
use crate::plan::VectorQueue;
use crate::scheduler::{GCWork, WorkBucketStage};
use crate::util::{ObjectReference, VMMutatorThread};
use crate::vm::slot::{MemorySlice, Slot};
use crate::vm::VMBinding;
use crate::MMTK;
use std::sync::atomic::Ordering;

pub struct ConcurrentGenImmixBarrierSemantics<VM: VMBinding> {
    mmtk: &'static MMTK<VM>,
    tls: VMMutatorThread,
    plan: &'static ConcurrentGenImmix<VM>,
    modbuf: VectorQueue<ObjectReference>,
    region_modbuf: VectorQueue<VM::VMMemorySlice>,
    satb: VectorQueue<ObjectReference>,
}

impl<VM: VMBinding> ConcurrentGenImmixBarrierSemantics<VM> {
    pub fn new(mmtk: &'static MMTK<VM>, tls: VMMutatorThread) -> Self {
        Self {
            mmtk,
            tls,
            plan: mmtk
                .get_plan()
                .downcast_ref::<ConcurrentGenImmix<VM>>()
                .unwrap(),
            modbuf: VectorQueue::new(),
            region_modbuf: VectorQueue::new(),
            satb: VectorQueue::new(),
        }
    }

    #[inline(always)]
    fn marking(&self) -> bool {
        self.plan.concurrent_work_in_progress()
    }

    fn push_satb(&mut self, old: ObjectReference) {
        if self.plan.is_address_in_nursery(old.to_raw_address()) {
            return; // concurrent marking treats nursery objects as live
        }
        self.satb.push(old);
        if self.satb.is_full() {
            self.flush_satb();
        }
    }

    fn remember(&mut self, obj: ObjectReference) {
        // Clear the unlog bit first so other writes to `obj` take the fast path.
        Self::UNLOG_BIT_SPEC.store_atomic::<VM, u8>(obj, 0, None, Ordering::SeqCst);
        self.modbuf.push(obj);
        if self.modbuf.is_full() {
            self.flush_modbuf();
        }
    }

    fn snapshot_and_remember(&mut self, src: ObjectReference) {
        if self.marking() {
            let tls = self.tls.0;
            src.iterate_fields::<VM, _>(tls, |s: VM::VMSlot| {
                if let Some(old) = s.load() {
                    self.push_satb(old);
                }
            });
        }
        self.remember(src);
    }

    fn flush_modbuf(&mut self) {
        self.plan.remset.push(self.modbuf.take());
    }

    fn flush_region_modbuf(&mut self) {
        let buf = self.region_modbuf.take();
        if !buf.is_empty() {
            self.plan.region_remset.lock().unwrap().push(buf);
        }
    }

    fn flush_satb(&mut self) {
        let buf = self.satb.take();
        if buf.is_empty() || !self.marking() {
            return; // marking is off, so drop the snapshot
        }
        let stage = if self.plan.current_pause() == Some(Pause::FinalMark) {
            WorkBucketStage::FinishConcurrentWork
        } else {
            WorkBucketStage::Concurrent
        };
        let w = ConcurrentGenImmixConcurrentTrace::<VM>::new(buf, false);
        self.add_work(stage, w);
    }

    fn add_work(&self, stage: WorkBucketStage, w: impl GCWork<VM>) {
        let bucket = &self.mmtk.scheduler.work_buckets[stage];
        if bucket.is_enabled() {
            bucket.add(w);
        } else {
            bucket.add_no_notify(w);
        }
    }
}

impl<VM: VMBinding> BarrierSemantics for ConcurrentGenImmixBarrierSemantics<VM> {
    type VM = VM;

    fn flush(&mut self) {
        self.flush_modbuf();
        self.flush_region_modbuf();
        self.flush_satb();
    }

    fn object_reference_write_slow(
        &mut self,
        src: ObjectReference,
        _slot: VM::VMSlot,
        _target: Option<ObjectReference>,
    ) {
        self.snapshot_and_remember(src);
    }

    fn memory_region_copy_slow(&mut self, _src: VM::VMMemorySlice, dst: VM::VMMemorySlice) {
        // The SATB frontend calls this for every array copy.
        if self.marking() {
            for s in dst.iter_slots() {
                if let Some(old) = s.load() {
                    self.push_satb(old);
                }
            }
        }
        match dst.object() {
            Some(obj) if self.plan.is_object_in_nursery(obj) => {}
            Some(obj) => {
                if Self::UNLOG_BIT_SPEC.load_atomic::<VM, u8>(obj, None, Ordering::SeqCst) != 0 {
                    self.remember(obj);
                }
            }
            None => {
                if !self.plan.is_address_in_nursery(dst.start()) {
                    self.region_modbuf.push(dst);
                    if self.region_modbuf.is_full() {
                        self.flush_region_modbuf();
                    }
                }
            }
        }
    }

    fn load_weak_reference(&mut self, referent: ObjectReference) {
        if self.marking() {
            self.push_satb(referent);
        }
    }

    fn object_probable_write_slow(&mut self, obj: ObjectReference) {
        if !self.plan.is_object_in_nursery(obj)
            && Self::UNLOG_BIT_SPEC.load_atomic::<VM, u8>(obj, None, Ordering::SeqCst) != 0
        {
            self.snapshot_and_remember(obj);
        }
    }
}
