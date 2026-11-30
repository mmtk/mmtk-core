// GITHUB-CI: MMTK_PLAN=Regional
// GITHUB-CI: FEATURES=vo_bit

//! FinalMark resurrects a long chain of old objects through a finalizer.

use super::mock_test_prelude::*;
use super::regional_test_heap::*;
use crate::plan::AllocationSemantics;
use crate::policy::regionspace::Region;
use crate::util::ObjectReference;
use std::sync::atomic::Ordering;

const MB: usize = 1024 * 1024;
const LEN: usize = 100_000;

fn verify_chain(head: ObjectReference) {
    let mut next = Some(head);
    for id in (0..LEN).rev() {
        let o = next.expect("chain is too short");
        check_object(o, Some(id));
        next = get_field(o, 0);
    }
    assert!(next.is_none());
}

#[test]
pub fn regional_gmp_finalizer() {
    RegionalVM::with_mockvm(
        || RegionalVM {
            schedule_finalization: MockMethod::new_default(),
            ..setup()
        },
        || {
            let fixture = create_fixture(64 * MB, |builder| {
                builder.options.regional_concurrent_gmp.set(false);
            });
            let plan = plan(&fixture);
            init_roots(1);
            for id in 0..LEN {
                let o = alloc_object(&fixture, id, 1, AllocationSemantics::Default);
                if let Some(next) = get_root(0) {
                    write_field(&fixture, o, 0, Some(next));
                }
                set_root(0, Some(o));
            }
            let mut garbage = 0;
            let mut churn_chunk = || {
                for _ in 0..MB / object_bytes(16) {
                    garbage += 1;
                    let id = Forest::YOUNG_ID_BASE + garbage;
                    alloc_object(&fixture, id, 16, AllocationSemantics::Default);
                }
            };

            let young_max_age = *fixture.mmtk().get_options().regional_young_max_age as u8;
            let is_old = || !Region::containing(get_root(0).unwrap()).is_young(young_max_age);
            for _ in 0..1024 {
                if is_old() {
                    break;
                }
                churn_chunk();
            }
            assert!(is_old(), "the chain never became old");

            memory_manager::add_finalizer(fixture.mmtk(), get_root(0).unwrap());
            set_root(0, None);
            let final_marks = plan.stats.final_mark.load(Ordering::SeqCst);
            plan.request_gmp_kickoff();
            for _ in 0..1024 {
                churn_chunk();
                if let Some(head) = memory_manager::get_finalized_object(fixture.mmtk()) {
                    set_root(0, Some(head));
                    break;
                }
            }
            assert!(plan.stats.final_mark.load(Ordering::SeqCst) > final_marks);
            verify_chain(get_root(0).expect("the chain was not finalized"));

            for _ in 0..256 {
                churn_chunk();
            }
            verify_chain(get_root(0).unwrap());
        },
        no_cleanup,
    )
}
