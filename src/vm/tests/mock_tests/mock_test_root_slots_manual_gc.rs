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

static ROOT: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);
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
// Record is_live/reachable during a GC (resume_mutator), and assert them later (asserting and failing
// in GC threads would cause the process to exit -- see panic::set_hook in with_mockvm)
fn roots_manual_gc(add_root: fn(&MutatorFixture, Address)) {
    with_mockvm(
        || -> MockVM {
            MockVM {
                get_object_size: MockMethod::new_fixed(Box::new(|_| OBJECT_SIZE)),
                scan_object: MockMethod::new_fixed(Box::new(|_| {})),
                resume_mutators: MockMethod::new_fixed(Box::new(|_| {
                    // Record the results here and assert in the test thread, as a panic in a GC
                    // thread aborts the process.

                    let live = load_object(&LIVE);
                    let dead = load_object(&DEAD);

                    // Store live/reachable for the live object
                    LIVE_IS_REACHABLE.store(live.is_reachable(), Ordering::SeqCst);
                    LIVE_IS_LIVE.store(live.is_live(), Ordering::SeqCst);

                    // Store live/reachable for the dead object
                    if *mock_api::singleton::<MockVM>().get_options().plan
                        == crate::util::options::PlanSelector::PageProtect
                        && <MockVM as VMBinding>::VMObjectModel::LOCAL_LOS_MARK_NURSERY_SPEC
                            .is_in_header()
                    {
                        // PageProtect protects the pages of dead objects when releasing them. If the
                        // LOS mark bit is in the header, checking a dead object accesses a protected
                        // page and crashes.
                        DEAD_IS_REACHABLE.store(false, Ordering::SeqCst);
                        DEAD_IS_LIVE.store(false, Ordering::SeqCst);
                    } else {
                        DEAD_IS_REACHABLE.store(dead.is_reachable(), Ordering::SeqCst);
                        DEAD_IS_LIVE.store(dead.is_live(), Ordering::SeqCst);
                    }
                    CHECKED.store(true, Ordering::SeqCst);
                    MUTATOR_PARK.unpark_all();
                })),
                ..MockVM::default()
            }
        },
        || {
            MUTATOR.with_fixture(|fixture| {
                // Skip plans that do not collect garbage, and plans that may move objects, as
                // the mock VM currently does not implement copying.
                // TODO: test copying plans in this test
                let constraints = fixture.mmtk().get_plan().constraints();
                if !constraints.collects_garbage || constraints.moves_objects {
                    println!("Skip the test for {:?}", *fixture.mmtk().get_options().plan);
                    return;
                }

                let live = alloc_object(fixture);
                let dead = alloc_object(fixture);
                LIVE.store(live.to_raw_address().as_usize(), Ordering::SeqCst);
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
        "The GC did not resume mutators"
    );
    assert_eq!(
        ROOT.load(Ordering::SeqCst),
        live.to_raw_address().as_usize(),
        "The root slot should not be changed"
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
}
