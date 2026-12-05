//! The Regional card table, one byte per 512 bytes.
//!
//! A card byte is a bit set, so one store ([`CARD_DIRTY`]) reaches both the partial collections and
//! the global mark.
//!
//! | bit | set by | cleared by |
//! |---|---|---|
//! | `PGC_DIRTY` | barrier, mark increments | PGC |
//! | `GMP_DIRTY` | barrier, PGC copying marked objects | InitialMark, FinalMark, PGC outside a mark |
//! | `SCANNED` | `claim` | end of the PGC |
//!
//! Objects passed to [`remember_object`] have their cards in a second table that every PGC scans.
//! Cross-region references found by the GC go into the RSCLs (`super::rscl`).
//!
//! # Object bits
//!
//! A card scan visits the objects in the card that have an object bit. With the `regional_cards`
//! feature that is the VO bit, so every object. Without it, an object gets its bit when the barrier
//! logs it, when [`dirty_object`] or [`remember_object`] is called on it, or when the GC finds a
//! cross-region reference in it. Unremembered objects can't refer out of their region, except
//! nursery objects, which every PGC traces anyway.
//!
//! # Inlined barrier fast path
//!
//! With `regional_cards`, store [`CARD_DIRTY`] at `card_table_base() + (src >> LOG_BYTES_IN_CARD)`
//! on every reference store into `src`, before or after the store, with no safepoint in between.
//! Without it, the plan selects the SATB barrier: call the slow path before the store if the log
//! bit of `src` is set.

#[cfg(not(feature = "regional_cards"))]
use crate::util::metadata::side_metadata::spec_defs::REGIONAL_REMEMBERED_OBJECTS as OBJECT_BITS;
#[cfg(feature = "regional_cards")]
use crate::util::metadata::side_metadata::spec_defs::VO_BIT as OBJECT_BITS;
use crate::util::metadata::side_metadata::spec_defs::{
    REGIONAL_CARD_TABLE, REGIONAL_REMEMBERED_CARDS,
};
use crate::util::object_enum::ObjectEnumerator;
use crate::util::{Address, ObjectReference};
use std::sync::atomic::Ordering;

pub use super::LOG_BYTES_IN_CARD;
pub const BYTES_IN_CARD: usize = 1 << LOG_BYTES_IN_CARD;

pub const CARD_CLEAN: u8 = 0;
pub const PGC_DIRTY: u8 = 1;
pub const GMP_DIRTY: u8 = 2;
/// Stored by mutators.
pub const CARD_DIRTY: u8 = PGC_DIRTY | GMP_DIRTY;
/// Claimed by the current PGC (see [`claim`]).
pub const SCANNED: u8 = 4;

/// Claims the card at `card` for scanning.
///
/// Returns `true` for the first caller, which must scan the objects starting in it.
#[inline(always)]
pub fn claim(card: Address) -> bool {
    claim_and_clear(card, PGC_DIRTY)
}

/// [`claim`] that clears `bits` instead of `PGC_DIRTY`.
#[inline(always)]
pub fn claim_and_clear(card: Address, bits: u8) -> bool {
    REGIONAL_CARD_TABLE
        .fetch_update_atomic::<u8, _>(card, Ordering::Relaxed, Ordering::Relaxed, |old| {
            (old & SCANNED == 0).then_some((old | SCANNED) & !bits)
        })
        .is_ok()
}

/// Card table base. The card of `a` is at `card_table_base() + (a >> LOG_BYTES_IN_CARD)`.
pub fn card_table_base() -> Address {
    REGIONAL_CARD_TABLE.get_starting_address()
}

/// The card byte of `a`.
#[inline(always)]
pub fn card_address(a: Address) -> Address {
    card_table_base() + (a >> LOG_BYTES_IN_CARD)
}

#[inline(always)]
pub fn card_start(a: Address) -> Address {
    a.align_down(BYTES_IN_CARD)
}

/// Dirties the card of `object`, keeping other bits.
#[inline(always)]
pub fn dirty_object(object: ObjectReference) {
    set_object_bit(object);
    let card = object.to_raw_address();
    if load(card) & CARD_DIRTY != CARD_DIRTY {
        set_bits(card, CARD_DIRTY);
    }
}

/// Makes the next PGC scan `object`. For the barrier slow path.
#[inline(always)]
pub fn log_object(object: ObjectReference) {
    set_object_bit(object);
    set_bits(object.to_raw_address(), PGC_DIRTY);
}

/// Lets card scans find `object`. A no-op with `regional_cards`, where VO bits cover every object.
#[inline(always)]
pub fn set_object_bit(object: ObjectReference) {
    #[cfg(not(feature = "regional_cards"))]
    if !has_object_bit(object) {
        OBJECT_BITS.store_atomic::<u8>(object.to_raw_address(), 1, Ordering::Relaxed);
    }
    #[cfg(feature = "regional_cards")]
    let _ = object;
}

#[inline(always)]
pub fn has_object_bit(object: ObjectReference) -> bool {
    OBJECT_BITS.load_atomic::<u8>(object.to_raw_address(), Ordering::Relaxed) != 0
}

/// Hides a dead object from card scans.
#[inline(always)]
pub fn clear_object_bit(object: ObjectReference) {
    OBJECT_BITS.store_atomic::<u8>(object.to_raw_address(), 0, Ordering::SeqCst);
}

#[inline(always)]
pub fn load(card: Address) -> u8 {
    REGIONAL_CARD_TABLE.load_atomic::<u8>(card, Ordering::Relaxed)
}

#[inline(always)]
pub fn store(card: Address, v: u8) {
    REGIONAL_CARD_TABLE.store_atomic::<u8>(card, v, Ordering::Relaxed);
}

#[inline(always)]
pub fn set_bits(card: Address, bits: u8) {
    REGIONAL_CARD_TABLE.fetch_or_atomic::<u8>(card, bits, Ordering::Relaxed);
}

#[inline(always)]
pub fn clear_bits(card: Address, bits: u8) {
    REGIONAL_CARD_TABLE.fetch_and_atomic::<u8>(card, !bits, Ordering::Relaxed);
}

/// Makes every PGC scan the card of `object` until its region is freed. For references the GC can't
/// see, such as binding-managed weak references.
#[inline(always)]
pub fn remember_object(object: ObjectReference) {
    set_object_bit(object);
    let card = object.to_raw_address();
    if !is_remembered(card) {
        REGIONAL_REMEMBERED_CARDS.fetch_or_atomic::<u8>(card, 1, Ordering::Relaxed);
    }
}

/// Whether the card of `a` is remembered.
#[inline(always)]
pub fn is_remembered(a: Address) -> bool {
    REGIONAL_REMEMBERED_CARDS.load_atomic::<u8>(a, Ordering::Relaxed) != 0
}

/// Visits remembered cards in `[start, end)`.
pub fn for_each_remembered_card(start: Address, end: Address, f: impl FnMut(Address)) {
    let mut f = f;
    REGIONAL_REMEMBERED_CARDS.scan_non_zero_values::<u8>(start, end, &mut f);
}

/// Cleans the cards and object bits of a freed range.
pub fn clear_range(start: Address, bytes: usize) {
    REGIONAL_CARD_TABLE.bzero_metadata(start, bytes);
    REGIONAL_REMEMBERED_CARDS.bzero_metadata(start, bytes);
    #[cfg(not(feature = "regional_cards"))]
    OBJECT_BITS.bzero_metadata(start, bytes);
}

/// Clears `bits` on cards in `[start, end)`.
pub fn clear_bits_in_range(start: Address, end: Address, bits: u8) {
    let mut c = card_start(start);
    while c < end {
        if load(c) & bits != 0 {
            clear_bits(c, bits);
        }
        c += BYTES_IN_CARD;
    }
}

/// Visits cards in `[start, end)` with any bit of `mask`.
pub fn for_each_card_with(start: Address, end: Address, mask: u8, mut f: impl FnMut(Address, u8)) {
    let mut c = card_start(start);
    while c < end {
        let v = load(c);
        if v & mask != 0 {
            f(c, v);
        }
        c += BYTES_IN_CARD;
    }
}

/// Visits objects with an object bit in `[start, end)`.
pub fn for_each_object_in_range(start: Address, end: Address, mut f: impl FnMut(ObjectReference)) {
    OBJECT_BITS.scan_non_zero_values::<u8>(start, end, &mut |addr| {
        // Object bits are set at object reference addresses.
        f(unsafe { ObjectReference::from_raw_address_unchecked(addr) });
    });
}

/// Enumerates objects with an object bit, and every object of spaces that list objects (LOS).
pub struct ObjectBitEnumerator<F: FnMut(ObjectReference)>(pub F);

impl<F: FnMut(ObjectReference)> ObjectEnumerator for ObjectBitEnumerator<F> {
    fn visit_object(&mut self, object: ObjectReference) {
        (self.0)(object);
    }

    fn visit_address_range(&mut self, start: Address, end: Address) {
        for_each_object_in_range(start, end, &mut self.0);
    }
}

/// Visits objects starting in `card`.
pub fn for_each_object_in_card(card: Address, f: impl FnMut(ObjectReference)) {
    for_each_object_in_range(card, card + BYTES_IN_CARD, f);
}

/// Whether the current GC evacuates the region of `object`.
pub fn in_collection_set(object: ObjectReference) -> bool {
    let sft = crate::mmtk::SFT_MAP.get_checked(object.to_raw_address());
    sft.name() == super::REGION_SPACE_NAME
        && super::Region::containing(object).has_flag(super::flags::IN_CS)
}
