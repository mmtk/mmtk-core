// GITHUB-CI: MMTK_PLAN=all

// These tests specify roots for the mock VM, and check if a manually triggered GC keeps the object
// reachable from the roots and reclaims the object that is not reachable.

use super::mock_test_prelude::*;

use crate::plan::AllocationSemantics;
use crate::util::{Address, ObjectReference};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

lazy_static! {
    static ref MUTATOR: Fixture<MutatorFixture> = Fixture::new();
}

const OBJECT_SIZE: usize = 16;
/// Stored in the first word of each object, so we can check if the root
/// points to a correctly copied object after a moving GC.
const MAGIC: usize = 0xdead_beef;

static ROOT: AtomicUsize = AtomicUsize::new(0);
static DEAD: AtomicUsize = AtomicUsize::new(0);

static CHECKED: AtomicBool = AtomicBool::new(false);
static LIVE_IS_REACHABLE: AtomicBool = AtomicBool::new(false);
static LIVE_IS_LIVE: AtomicBool = AtomicBool::new(false);
static DEAD_IS_REACHABLE: AtomicBool = AtomicBool::new(true);
static DEAD_IS_LIVE: AtomicBool = AtomicBool::new(true);

fn root_slot() -> Address {
    Address::from_ptr(&ROOT)
}

fn load_object(cell: &AtomicUsize) -> ObjectReference {
    ObjectReference::from_raw_address(unsafe { Address::from_usize(cell.load(Ordering::SeqCst)) })
        .unwrap()
}

fn alloc_object(fixture: &MutatorFixture) -> ObjectReference {
    let addr = memory_manager::alloc(
        fixture.mutator(),
        OBJECT_SIZE,
        8,
        0,
        AllocationSemantics::Default,
    );
    assert!(!addr.is_zero());
    unsafe { addr.store(MAGIC) };
    let obj = <MockVM>::object_start_to_ref(addr);
    memory_manager::post_alloc(
        fixture.mutator(),
        obj,
        OBJECT_SIZE,
        AllocationSemantics::Default,
    );
    obj
}

#[test]
pub fn vm_specific_roots() {
    roots_manual_gc(|_fixture, slot| <MockVM>::add_vm_specific_root_slot(slot));
}

#[test]
pub fn mutator_roots() {
    roots_manual_gc(|fixture, slot| <MockVM>::add_mutator_root_slot(fixture.mutator_tls(), slot));
}

// The test creates two objects, one reachable from a root slot, and the other not reachable.
// Record is_live/reachable during a GC (on_transitive_closure_finished, after the transitive closure
// and before compacting and releasing), and assert them later (asserting and failing in GC threads would cause the process
// to exit -- see panic::set_hook in with_mockvm)
fn roots_manual_gc(add_root: fn(&MutatorFixture, Address)) {
    with_mockvm(
        || -> MockVM {
            MockVM {
                get_object_size: MockMethod::new_fixed(Box::new(|_| OBJECT_SIZE)),
                scan_object: MockMethod::new_fixed(Box::new(|_| {})),
                on_transitive_closure_finished: MockMethod::new_fixed(Box::new(|_| {
                    let live = load_object(&ROOT);
                    let dead = load_object(&DEAD);
                    LIVE_IS_REACHABLE.store(live.is_reachable(), Ordering::SeqCst);
                    LIVE_IS_LIVE.store(live.is_live(), Ordering::SeqCst);
                    DEAD_IS_REACHABLE.store(dead.is_reachable(), Ordering::SeqCst);
                    DEAD_IS_LIVE.store(dead.is_live(), Ordering::SeqCst);
                    CHECKED.store(true, Ordering::SeqCst);
                })),
                ..MockVM::default()
            }
        },
        || {
            MUTATOR.with_fixture(|fixture| {
                if !fixture.mmtk().get_plan().constraints().collects_garbage {
                    println!("Skip the test for {:?}", *fixture.mmtk().get_options().plan);
                    return;
                }

                let live = alloc_object(fixture);
                let dead = alloc_object(fixture);
                DEAD.store(dead.to_raw_address().as_usize(), Ordering::SeqCst);
                ROOT.store(live.to_raw_address().as_usize(), Ordering::SeqCst);

                add_root(fixture, root_slot());
                gc_and_check(fixture, live, dead);
            })
        },
        no_cleanup,
    )
}

fn gc_and_check(fixture: &MutatorFixture, live: ObjectReference, dead: ObjectReference) {
    CHECKED.store(false, Ordering::SeqCst);

    memory_manager::handle_user_collection_request(fixture.mmtk(), fixture.mutator_tls(), false);

    assert!(
        CHECKED.load(Ordering::SeqCst),
        "The GC did not call on_transitive_closure_finished"
    );
    assert!(
        LIVE_IS_REACHABLE.load(Ordering::SeqCst),
        "The rooted object {live} should be reachable"
    );
    assert!(
        LIVE_IS_LIVE.load(Ordering::SeqCst),
        "The rooted object {live} should be live"
    );
    assert!(
        !DEAD_IS_REACHABLE.load(Ordering::SeqCst),
        "The unrooted object {dead} should not be reachable"
    );
    assert!(
        !DEAD_IS_LIVE.load(Ordering::SeqCst),
        "The unrooted object {dead} should not be live"
    );
    // The object may have been moved. The root should point to the (new) object.
    let live = load_object(&ROOT);
    assert_eq!(
        unsafe { live.to_object_start::<MockVM>().load::<usize>() },
        MAGIC,
        "The root slot should point to the rooted object, but it points to {live}"
    );
}
