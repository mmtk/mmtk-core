// GITHUB-CI: MMTK_PLAN=MarkSweep,IncrementalMarkSweep
// GITHUB-CI: FEATURES=eager_sweeping

use super::mock_test_prelude::*;
use crate::plan::AllocationSemantics;
use crate::policy::marksweepspace::native_ms::Block;
use crate::util::alloc::free_list_allocator::free_list_size_class;
use crate::util::alloc::FreeListAllocator;
use crate::util::linear_scan::Region;
use crate::util::Address;

#[test]
pub fn free_list_allocator_moves_on_to_the_next_interval() {
    with_mockvm(
        default_setup,
        || {
            const MB: usize = 1024 * 1024;
            const SIZE: usize = 64;
            let fixture = MutatorFixture::create_with_heapsize(MB);
            let selector =
                memory_manager::get_allocator_mapping(fixture.mmtk(), AllocationSemantics::Default);
            let allocator = unsafe { fixture.mutator().allocator_mut(selector) }
                .downcast_mut::<FreeListAllocator<MockVM>>()
                .unwrap();
            let (bin, cell_size) = free_list_size_class::<MockVM>(SIZE, 8);
            let alloc = || {
                memory_manager::alloc(fixture.mutator(), SIZE, 8, 0, AllocationSemantics::Default)
            };

            // A fresh block is one interval. Split its free cells into three intervals: two
            // cells, one cell, and the rest.
            let first = alloc();
            let block = Block::from_unaligned_address(first);
            allocator.prepare();
            let (start, end) = block.pop_interval().unwrap();
            let cell = |i: usize| start + i * cell_size;
            block.push_interval(cell(5), end);
            block.push_interval(cell(3), cell(4));
            block.push_interval(cell(0), cell(2));

            // The allocator takes the whole free list of the block.
            assert_eq!(alloc(), cell(0));
            assert_eq!(allocator.nexts[bin], cell(3));
            assert!(!block.has_free_cells());

            assert_eq!(alloc(), cell(1));
            // The single-cell interval.
            assert_eq!(alloc(), cell(3));
            assert_eq!(allocator.nexts[bin], cell(5));
            assert_eq!(alloc(), cell(5));
            assert_eq!(allocator.nexts[bin], Address::ZERO);

            // Unused intervals go back to the block.
            allocator.prepare();
            assert_eq!(block.pop_interval(), Some((cell(6), end)));
            assert!(!block.has_free_cells());
        },
        no_cleanup,
    )
}
