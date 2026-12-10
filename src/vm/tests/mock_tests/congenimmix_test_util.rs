//! Shared helpers for the ConcurrentGenImmix mock tests (`mock_test_congenimmix_*`).
//!
//! The mock VM cannot report roots, so the tests keep their object graph reachable from a
//! root object in the immortal space. Writes into it go through the write barrier, so the
//! remembered set keeps the nursery objects it points to alive.
//!
//! Object layout (`ref = start + 8`):
//!
//! | offset from `ref` | content |
//! |---|---|
//! | -8 | object size in bytes |
//! | 0 | header word (overwritten by the forwarding pointer) |
//! | 8 | reference field `next` |
//! | 16 | payload |

use super::mock_test_prelude::*;
use crate::plan::congenimmix::ConcurrentGenImmix;
use crate::plan::AllocationSemantics;
use crate::util::copy::{CopySemantics, GCWorkerCopyContext};
use crate::util::options::PlanSelector;
use crate::util::{Address, ObjectReference, VMWorkerThread};

define_mock_vm! {
    /// A mock VM with all the metadata on the side.
    pub type ConcurrentGenImmixVM = MockVM<ConcurrentGenImmixConfig> {
        const GLOBAL_LOG_BIT_SPEC: VMGlobalLogBitSpec = VMGlobalLogBitSpec::side_first();
        const GLOBAL_FIELD_UNLOG_BIT_SPEC: VMGlobalFieldUnlogBitSpec =
            VMGlobalFieldUnlogBitSpec::side_after(Self::GLOBAL_LOG_BIT_SPEC.as_spec());
        const LOCAL_FORWARDING_BITS_SPEC: VMLocalForwardingBitsSpec =
            VMLocalForwardingBitsSpec::side_first();
        const LOCAL_MARK_BIT_SPEC: VMLocalMarkBitSpec =
            VMLocalMarkBitSpec::side_after(Self::LOCAL_FORWARDING_BITS_SPEC.as_spec());
        const LOCAL_LOS_MARK_NURSERY_SPEC: VMLocalLOSMarkNurserySpec =
            VMLocalLOSMarkNurserySpec::side_after(Self::LOCAL_MARK_BIT_SPEC.as_spec());
    }
}

pub const NODE_BYTES: usize = 32;

fn object_size(object: ObjectReference) -> usize {
    unsafe { (object.to_raw_address() - 8usize).load::<usize>() }
}

pub fn next_slot(object: ObjectReference) -> Address {
    object.to_raw_address() + 8usize
}

pub fn next(object: ObjectReference) -> Option<ObjectReference> {
    <Address as crate::vm::slot::Slot>::load(&next_slot(object))
}

pub fn payload(object: ObjectReference) -> usize {
    unsafe { (object.to_raw_address() + 16usize).load::<usize>() }
}

fn copy_object(
    from: ObjectReference,
    semantics: CopySemantics,
    ctx: &'static GCWorkerCopyContext<ConcurrentGenImmixVM>,
) -> Option<ObjectReference> {
    // `MockVM::copy` passes the `&mut` context through this shared reference.
    #[allow(invalid_reference_casting)]
    let ctx = unsafe {
        &mut *(ctx as *const GCWorkerCopyContext<ConcurrentGenImmixVM>
            as *mut GCWorkerCopyContext<ConcurrentGenImmixVM>)
    };
    let bytes = object_size(from);
    let src = from.to_raw_address() - 8usize;
    let dst = ctx.alloc_copy(from, bytes, 8, 0, semantics);
    if dst.is_zero() {
        return None;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(src.to_ptr::<u8>(), dst.to_mut_ptr::<u8>(), bytes);
    }
    let to = ConcurrentGenImmixVM::object_start_to_ref(dst);
    ctx.post_copy(to, bytes, semantics);
    Some(to)
}

/// Mock VM methods for the object layout above.
pub fn setup() -> ConcurrentGenImmixVM {
    ConcurrentGenImmixVM {
        get_object_size: MockMethod::new_fixed(Box::new(object_size)),
        get_object_size_when_copied: MockMethod::new_fixed(Box::new(object_size)),
        copy_object: MockMethod::new_fixed(Box::new(|(from, semantics, ctx)| {
            copy_object(from, semantics, ctx).expect("out of copy space")
        })),
        try_copy_object: MockMethod::new_fixed(Box::new(|(from, semantics, ctx)| {
            copy_object(from, semantics, ctx)
        })),
        scan_object: MockMethod::new_fixed(Box::new(
            |(_tls, object, visitor): (
                VMWorkerThread,
                ObjectReference,
                &'static mut dyn SlotVisitor<Address>,
            )| {
                visitor.visit_slot(next_slot(object));
            },
        )),
        ..ConcurrentGenImmixVM::default()
    }
}

pub fn create_fixture(
    heap_bytes: usize,
    nursery_bytes: usize,
    extra: impl FnOnce(&mut crate::MMTKBuilder),
) -> GenericMutatorFixture<ConcurrentGenImmixVM> {
    GenericMutatorFixture::<ConcurrentGenImmixVM>::create_with_builder(|builder| {
        builder.options.plan.set(PlanSelector::ConcurrentGenImmix);
        builder
            .options
            .gc_trigger
            .set(crate::util::options::GCTriggerSelector::FixedHeapSize(
                heap_bytes,
            ));
        builder
            .options
            .nursery
            .set(crate::util::options::NurserySize::Fixed(nursery_bytes));
        builder.options.threads.set(4);
        // The mock mutator does little work between GCs, which looks like excessive GC.
        builder.options.congenimmix_excessive_gc_ratio.set(100);
        extra(builder);
    })
}

pub fn plan(
    fixture: &GenericMutatorFixture<ConcurrentGenImmixVM>,
) -> &'static ConcurrentGenImmix<ConcurrentGenImmixVM> {
    fixture
        .mmtk()
        .get_plan()
        .downcast_ref::<ConcurrentGenImmix<ConcurrentGenImmixVM>>()
        .unwrap()
}

/// Allocate an object with `semantics`. It may trigger a GC.
pub fn alloc(
    fixture: &GenericMutatorFixture<ConcurrentGenImmixVM>,
    bytes: usize,
    next: Option<ObjectReference>,
    payload: usize,
    semantics: AllocationSemantics,
) -> ObjectReference {
    let start = memory_manager::alloc(fixture.mutator(), bytes, 8, 0, semantics);
    assert!(!start.is_zero());
    unsafe {
        std::ptr::write_bytes(start.to_mut_ptr::<u8>(), 0, bytes);
        start.store::<usize>(bytes);
    }
    let object = ConcurrentGenImmixVM::object_start_to_ref(start);
    memory_manager::post_alloc(fixture.mutator(), object, bytes, semantics);
    unsafe {
        next_slot(object).store::<usize>(next.map_or(0, |o| o.to_raw_address().as_usize()));
        (object.to_raw_address() + 16usize).store::<usize>(payload);
    }
    object
}

/// Store `target` into `src.next` like a JIT barrier: check the unlog bit and call the slow
/// path before the store.
pub fn write_next(
    fixture: &GenericMutatorFixture<ConcurrentGenImmixVM>,
    src: ObjectReference,
    target: Option<ObjectReference>,
) {
    use std::sync::atomic::Ordering;
    let slot = next_slot(src);
    if <ConcurrentGenImmixVM as VMBinding>::VMObjectModel::GLOBAL_LOG_BIT_SPEC
        .is_unlogged::<ConcurrentGenImmixVM>(src, Ordering::SeqCst)
    {
        fixture
            .mutator()
            .barrier
            .object_reference_write_slow(src, slot, target);
    }
    match target {
        Some(t) => <Address as crate::vm::slot::Slot>::store(&slot, t),
        None => unsafe { slot.store::<usize>(0) },
    }
}

/// Walk the list starting at `root.next` and check that the payloads count down from
/// `len - 1` to 0. Returns the nodes.
pub fn check_list(root: ObjectReference, len: usize) -> Vec<ObjectReference> {
    let mut nodes = Vec::with_capacity(len);
    let mut cur = next(root);
    let mut expected = len;
    while let Some(node) = cur {
        expected -= 1;
        assert_eq!(payload(node), expected, "corrupted list node {}", node);
        assert_eq!(
            object_size(node),
            NODE_BYTES,
            "corrupted list node {}",
            node
        );
        nodes.push(node);
        cur = next(node);
    }
    assert_eq!(expected, 0, "the list is too short");
    nodes
}

/// Build a list of `len` nodes hanging off `root.next`. The payload of the node at
/// position `i` from the end is `i`.
pub fn build_list(
    fixture: &GenericMutatorFixture<ConcurrentGenImmixVM>,
    root: ObjectReference,
    len: usize,
) {
    for i in 0..len {
        // The allocation may move the current head; read it afterwards.
        let node = alloc(fixture, NODE_BYTES, None, i, AllocationSemantics::Default);
        let head = next(root);
        write_next(fixture, node, head);
        write_next(fixture, root, Some(node));
    }
}

/// Make `root` a GC root. The mock VM cannot report roots, so register it as a finalizable
/// object: the finalizable processor traces it in every full-heap trace (FinalMark, Full).
/// Nursery pauses find what it points to through the remembered set.
pub fn register_root(fixture: &GenericMutatorFixture<ConcurrentGenImmixVM>, root: ObjectReference) {
    memory_manager::add_finalizer(fixture.mmtk(), root);
}
