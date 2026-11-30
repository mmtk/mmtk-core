// NOTE: MMTk will panic if MMTK is initialized more than once per process (this is a bug and we should fix it).
// To work around the problem, we run each of the following modules in a separate test process
// if the test initializes an MMTk intance.

// All the tests with prefix 'mock_test_' and with the feature 'mock_test' will use MockVM, and will initialize MMTk.
// To avoid re-initialization, one can have only one #[test] per module,
// or use fixtures in `crate::util::test_util::fixtures` to create one MMTk instance
// per module and reuse the instance in multiple tests.

// Mock tests can be placed anywhere in the source directory `src` or the test directory `tests`.
// * They need to be conditional compiled when the feature `mock_test` is enabled. Otherwise they cannot access `MockVM`.
// * They should have the prefix 'mock_test_' in their file name so they will be picked up by the CI testing scripts.
// * The file name for one test cannot be the prefix of the name of another test. E.g. `mock_test_file` and `mock_test_file_large` is not allowed,
//   as they share the same prefix `mock_test_file`. If we run `cargo test mock_test_file`, both would be executed which causes failures.
//   We have to run each test separately. It is recommanded to name the tests as `mock_test_file_small` and `mock_test_file_large`.

// Common includes for mock tests.
pub(crate) mod mock_test_prelude {
    pub use crate::memory_manager;
    pub use crate::util::test_util::fixtures::*;
    pub use crate::util::test_util::mock_vm::mock_api;
    pub use crate::util::test_util::mock_vm::*;
    pub use crate::vm::*;
}

mod mock_test_allocate_align_offset;
mod mock_test_allocate_no_gc_oom_on_acquire_allow_oom_call;
mod mock_test_allocate_no_gc_oom_on_acquire_no_oom_call;
mod mock_test_allocate_no_gc_simple;
mod mock_test_allocate_no_infinite_loop_if_throw_oom_returns;
mod mock_test_allocate_nonmoving;
mod mock_test_allocate_oom_unwind_inconsistent_state;
mod mock_test_allocate_overcommit;
mod mock_test_allocate_with_disable_collection;
mod mock_test_allocate_with_initialize_collection;
mod mock_test_allocate_with_re_enable_collection;
mod mock_test_allocate_without_initialize_collection;
mod mock_test_allocator_info;
mod mock_test_barrier_slow_path_assertion;
#[cfg(feature = "vo_bit")]
mod mock_test_conservatism;
mod mock_test_debug_get_object_info;
mod mock_test_enable_collection_without_disable;
mod mock_test_free_list_next_interval;
mod mock_test_gc;
#[cfg(target_os = "linux")]
mod mock_test_handle_mmap_conflict;
mod mock_test_handle_mmap_oom;
#[cfg(feature = "vo_bit")]
mod mock_test_heap_traversal;
mod mock_test_init_fork;
#[cfg(feature = "vo_bit")]
mod mock_test_internal_ptr_before_object_ref;
#[cfg(feature = "vo_bit")]
mod mock_test_internal_ptr_invalid;
#[cfg(feature = "vo_bit")]
mod mock_test_internal_ptr_large_object_multi_page;
#[cfg(feature = "vo_bit")]
mod mock_test_internal_ptr_large_object_same_page;
#[cfg(feature = "vo_bit")]
mod mock_test_internal_ptr_normal_object;
mod mock_test_is_in_mmtk_spaces;
mod mock_test_issue139_allocate_non_multiple_of_min_alignment;
mod mock_test_issue867_allocate_unrealistically_large_object;
#[cfg(feature = "malloc_counted_size")]
mod mock_test_malloc_counted;
mod mock_test_malloc_ms;
#[cfg(all(target_pointer_width = "64", feature = "vm_space"))]
mod mock_test_mmtk_julia_pr_143;
#[cfg(feature = "nogc_lock_free")]
mod mock_test_nogc_lock_free;
#[cfg(feature = "vo_bit")]
mod mock_test_regional_abort;
#[cfg(feature = "vo_bit")]
mod mock_test_regional_dcss;
#[cfg(feature = "vo_bit")]
mod mock_test_regional_gmp_concurrent;
#[cfg(feature = "vo_bit")]
mod mock_test_regional_gmp_finalizer;
#[cfg(feature = "vo_bit")]
mod mock_test_regional_gmp_stw;
#[cfg(feature = "vo_bit")]
mod mock_test_regional_holes;
#[cfg(feature = "vo_bit")]
mod mock_test_regional_pgc;
#[cfg(feature = "vo_bit")]
mod mock_test_regional_satb_gmp_concurrent;
#[cfg(feature = "vo_bit")]
mod mock_test_regional_satb_gmp_stw;
#[cfg(feature = "vo_bit")]
mod mock_test_regional_satb_pgc;
mod mock_test_shutdown;
mod mock_test_side_metadata_gc;
mod mock_test_slots;
#[cfg(all(target_pointer_width = "64", feature = "malloc_mark_sweep"))]
mod mock_test_sweep_malloc_space;
#[cfg(target_pointer_width = "64")]
mod mock_test_vm_layout_compressed_pointer;
mod mock_test_vm_layout_default;
mod mock_test_vm_layout_heap_start;
mod mock_test_vm_layout_log_address_space;
mod mock_test_wait_for_no_collection_in_progress;
#[cfg(feature = "vo_bit")]
mod regional_test_heap;

mod mock_test_doc_avoid_resolving_allocator;
mod mock_test_doc_mutator_storage;
mod mock_test_doc_weakref_code_example;
