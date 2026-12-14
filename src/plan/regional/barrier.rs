//! Barriers for the Regional plan. Both dirty cards for partial collections.
//!
//! * [`RegionalCardSemantics`] (`regional_cards` only) marks cards on every reference store. The
//!   global mark rescans dirty cards before it ends.
//! * [`RegionalSatbSemantics`] logs an object on the first store while its unlog bit is set: it
//!   records the old references during a global mark, gives the object its object bit and dirties
//!   its card. The collector sets the unlog bit again when it scans or copies the object. Without
//!   `regional_cards` this is the only barrier.
use super::Regional;
use crate::plan::barriers::BarrierSemantics;
use crate::plan::VectorQueue;
use crate::policy::regionspace::cards;
use crate::util::{ObjectReference, VMMutatorThread};
use crate::vm::slot::{MemorySlice, Slot};
use crate::vm::VMBinding;
use crate::MMTK;
#[cfg(feature = "regional_cards")]
use std::marker::PhantomData;
use std::sync::atomic::Ordering;

/// The object that holds the destination slice.
fn owner<VM: VMBinding>(dst: &VM::VMMemorySlice) -> Option<ObjectReference> {
    if dst.bytes() == 0 {
        return dst.object();
    }
    #[cfg(feature = "vo_bit")]
    let owner = dst.object().or_else(|| {
        crate::memory_manager::find_object_from_internal_pointer(dst.start(), usize::MAX)
    });
    #[cfg(not(feature = "vo_bit"))]
    let owner = dst.object();
    assert!(
        owner.is_some(),
        "Regional: no owner for a copied slice: implement MemorySlice::object() or enable vo_bit"
    );
    owner
}

/// Dirties the card of the source object.
#[cfg(feature = "regional_cards")]
pub struct RegionalCardSemantics<VM: VMBinding>(PhantomData<VM>);

#[cfg(feature = "regional_cards")]
impl<VM: VMBinding> RegionalCardSemantics<VM> {
    pub fn new() -> Self {
        Self(PhantomData)
    }
}

#[cfg(feature = "regional_cards")]
impl<VM: VMBinding> BarrierSemantics for RegionalCardSemantics<VM> {
    type VM = VM;

    fn flush(&mut self) {}

    fn object_reference_write_slow(
        &mut self,
        src: ObjectReference,
        _slot: VM::VMSlot,
        _target: Option<ObjectReference>,
    ) {
        cards::dirty_object(src);
    }

    fn memory_region_copy_slow(&mut self, _src: VM::VMMemorySlice, dst: VM::VMMemorySlice) {
        if let Some(o) = owner::<VM>(&dst) {
            cards::dirty_object(o);
        }
    }

    fn object_probable_write_slow(&mut self, obj: ObjectReference) {
        cards::dirty_object(obj);
    }
}

/// SATB object-logging barrier. See the module docs.
pub struct RegionalSatbSemantics<VM: VMBinding> {
    plan: &'static Regional<VM>,
    tls: VMMutatorThread,
    buffer: VectorQueue<ObjectReference>,
}

impl<VM: VMBinding> RegionalSatbSemantics<VM> {
    pub fn new(mmtk: &'static MMTK<VM>, tls: VMMutatorThread) -> Self {
        Self {
            plan: mmtk.get_plan().downcast_ref::<Regional<VM>>().unwrap(),
            tls,
            buffer: VectorQueue::default(),
        }
    }

    fn enqueue(&mut self, o: ObjectReference) {
        self.buffer.push(o);
        if self.buffer.is_full() {
            self.flush();
        }
    }

    /// Logs `src` if it is unlogged. Call before the store.
    fn log(&mut self, src: ObjectReference) {
        if Self::UNLOG_BIT_SPEC.load_atomic::<VM, u8>(src, None, Ordering::SeqCst) == 0 {
            return;
        }
        if self.plan.gmp_active() {
            let mut old = vec![];
            src.iterate_fields::<VM, _>(self.tls.0, |s| old.extend(s.load()));
            for o in old {
                self.enqueue(o);
            }
        }
        cards::log_object(src);
        Self::UNLOG_BIT_SPEC.store_atomic::<VM, u8>(src, 0, None, Ordering::SeqCst);
    }
}

impl<VM: VMBinding> BarrierSemantics for RegionalSatbSemantics<VM> {
    type VM = VM;

    fn flush(&mut self) {
        if !self.buffer.is_empty() {
            let entries = self.buffer.take();

            if self.plan.gmp_active() {
                self.plan.gmp_unmarked.push(entries);
            }
        }
    }

    fn object_reference_write_slow(
        &mut self,
        src: ObjectReference,
        _slot: VM::VMSlot,
        _target: Option<ObjectReference>,
    ) {
        self.log(src);
    }

    fn memory_region_copy_slow(&mut self, _src: VM::VMMemorySlice, dst: VM::VMMemorySlice) {
        if let Some(o) = owner::<VM>(&dst) {
            self.log(o);
        }
    }

    fn load_weak_reference(&mut self, o: ObjectReference) {
        if self.plan.gmp_active() {
            self.enqueue(o);
        }
    }

    fn object_probable_write_slow(&mut self, obj: ObjectReference) {
        self.log(obj);
    }
}
