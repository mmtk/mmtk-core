//! The Regional card table, one byte per 512 bytes.
//!
//! A card byte is a bit set, so one mutator store ([`CARD_DIRTY`]) reaches both the partial
//! collections and the global mark.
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
//! # Inlined barrier fast path
//!
//! Store [`CARD_DIRTY`] at `card_table_base() + (src >> LOG_BYTES_IN_CARD)` on every reference
//! store into `src`, before or after the store, with no safepoint in between.

use crate::util::metadata::side_metadata::spec_defs::{
    REGIONAL_CARD_TABLE, REGIONAL_REMEMBERED_CARDS, VO_BIT,
};
use crate::util::metadata::vo_bit;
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
    let card = object.to_raw_address();
    if load(card) & CARD_DIRTY != CARD_DIRTY {
        set_bits(card, CARD_DIRTY);
    }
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

/// Cleans the cards of a freed region.
pub fn clear_range(start: Address, bytes: usize) {
    REGIONAL_CARD_TABLE.bzero_metadata(start, bytes);
    REGIONAL_REMEMBERED_CARDS.bzero_metadata(start, bytes);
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

/// Visits objects starting in `[start, end)`, using VO bits.
pub fn for_each_object_in_range(start: Address, end: Address, mut f: impl FnMut(ObjectReference)) {
    VO_BIT.scan_non_zero_values::<u8>(start, end, &mut |addr| {
        f(vo_bit::get_object_ref_for_vo_addr(addr));
    });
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
