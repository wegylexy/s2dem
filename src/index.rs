//! O(1) slot-index computation for the compact H3-indexed binary format.
//!
//! # H3 cell ID bit layout (from the H3 spec)
//!
//! ```text
//! bits 63:    0 (reserved)
//! bits 59-62: mode = 1 (H3 cell)
//! bits 56-58: 0 (reserved)
//! bits 52-55: resolution (0-15, 4 bits)
//! bits 45-51: base cell index (0-121, 7 bits)
//! bits 42-44: direction digit at resolution 1  (3 bits, 0-6)
//! bits 39-41: direction digit at resolution 2
//!   ...
//! bits (45-3r)..(47-3r): direction digit at resolution r
//!   ...
//! bits 0-2:   direction digit at resolution 15
//! ```
//!
//! Unused digit slots (for a cell at resolution R: slots R+1..15) are filled
//! with 7 (0b111), the "invalid" marker.
//!
//! # Index formula
//!
//! For a child cell at resolution `C` under a parent at resolution `P`,
//! the slot index is the base-7 number formed by the direction digits at
//! levels P+1 through C:
//!
//! ```text
//! slot = d[P+1] × 7^(C-P-1)  +  d[P+2] × 7^(C-P-2)  +  …  +  d[C]
//! ```
//!
//! This maps every valid child cell to a unique slot in `0 .. 7^(C-P)`.
//! Pentagon cells (12 per resolution level) have direction=1 missing so
//! those slots are never written — but they are also never queried, because
//! no valid `CellIndex` has direction=1 in a pentagon cell's lineage.

/// Direction digit of `raw` at resolution level `r`.
///
/// Shift for level r: `45 − 3r` (bit range `[45-3r, 47-3r]`).
#[inline]
fn direction_at(raw: u64, r: u8) -> usize {
    ((raw >> (45 - 3 * r as u32)) & 0b111) as usize
}

/// Slot index of `child_raw` within its parent's flat array.
///
/// The parent is at `parent_res`; the child at `child_res`.
/// Returns a value in `0 .. dem_slot_count(parent_res, child_res)`.
///
/// `child_res` must be > `parent_res`.
#[inline]
pub fn child_slot_index(child_raw: u64, parent_res: u8, child_res: u8) -> usize {
    let mut index = 0usize;
    for r in (parent_res + 1)..=child_res {
        index = index * 7 + direction_at(child_raw, r);
    }
    index
}

/// Total slot count for one DEM group file.
///
/// Always `7^(child_res − parent_res)`, even when the parent is a pentagon
/// cell (those files simply have a handful of zero-filled, never-queried slots).
#[inline]
pub fn dem_slot_count(parent_res: u8, child_res: u8) -> usize {
    7usize.pow((child_res - parent_res) as u32)
}

/// Global slot index for a cell in the single-file geoid array.
///
/// Layout: `base_cell × 7^resolution + child_slot_index(cell, 0, resolution)`.
///
/// The base cell index is bits 45–51 of the raw cell ID.
/// Total slots = `geoid_slot_count(resolution)`.
#[inline]
pub fn geoid_slot_index(cell_raw: u64, resolution: u8) -> usize {
    let base_cell = ((cell_raw >> 45) & 0x7F) as usize;
    base_cell * 7usize.pow(resolution as u32) + child_slot_index(cell_raw, 0, resolution)
}

/// Total slot count for the geoid flat array at `resolution`.
///
/// `122 × 7^resolution` — 122 H3 base cells, each contributing `7^resolution`
/// slots (≈1.6 % are unused pentagon slots at any resolution).
#[inline]
pub fn geoid_slot_count(resolution: u8) -> usize {
    122 * 7usize.pow(resolution as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use h3o::{CellIndex, LatLng, Resolution};

    /// Every child must produce a unique slot index within [0, slot_count).
    #[test]
    fn child_slots_are_unique_and_in_range() {
        let parent: CellIndex = LatLng::new(51.5, -0.1)
            .unwrap()
            .to_cell(Resolution::Three);
        let child_res = Resolution::Five;

        let parent_res_u8 = u8::from(parent.resolution());
        let child_res_u8 = u8::from(child_res);
        let total = dem_slot_count(parent_res_u8, child_res_u8);

        let mut seen = std::collections::HashSet::new();
        for child in parent.children(child_res) {
            let idx = child_slot_index(u64::from(child), parent_res_u8, child_res_u8);
            assert!(idx < total, "slot {idx} out of range {total}");
            assert!(seen.insert(idx), "duplicate slot {idx}");
        }
    }

    /// Every cell at a given resolution must map to a unique global geoid slot.
    #[test]
    fn geoid_slots_are_unique_for_one_base_cell() {
        let res = Resolution::Three;
        let res_u8 = u8::from(res);

        // Check one base cell to keep the test fast.
        let base: CellIndex = CellIndex::base_cells().next().unwrap();
        let total = geoid_slot_count(res_u8);

        let mut seen = std::collections::HashSet::new();
        for cell in base.children(res) {
            let idx = geoid_slot_index(u64::from(cell), res_u8);
            assert!(idx < total, "slot {idx} out of range {total}");
            assert!(seen.insert(idx), "duplicate slot {idx}");
        }
    }
}
