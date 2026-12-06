//! Regional, a region-based collector. [`Regional`] is the plan.
//!
//! Partial collections stop the world and copy the nursery and some old regions. A global mark
//! measures old region liveness in increments, optionally concurrently. Remembered-set card lists
//! (RSCL) record references into each region.

pub(super) mod barrier;
pub(super) mod collection_set;
pub(super) mod gc_work;
pub(super) mod global;
pub mod mutator;
pub(super) mod scheduling;

pub use global::Regional;
pub use global::{REGIONAL_CONSTRAINTS, REGIONAL_SATB_CONSTRAINTS};
