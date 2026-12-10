// GITHUB-CI: MMTK_PLAN=ConcurrentGenImmix

use super::congenimmix_test_util::*;
use super::mock_test_prelude::*;
use crate::plan::AllocationSemantics;
use crate::plan::Pause;

/// With a small heap, live data that grows and is then dropped fills the tenure space, and
/// ConcurrentGenImmix falls back to Full collections (percolate).
#[test]
pub fn congenimmix_percolate() {
    ConcurrentGenImmixVM::with_mockvm(
        setup,
        || {
            const MB: usize = 1024 * 1024;
            const LIST: usize = 10_000;
            const GARBAGE: usize = 100_000;
            const GARBAGE_BYTES: usize = 256;
            /// Every `KEEP`-th garbage object is kept alive for a while.
            const KEEP: usize = 4;
            /// The kept chain is dropped when it reaches this length (~2.5 MiB).
            const KEEP_MAX: usize = 10_000;
            // Concurrent marking would replace the Full pauses.
            let fixture = create_fixture(6 * MB, MB, |builder| {
                builder.options.congenimmix_concurrent_mark.set(false);
            });
            let congenimmix = plan(&fixture);

            let root = alloc(&fixture, NODE_BYTES, None, 0, AllocationSemantics::Immortal);
            register_root(&fixture, root);
            build_list(&fixture, root, LIST);
            let keep_root = alloc(&fixture, NODE_BYTES, None, 0, AllocationSemantics::Immortal);
            register_root(&fixture, keep_root);

            let mut kept = 0;
            let mut saw_full = false;
            let mut saw_nursery = false;
            for i in 0..GARBAGE {
                let o = alloc(
                    &fixture,
                    GARBAGE_BYTES,
                    None,
                    i,
                    AllocationSemantics::Default,
                );
                if i % KEEP == 0 {
                    if kept == KEEP_MAX {
                        write_next(&fixture, keep_root, None);
                        kept = 0;
                    }
                    write_next(&fixture, o, next(keep_root));
                    write_next(&fixture, keep_root, Some(o));
                    kept += 1;
                }
                match congenimmix.last_pause() {
                    Some(Pause::Full) => saw_full = true,
                    Some(Pause::Nursery) => saw_nursery = true,
                    _ => {}
                }
                if i % 1000 == 0 {
                    check_list(root, LIST);
                }
            }
            check_list(root, LIST);
            assert!(saw_nursery, "no Nursery pause happened");
            assert!(saw_full, "no Full pause happened");
        },
        no_cleanup,
    )
}
