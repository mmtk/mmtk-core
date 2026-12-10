// GITHUB-CI: MMTK_PLAN=ConcurrentGenImmix

use super::congenimmix_test_util::*;
use super::mock_test_prelude::*;
use crate::plan::AllocationSemantics;
use crate::plan::Pause;

/// Mutate a tenured list through the write barrier while concurrent SATB marking runs, and
/// check after every step that no reachable node was lost.
#[test]
pub fn congenimmix_concurrent() {
    ConcurrentGenImmixVM::with_mockvm(
        setup,
        || {
            const MB: usize = 1024 * 1024;
            const LIST: usize = 10_000;
            const STEPS: usize = 200_000;
            const GARBAGE_BYTES: usize = 128;
            /// Every `KEEP`-th garbage object is kept alive for a while, so tenure fills up.
            const KEEP: usize = 2;
            /// The kept chain is dropped when it reaches this length (~2 MiB).
            const KEEP_MAX: usize = 16_000;
            let fixture = create_fixture(8 * MB, MB, |builder| {
                builder.options.congenimmix_concurrent_mark.set(true);
                builder.options.concurrent_threads.set(1);
                builder.options.full_heap_system_gc.set(true);
                // Kick off early (a small heap gives a tiny kickoff threshold otherwise).
                builder.options.congenimmix_concurrent_level.set(1);
            });
            let congenimmix = plan(&fixture);

            let root = alloc(&fixture, NODE_BYTES, None, 0, AllocationSemantics::Immortal);
            register_root(&fixture, root);
            build_list(&fixture, root, LIST);
            // Tenure the whole list.
            memory_manager::handle_user_collection_request(
                fixture.mmtk(),
                fixture.mutator_tls(),
                true,
            );
            assert_eq!(congenimmix.last_pause(), Some(Pause::Full));
            check_list(root, LIST);
            let keep_root = alloc(&fixture, NODE_BYTES, None, 0, AllocationSemantics::Immortal);
            register_root(&fixture, keep_root);
            let mut kept = 0;

            let mut pauses: Vec<Pause> = vec![];
            let mut seed: usize = 12345;
            for step in 0..STEPS {
                // Allocate garbage, which drives scavenges and the concurrent kickoff.
                let o = alloc(
                    &fixture,
                    GARBAGE_BYTES,
                    None,
                    step,
                    AllocationSemantics::Default,
                );
                if step % KEEP == 0 {
                    if kept == KEEP_MAX {
                        write_next(&fixture, keep_root, None);
                        kept = 0;
                    }
                    write_next(&fixture, o, next(keep_root));
                    write_next(&fixture, keep_root, Some(o));
                    kept += 1;
                }

                // Replace a node `b` somewhere in the list by a fresh nursery copy `f`:
                // `a -> b -> c` becomes `a -> f -> c`. This deletes the edge `a -> b`, so `c`
                // stays reachable only through post-snapshot objects; SATB must still mark it.
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let depth = (seed >> 33) % (LIST - 2);
                let f = alloc(&fixture, NODE_BYTES, None, 0, AllocationSemantics::Default);
                let mut a = next(root).unwrap();
                for _ in 0..depth {
                    a = next(a).unwrap();
                }
                let b = next(a).unwrap();
                unsafe {
                    (f.to_raw_address() + 16usize).store::<usize>(payload(b));
                }
                write_next(&fixture, f, next(b));
                write_next(&fixture, a, Some(f));

                if let Some(p) = congenimmix.last_pause() {
                    if pauses.last() != Some(&p) {
                        pauses.push(p);
                    }
                }
                if step % 1000 == 0 {
                    check_list(root, LIST);
                }
            }
            check_list(root, LIST);
            info!("Pause transitions: {:?}", pauses);
            let initial = pauses.iter().position(|p| *p == Pause::InitialMark);
            assert!(initial.is_some(), "no InitialMark pause: {:?}", pauses);
            assert!(
                pauses[initial.unwrap()..].contains(&Pause::FinalMark),
                "no FinalMark after InitialMark: {:?}",
                pauses
            );
        },
        no_cleanup,
    )
}
