//! Object model on `MockVM` for the Regional GC.
//!
//! | offset | content |
//! |---|---|
//! | 0 | size in bytes |
//! | 8 (`ObjectReference`) | forwarding header |
//! | 16 | id |
//! | 24 | `id ^ MAGIC` |
//! | 32 | field count `n` |
//! | 40 .. 40 + 8n | reference fields, 0 for null |

#![allow(dead_code)]

use super::mock_test_prelude::*;
use crate::plan::regional::Regional;
use crate::plan::AllocationSemantics;
use crate::policy::regionspace::RegionState;
use crate::util::copy::GCWorkerCopyContext;
use crate::util::options::{GCTriggerSelector, PlanSelector};
use crate::util::{Address, ObjectReference};
use crate::vm::{VMGlobalFieldUnlogBitSpec, VMGlobalLogBitSpec};
use crate::MMTKBuilder;
use std::sync::atomic::{AtomicUsize, Ordering};

crate::define_mock_vm! {
    /// `MockVM` with a side log bit, for SATB.
    pub type RegionalVM = MockVM<RegionalConfig> {
        const GLOBAL_LOG_BIT_SPEC: VMGlobalLogBitSpec = VMGlobalLogBitSpec::side_first();
        const GLOBAL_FIELD_UNLOG_BIT_SPEC: VMGlobalFieldUnlogBitSpec =
            VMGlobalFieldUnlogBitSpec::side_after(Self::GLOBAL_LOG_BIT_SPEC.as_spec());
    }
}

pub type Fixture = GenericMutatorFixture<RegionalVM>;

pub const MAGIC: usize = 0x5eed_ba1a_ced0_0000;
pub const HEADER_BYTES: usize = 40;

static ROOTS_BASE: AtomicUsize = AtomicUsize::new(0);
static ROOTS_LEN: AtomicUsize = AtomicUsize::new(0);
/// Pauses ended.
pub static PAUSES: AtomicUsize = AtomicUsize::new(0);

pub fn object_bytes(nfields: usize) -> usize {
    HEADER_BYTES + nfields * 8
}

fn start_of(o: ObjectReference) -> Address {
    o.to_raw_address() - 8usize
}

pub fn size_of(o: ObjectReference) -> usize {
    unsafe { start_of(o).load::<usize>() }
}

pub fn id_of(o: ObjectReference) -> usize {
    unsafe { (start_of(o) + 16usize).load::<usize>() }
}

pub fn nfields(o: ObjectReference) -> usize {
    unsafe { (start_of(o) + 32usize).load::<usize>() }
}

pub fn field_slot(o: ObjectReference, i: usize) -> Address {
    debug_assert!(i < nfields(o));
    start_of(o) + HEADER_BYTES + i * 8
}

pub fn get_field(o: ObjectReference, i: usize) -> Option<ObjectReference> {
    ObjectReference::from_raw_address(unsafe { field_slot(o, i).load::<Address>() })
}

pub fn check_object(o: ObjectReference, id: Option<usize>) {
    let size = size_of(o);
    let n = nfields(o);
    let oid = id_of(o);
    let check = unsafe { (start_of(o) + 24usize).load::<usize>() };
    assert_eq!(size, object_bytes(n), "{o}: bad size {size} for {n} fields");
    assert_eq!(check, oid ^ MAGIC, "{o}: corrupted payload (id {oid})");
    if let Some(id) = id {
        assert_eq!(oid, id, "{o}: wrong object");
    }
    #[cfg(feature = "vo_bit")]
    assert!(
        crate::util::metadata::vo_bit::is_vo_bit_set(o),
        "{o}: reachable object without VO bit"
    );
    // A stale VO bit of a dead object inside `o` would hide `o` from internal-pointer lookups.
    #[cfg(feature = "vo_bit")]
    assert_eq!(
        memory_manager::find_object_from_internal_pointer(start_of(o) + size - 8usize, size),
        Some(o),
        "{o}: internal pointer resolves elsewhere"
    );
}

pub fn setup() -> RegionalVM {
    RegionalVM {
        get_object_size: MockMethod::new_fixed(Box::new(size_of)),
        get_object_size_when_copied: MockMethod::new_fixed(Box::new(size_of)),
        copy_object: MockMethod::new_fixed(Box::new(|(from, semantics, ctx)| {
            #[allow(invalid_reference_casting)]
            let ctx = unsafe {
                &mut *(ctx as *const GCWorkerCopyContext<RegionalVM>
                    as *mut GCWorkerCopyContext<RegionalVM>)
            };
            let bytes = size_of(from);
            let dst = ctx.alloc_copy(from, bytes, 8, 0, semantics);
            unsafe {
                std::ptr::copy_nonoverlapping(
                    start_of(from).to_ptr::<u8>(),
                    dst.to_mut_ptr::<u8>(),
                    bytes,
                );
            }
            let to = <RegionalVM>::object_start_to_ref(dst);
            ctx.post_copy(to, bytes, semantics);
            to
        })),
        scan_object: MockMethod::new_fixed(Box::new(|(_tls, o, visitor)| {
            for i in 0..nfields(o) {
                visitor.visit_slot(field_slot(o, i));
            }
        })),
        vm_specific_root_slots: MockMethod::new_fixed(Box::new(|()| {
            let base = ROOTS_BASE.load(Ordering::SeqCst);
            let len = ROOTS_LEN.load(Ordering::SeqCst);
            (0..len)
                .map(|i| unsafe { Address::from_usize(base + i * 8) })
                .collect()
        })),
        resume_mutators: MockMethod::new_fixed(Box::new(|_tls| {
            PAUSES.fetch_add(1, Ordering::SeqCst);
            MUTATOR_PARK.unpark_all();
        })),
        ..RegionalVM::default()
    }
}

pub fn init_roots(len: usize) {
    let roots: &'static mut [usize] = Box::leak(vec![0usize; len].into_boxed_slice());
    ROOTS_BASE.store(roots.as_ptr() as usize, Ordering::SeqCst);
    ROOTS_LEN.store(len, Ordering::SeqCst);
}

pub fn root_slot(i: usize) -> Address {
    assert!(i < ROOTS_LEN.load(Ordering::SeqCst));
    unsafe { Address::from_usize(ROOTS_BASE.load(Ordering::SeqCst) + i * 8) }
}

pub fn get_root(i: usize) -> Option<ObjectReference> {
    ObjectReference::from_raw_address(unsafe { root_slot(i).load::<Address>() })
}

pub fn set_root(i: usize, o: Option<ObjectReference>) {
    unsafe { root_slot(i).store(o.map_or(Address::ZERO, |o| o.to_raw_address())) }
}

/// Creates MMTk with Regional and one mutator.
pub fn create_fixture(heap_bytes: usize, extra: impl FnOnce(&mut MMTKBuilder)) -> Fixture {
    Fixture::create_with_builder(|builder| {
        builder.options.plan.set(PlanSelector::Regional);
        builder
            .options
            .gc_trigger
            .set(GCTriggerSelector::FixedHeapSize(heap_bytes));
        extra(builder);
    })
}

pub fn plan(fixture: &Fixture) -> &'static Regional<RegionalVM> {
    fixture
        .mmtk()
        .get_plan()
        .downcast_ref::<Regional<RegionalVM>>()
        .unwrap()
}

pub fn alloc_object(
    fixture: &Fixture,
    id: usize,
    n: usize,
    semantics: AllocationSemantics,
) -> ObjectReference {
    let bytes = object_bytes(n);
    let start = memory_manager::alloc(fixture.mutator(), bytes, 8, 0, semantics);
    assert!(!start.is_zero());
    unsafe {
        start.store::<usize>(bytes);
        (start + 8usize).store::<usize>(0);
        (start + 16usize).store::<usize>(id);
        (start + 24usize).store::<usize>(id ^ MAGIC);
        (start + 32usize).store::<usize>(n);
        for i in 0..n {
            (start + HEADER_BYTES + i * 8).store::<usize>(0);
        }
    }
    let o = <RegionalVM>::object_start_to_ref(start);
    memory_manager::post_alloc(fixture.mutator(), o, bytes, semantics);
    o
}

/// Stores with the barrier, alternating the subsuming barrier and a pre-store slow path.
pub fn write_field(
    fixture: &Fixture,
    src: ObjectReference,
    i: usize,
    target: Option<ObjectReference>,
) {
    static N: AtomicUsize = AtomicUsize::new(0);
    let slot = field_slot(src, i);
    match (target, N.fetch_add(1, Ordering::Relaxed) % 2) {
        (Some(_), 0) => {
            memory_manager::object_reference_write_pre(fixture.mutator(), src, slot, target);
            unsafe { slot.store(target.unwrap().to_raw_address()) }
            memory_manager::object_reference_write_post(fixture.mutator(), src, slot, target);
        }
        _ => {
            fixture
                .mutator()
                .barrier
                .object_reference_write_slow(src, slot, target);
            unsafe { slot.store(target.map_or(Address::ZERO, |o| o.to_raw_address())) }
        }
    }
}

pub struct Forest {
    pub first_root: usize,
    pub trees: usize,
    pub nodes: usize,
}

impl Forest {
    pub const FIELDS: usize = 3;
    pub const YOUNG: usize = 2;
    pub const YOUNG_ID_BASE: usize = 1 << 40;

    pub fn node_id(&self, tree: usize, j: usize) -> usize {
        (self.first_root + tree) * self.nodes + j
    }

    pub fn node(&self, tree: usize, j: usize) -> ObjectReference {
        let mut path = vec![];
        let mut k = j;
        while k > 0 {
            path.push(k);
            k = (k - 1) / 2;
        }
        let mut o = get_root(self.first_root + tree).expect("tree root is null");
        for &k in path.iter().rev() {
            let field = if k % 2 == 1 { 0 } else { 1 };
            o = get_field(o, field).expect("missing tree edge");
        }
        o
    }

    pub fn swap_subtrees(&self, fixture: &Fixture, t1: usize, t2: usize, j: usize) {
        assert!(j > 0);
        let p1 = self.node(t1, (j - 1) / 2);
        let p2 = self.node(t2, (j - 1) / 2);
        let f = if j % 2 == 1 { 0 } else { 1 };
        let s1 = get_field(p1, f);
        let s2 = get_field(p2, f);
        write_field(fixture, p1, f, s2);
        write_field(fixture, p2, f, s1);
    }

    pub fn build(&self, fixture: &Fixture, semantics: AllocationSemantics) {
        for t in 0..self.trees {
            for j in 0..self.nodes {
                let o = alloc_object(fixture, self.node_id(t, j), Self::FIELDS, semantics);
                if j == 0 {
                    set_root(self.first_root + t, Some(o));
                } else {
                    let parent = self.node(t, (j - 1) / 2);
                    write_field(fixture, parent, if j % 2 == 1 { 0 } else { 1 }, Some(o));
                }
            }
        }
    }

    pub fn verify(&self) -> usize {
        self.verify_trees(0..self.trees, false)
    }

    pub fn verify_trees(&self, trees: std::ops::Range<usize>, moved_subtrees: bool) -> usize {
        let mut checked = 0;
        for t in trees {
            let mut stack = vec![(get_root(self.first_root + t).expect("tree root is null"), 0)];
            while let Some((o, j)) = stack.pop() {
                if moved_subtrees {
                    check_object(o, None);
                    let id = id_of(o);
                    assert_eq!(id % self.nodes, j, "{o}: node at the wrong position");
                    let tree = id / self.nodes;
                    assert!(
                        tree >= self.first_root && tree < self.first_root + self.trees,
                        "{o}: node of an unknown tree"
                    );
                } else {
                    check_object(o, Some(self.node_id(t, j)));
                }
                checked += 1;
                for (f, c) in [(0usize, 2 * j + 1), (1, 2 * j + 2)] {
                    match get_field(o, f) {
                        Some(child) => {
                            assert!(c < self.nodes, "unexpected child");
                            stack.push((child, c));
                        }
                        None => assert!(c >= self.nodes, "missing child {c} of node {j}"),
                    }
                }
                if let Some(y) = get_field(o, Self::YOUNG) {
                    check_object(y, None);
                    assert!(id_of(y) >= Self::YOUNG_ID_BASE);
                    checked += 1;
                }
            }
        }
        checked
    }
}

pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

pub fn churn(
    fixture: &Fixture,
    forest: &Forest,
    bytes: usize,
    store_every: usize,
    rng: &mut Rng,
    mut after_gc: impl FnMut(),
) {
    let mut allocated = 0;
    let mut count = 0usize;
    let mut seen = PAUSES.load(Ordering::SeqCst);
    while allocated < bytes {
        let n = 1 + rng.below(30);
        let o = alloc_object(
            fixture,
            Forest::YOUNG_ID_BASE + count,
            n,
            AllocationSemantics::Default,
        );
        allocated += object_bytes(n);
        count += 1;
        if count % store_every == 0 {
            let t = rng.below(forest.trees);
            let j = rng.below(forest.nodes);
            let node = forest.node(t, j);
            write_field(fixture, node, Forest::YOUNG, Some(o));
        }
        let now = PAUSES.load(Ordering::SeqCst);
        if now != seen {
            seen = now;
            after_gc();
        }
    }
}

pub fn gmp_test(concurrent: bool, satb: bool) {
    const MB: usize = 1024 * 1024;
    let fixture = create_fixture(64 * MB, |builder| {
        builder.options.concurrent_threads.set(1);
        builder.options.regional_concurrent_gmp.set(concurrent);
        builder.options.regional_satb_barrier.set(satb);
    });
    let plan = plan(&fixture);
    init_roots(1024);
    // 1024 trees * 480 nodes * 64 bytes = 30 MiB.
    let forest = Forest {
        first_root: 0,
        trees: 1024,
        nodes: 480,
    };
    forest.build(&fixture, AllocationSemantics::Default);
    forest.verify();

    let mut rng = Rng(0xfeed);
    let mut live_trees = forest.trees;
    let rewire = |rng: &mut Rng, live_trees: usize| {
        let half = forest.trees / 2;
        let base = if rng.below(2) == 0 || live_trees <= half {
            0
        } else {
            half
        };
        let t1 = base + rng.below(half);
        let t2 = base + rng.below(half);
        let j = 1 + rng.below(forest.nodes - 1);
        forest.swap_subtrees(&fixture, t1, t2, j);
    };
    for phase in 0..2 {
        if phase == 1 {
            for t in forest.trees / 2..forest.trees {
                set_root(t, None);
            }
            live_trees = forest.trees / 2;
            plan.request_gmp_kickoff();
        }
        let mut allocated = 0;
        while allocated < 1024 * MB {
            // Small chunks keep the graph changing during marking.
            let chunk = MB / 16;
            churn(
                &fixture,
                &forest_view(&forest, live_trees),
                chunk,
                1000,
                &mut rng,
                || {
                    forest.verify_trees(0..live_trees, true);
                },
            );
            for _ in 0..16 {
                rewire(&mut rng, live_trees);
            }
            allocated += chunk;
        }
        forest.verify_trees(0..live_trees, true);
    }

    let initial = plan.stats.initial_mark.load(Ordering::SeqCst);
    let final_marks = plan.stats.final_mark.load(Ordering::SeqCst);
    let freed = plan.stats.gmp_freed_regions.load(Ordering::SeqCst);
    info!(
        "nursery = {}, full = {}, initial mark = {}, increment = {}, final mark = {}, \
         GMP freed {} regions",
        plan.stats.nursery.load(Ordering::SeqCst),
        plan.stats.full.load(Ordering::SeqCst),
        initial,
        plan.stats.increment.load(Ordering::SeqCst),
        final_marks,
        freed
    );
    assert!(initial >= 1 && final_marks >= 1, "no complete GMP");
    assert!(freed >= 1, "FinalMark freed no region");
}

fn forest_view(forest: &Forest, trees: usize) -> Forest {
    Forest {
        first_root: forest.first_root,
        trees,
        nodes: forest.nodes,
    }
}

/// PGC test with 10 MiB live and 1 GiB churn in 64 MiB.
pub fn pgc_test(satb: bool) {
    const MB: usize = 1024 * 1024;
    let fixture = create_fixture(64 * MB, |builder| {
        builder.options.regional_satb_barrier.set(satb);
    });
    let plan = plan(&fixture);
    init_roots(1024 + 2);
    // 1024 trees * 160 nodes * 64 bytes = 10 MiB.
    let forest = Forest {
        first_root: 0,
        trees: 1024,
        nodes: 160,
    };
    forest.build(&fixture, AllocationSemantics::Default);
    assert_eq!(forest.verify(), 1024 * 160);

    for (k, semantics) in [AllocationSemantics::Los, AllocationSemantics::NonMoving]
        .into_iter()
        .enumerate()
    {
        let young = alloc_object(&fixture, k, 0, AllocationSemantics::Default);
        set_root(1024 + k, Some(young));
        let holder = alloc_object(&fixture, 10 + k, 1, semantics);
        let young = get_root(1024 + k).unwrap();
        unsafe { field_slot(holder, 0).store(young.to_raw_address()) }
        set_root(1024 + k, Some(holder));
    }
    let check_holders = || {
        for k in 0..2 {
            let holder = get_root(1024 + k).unwrap();
            check_object(holder, Some(10 + k));
            check_object(get_field(holder, 0).unwrap(), Some(k));
        }
    };

    let mut max_age_seen = 0;
    let mut rng = Rng(0x1234_5678);
    churn(&fixture, &forest, 1024 * MB, 1000, &mut rng, || {
        forest.verify();
        check_holders();
        for r in plan.regions.regions() {
            if r.state() != RegionState::Free {
                max_age_seen = max_age_seen.max(r.age());
            }
        }
    });
    forest.verify();

    let nursery = plan.stats.nursery.load(Ordering::SeqCst);
    info!(
        "nursery = {}, full = {}, initial mark = {}, final mark = {}",
        nursery,
        plan.stats.full.load(Ordering::SeqCst),
        plan.stats.initial_mark.load(Ordering::SeqCst),
        plan.stats.final_mark.load(Ordering::SeqCst)
    );
    assert!(nursery >= 10, "only {nursery} nursery pauses");
    assert!(max_age_seen >= 2, "region ages do not advance");
}
