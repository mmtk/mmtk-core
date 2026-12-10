//! ConcurrentGenImmix: an aging semispace nursery over a concurrently marked Immix mature
//! space.

pub(super) mod barrier;
pub(super) mod gc_work;
pub(super) mod global;
pub mod mutator;
pub(super) mod tenure;

pub use global::ConcurrentGenImmix;
pub use global::CONCURRENT_GEN_IMMIX_CONSTRAINTS;
