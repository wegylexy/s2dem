//! Combined DEM file format: group layer (LOS pre-scan) + detail layer (accurate check).
//!
//! # File format (`dem-r{G}-{D}.h3dem`, little-endian)
//!
//! ```text
//! Header (16 bytes):
//!   [0..4]   u32  DEM_MAGIC
//!   [4]      u8   version = 1
//!   [5]      u8   group_res     — LOS pre-scan resolution
//!   [6]      u8   detail_res    — fine terrain resolution
//!   [7]      u8   padding
//!   [8..12]  u32  index_slots   = 122 × 7^group_res
//!   [12..16] u32  detail_count  — groups with detail blocks
//!
//! Group section (immediately after header):
//!   [0..4]   f32  group_value_offset
//!   [4..8]   f32  group_value_scale
//!   [8..]    u16  × index_slots  — max peak per group cell (0 = ocean)
//!            Slot: geoid_slot_index(group_cell, group_res)
//!
//! Detail index (immediately after group section):
//!   u64  × index_slots  — byte offset from file start to detail block (0 = no detail)
//!
//! Detail blocks (remaining data, in slot-index order):
//!   [0..4]  f32  detail_value_offset
//!   [4..8]  f32  detail_value_scale
//!   [8..]   u16  × 7^(detail_res − group_res)  — fine elevations (0 = ocean/flat sentinel)
//!           Slot: child_slot_index(detail_cell, group_res, detail_res)
//! ```

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use anyhow::{Context, Result};
use h3o::CellIndex;

use crate::index::{child_slot_index, dem_slot_count, geoid_slot_count, geoid_slot_index};

pub const DEM_MAGIC: u32 = 0x4D443348; // "H3DM"
const VERSION: u8 = 1;
pub const FILE_HEADER: usize = 16;
const GROUP_HDR: usize = 8;    // f32 offset + f32 scale
const DETAIL_IDX: usize = 8;   // u64 per index entry
const DETAIL_BLK_HDR: usize = 8; // f32 offset + f32 scale per detail block

/// Per-group data for writing a combined DEM file.
pub struct DemGroupData {
    /// `geoid_slot_index(group_cell, group_res)`
    pub slot_index:  usize,
    /// Pre-encoded group max peak (shared global offset/scale).
    pub group_raw:   u16,
    /// Detail block if this group passed the variance threshold; `None` otherwise.
    pub detail:      Option<DemDetailData>,
}

pub struct DemDetailData {
    pub value_offset: f32,
    pub value_scale:  f32,
    /// Length = `dem_slot_count(group_res, detail_res)`.
    pub slots:        Vec<u16>,
}

/// Write a combined DEM file from a collection of land groups.
pub fn write_dem(
    path: &Path,
    group_res: u8,
    detail_res: u8,
    group_value_offset: f32,
    group_value_scale: f32,
    groups: &[DemGroupData],
) -> Result<()> {
    let index_slots = geoid_slot_count(group_res);
    let slots_per_group = dem_slot_count(group_res, detail_res);
    let detail_block_bytes = DETAIL_BLK_HDR + slots_per_group * 2;

    // Sort by slot_index for sequential data layout.
    let mut sorted: Vec<&DemGroupData> = groups.iter().collect();
    sorted.sort_unstable_by_key(|g| g.slot_index);

    // Compute detail block file offsets.
    let group_section_bytes = GROUP_HDR + index_slots * 2;
    let detail_index_bytes  = index_slots * DETAIL_IDX;
    let data_start = FILE_HEADER + group_section_bytes + detail_index_bytes;

    let mut detail_offsets = vec![0u64; index_slots];
    let mut cur = data_start as u64;
    for g in &sorted {
        if g.detail.is_some() {
            detail_offsets[g.slot_index] = cur;
            cur += detail_block_bytes as u64;
        }
    }

    // Build group slot array.
    let mut group_slots = vec![0u16; index_slots];
    for g in &sorted {
        group_slots[g.slot_index] = g.group_raw;
    }

    let detail_count = sorted.iter().filter(|g| g.detail.is_some()).count();

    let mut w = BufWriter::new(
        File::create(path).with_context(|| format!("Creating {}", path.display()))?,
    );

    // Header
    w.write_all(&DEM_MAGIC.to_le_bytes())?;
    w.write_all(&[VERSION, group_res, detail_res, 0u8])?;
    w.write_all(&(index_slots as u32).to_le_bytes())?;
    w.write_all(&(detail_count as u32).to_le_bytes())?;

    // Group section
    w.write_all(&group_value_offset.to_le_bytes())?;
    w.write_all(&group_value_scale.to_le_bytes())?;
    for &raw in &group_slots { w.write_all(&raw.to_le_bytes())?; }

    // Detail index
    for &off in &detail_offsets { w.write_all(&off.to_le_bytes())?; }

    // Detail blocks in slot order
    for g in &sorted {
        if let Some(ref d) = g.detail {
            w.write_all(&d.value_offset.to_le_bytes())?;
            w.write_all(&d.value_scale.to_le_bytes())?;
            for &s in &d.slots { w.write_all(&s.to_le_bytes())?; }
        }
    }

    w.flush()?;
    Ok(())
}

/// Reader for a combined DEM file (raw `.h3dem` or `.h3dem.zst`).
///
/// Detail blocks are held as individual heap allocations (~33 KB each at r3-8)
/// to avoid a single large contiguous request.
pub struct DemFile {
    pub group_res:     u8,
    pub detail_res:    u8,
    pub group_offset:  f32,
    pub group_scale:   f32,
    pub index_slots:   usize,
    pub slots_per_grp: usize,
    group_slots:       Box<[u16]>,               // [index_slots]
    detail_blocks:     Box<[Option<Box<[u8]>>]>, // [index_slots], each = one raw detail block
}

impl DemFile {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        if path.extension().and_then(|e| e.to_str()) == Some("zst") {
            let dec = zstd::Decoder::new(file)
                .with_context(|| format!("zstd open {}", path.display()))?;
            Self::read_from(dec, path)
        } else {
            Self::read_from(BufReader::new(file), path)
        }
    }

    fn read_from(mut r: impl Read, path: &Path) -> Result<Self> {
        let mut hdr = [0u8; FILE_HEADER];
        r.read_exact(&mut hdr)
            .with_context(|| format!("read header {}", path.display()))?;

        let magic = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        anyhow::ensure!(magic == DEM_MAGIC, "not a valid DEM file (bad magic)");

        let group_res   = hdr[5];
        let detail_res  = hdr[6];
        let index_slots = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize;
        anyhow::ensure!(index_slots == geoid_slot_count(group_res), "index_slots mismatch");

        let mut ghdr = [0u8; GROUP_HDR];
        r.read_exact(&mut ghdr)?;
        let group_offset = f32::from_le_bytes(ghdr[0..4].try_into().unwrap());
        let group_scale  = f32::from_le_bytes(ghdr[4..8].try_into().unwrap());

        let mut raw_slots = vec![0u8; index_slots * 2];
        r.read_exact(&mut raw_slots)?;
        let group_slots: Box<[u16]> = raw_slots
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes(c.try_into().unwrap()))
            .collect::<Vec<_>>()
            .into_boxed_slice();

        let mut raw_idx = vec![0u8; index_slots * DETAIL_IDX];
        r.read_exact(&mut raw_idx)?;
        // write_dem emits blocks in ascending slot order, so iterating slots 0..N
        // reads the stream sequentially — works for both plain and zstd sources.
        let detail_offsets: Vec<u64> = raw_idx
            .chunks_exact(DETAIL_IDX)
            .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
            .collect();

        let slots_per_grp = dem_slot_count(group_res, detail_res);
        let block_len     = DETAIL_BLK_HDR + slots_per_grp * 2;
        let mut detail_blocks: Vec<Option<Box<[u8]>>> = vec![None; index_slots];

        for (slot, &off) in detail_offsets.iter().enumerate() {
            if off != 0 {
                let mut block = vec![0u8; block_len];
                r.read_exact(&mut block)
                    .with_context(|| format!("read detail block slot {slot}"))?;
                detail_blocks[slot] = Some(block.into_boxed_slice());
            }
        }

        Ok(DemFile {
            group_res, detail_res,
            group_offset, group_scale,
            index_slots, slots_per_grp,
            group_slots,
            detail_blocks: detail_blocks.into_boxed_slice(),
        })
    }

    /// Max-peak elevation for `group_cell` (O(1) — for fast LOS pre-scan).
    #[inline]
    pub fn group_peak(&self, group_cell: CellIndex) -> Option<f32> {
        let slot = geoid_slot_index(u64::from(group_cell), self.group_res);
        let raw  = self.group_slots[slot];
        if raw == 0 { None } else { Some(self.group_offset + self.group_scale * raw as f32) }
    }

    /// Detail elevation for `detail_cell` within `group_parent` (O(1)).
    ///
    /// Returns `None` if the group has no detail block or the slot is zero.
    #[inline]
    pub fn detail_elev(&self, detail_cell: CellIndex, group_parent: CellIndex) -> Option<f32> {
        let g_slot = geoid_slot_index(u64::from(group_parent), self.group_res);
        let block  = self.detail_blocks[g_slot].as_deref()?;
        let d_slot = child_slot_index(u64::from(detail_cell), self.group_res, self.detail_res);
        let d_offset = f32::from_le_bytes(block[0..4].try_into().unwrap());
        let d_scale  = f32::from_le_bytes(block[4..8].try_into().unwrap());
        let raw_off  = DETAIL_BLK_HDR + d_slot * 2;
        let raw = u16::from_le_bytes(block[raw_off..raw_off + 2].try_into().unwrap());
        if raw == 0 { None } else { Some(d_offset + d_scale * raw as f32) }
    }

    /// Extract the detail block for `group_cell` (used when rebuilding the file for trim).
    pub fn extract_detail(&self, group_cell: CellIndex) -> Option<DemDetailData> {
        let g_slot = geoid_slot_index(u64::from(group_cell), self.group_res);
        let block  = self.detail_blocks[g_slot].as_deref()?;
        let value_offset = f32::from_le_bytes(block[0..4].try_into().unwrap());
        let value_scale  = f32::from_le_bytes(block[4..8].try_into().unwrap());
        let mut slots = Vec::with_capacity(self.slots_per_grp);
        for i in 0..self.slots_per_grp {
            let b = DETAIL_BLK_HDR + i * 2;
            slots.push(u16::from_le_bytes(block[b..b + 2].try_into().unwrap()));
        }
        Some(DemDetailData { value_offset, value_scale, slots })
    }

    /// Iterate over all non-ocean group slots: yields (slot_index, raw_u16).
    pub fn iter_group_slots(&self) -> impl Iterator<Item = (usize, u16)> + '_ {
        self.group_slots.iter().enumerate()
            .filter_map(|(i, &raw)| if raw != 0 { Some((i, raw)) } else { None })
    }

    pub fn detail_count(&self) -> u32 {
        self.detail_blocks.iter().filter(|b| b.is_some()).count() as u32
    }

    /// Compute total file size for a given number of detail groups (for analysis).
    pub fn projected_size(&self, detail_groups: usize) -> usize {
        let block = DETAIL_BLK_HDR + self.slots_per_grp * 2;
        FILE_HEADER + GROUP_HDR + self.index_slots * 2
            + self.index_slots * DETAIL_IDX
            + detail_groups * block
    }
}
