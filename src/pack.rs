//! Combined DEM file format: group layer (LOS pre-scan) + detail layer (accurate check).
//!
//! Two on-disk layouts are supported, distinguished by the `version` byte in the header.
//!
//! # v1 format (`version = 1`) — monolithic, streaming-friendly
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
//!
//! Detail index (immediately after group section):
//!   u64  × index_slots  — byte offset from file start to detail block (0 = no detail)
//!
//! Detail blocks (remaining data, in slot-index order):
//!   [0..4]  f32  detail_value_offset
//!   [4..8]  f32  detail_value_scale
//!   [8..]   u16  × 7^(detail_res − group_res)  — fine elevations (0 = ocean/flat sentinel)
//! ```
//!
//! # v2 format (`version = 2`) — chunked, client-side partial loading
//!
//! Each group cell's detail block is an independently-compressed zstd frame.  A client
//! can open the file, read the footer to find the TOC, decompress only the group-peaks
//! frame (always small), then seek-and-decompress only the chunk frames for H3 cells
//! near its transceiver(s) — loading and releasing RAM in group-res units.
//!
//! ```text
//! Header (32 bytes, raw):
//!   [0..4]   u32  DEM_MAGIC
//!   [4]      u8   version = 2
//!   [5]      u8   group_res
//!   [6]      u8   detail_res
//!   [7]      u8   reserved = 0
//!   [8..12]  u32  index_slots   = 122 × 7^group_res
//!   [12..16] u32  chunk_count   — number of non-ocean group cells with detail
//!   [16..24] u64  group_frame_offset  (= 32)
//!   [24..28] u32  group_frame_len     — compressed size
//!   [28..32] u32  group_frame_raw     — uncompressed size
//!
//! Group peaks frame (zstd, group_frame_len bytes):
//!   Decompresses to:
//!     [0..4]   f32  group_value_offset
//!     [4..8]   f32  group_value_scale
//!     [8..]    u16  × index_slots
//!
//! Chunk frames (chunk_count independent zstd frames, in ascending slot_index order):
//!   Each decompresses to:
//!     [0..4]   f32  value_offset
//!     [4..8]   f32  value_scale
//!     [8..]    u16  × 7^(detail_res − group_res)
//!
//! Chunk TOC (chunk_count × 24 bytes, raw):
//!   Per entry:
//!     [0..8]   u64  group_cell_raw
//!     [8..16]  u64  frame_offset     (from file start)
//!     [16..20] u32  frame_len        (compressed)
//!     [20..24] u32  frame_raw_len    (uncompressed)
//!
//! Footer (16 bytes, raw):
//!   [0..4]   u32  DEM_MAGIC
//!   [4..8]   u32  chunk_count
//!   [8..16]  u64  toc_offset         (from file start)
//! ```

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};

use anyhow::{Context, Result};
use h3o::CellIndex;
use rayon::prelude::*;

use crate::index::{child_slot_index, dem_slot_count, geoid_slot_count, geoid_slot_index};

pub const DEM_MAGIC: u32 = 0x4D443348; // "H3DM"
const VERSION: u8 = 1;
pub const FILE_HEADER: usize = 16;
const GROUP_HDR: usize = 8;    // f32 offset + f32 scale
const DETAIL_IDX: usize = 8;   // u64 per index entry
const DETAIL_BLK_HDR: usize = 8; // f32 offset + f32 scale per detail block

// v2 constants
const VERSION_V2: u8 = 2;
pub const FILE_HEADER_V2: usize = 32;
pub const TOC_ENTRY_SIZE: usize = 24; // per chunk
pub const FOOTER_SIZE: usize = 16;

/// Per-group data for writing a combined DEM file (v1 or v2).
pub struct DemGroupData {
    /// Raw H3 cell index of this group cell (required for v2 TOC; ignored in v1).
    pub group_cell_raw: u64,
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

// =============================================================================
// v2 — chunked format: independently-compressed per-group zstd frames
// =============================================================================

/// TOC entry as stored on disk (24 bytes, little-endian).
#[derive(Clone, Copy)]
pub struct ChunkTocEntry {
    pub group_cell_raw: u64,
    pub frame_offset:   u64,
    pub frame_len:      u32,
    pub frame_raw_len:  u32,
}

impl ChunkTocEntry {
    fn to_bytes(self) -> [u8; TOC_ENTRY_SIZE] {
        let mut b = [0u8; TOC_ENTRY_SIZE];
        b[0..8] .copy_from_slice(&self.group_cell_raw.to_le_bytes());
        b[8..16].copy_from_slice(&self.frame_offset.to_le_bytes());
        b[16..20].copy_from_slice(&self.frame_len.to_le_bytes());
        b[20..24].copy_from_slice(&self.frame_raw_len.to_le_bytes());
        b
    }

    fn from_bytes(b: &[u8]) -> Self {
        ChunkTocEntry {
            group_cell_raw: u64::from_le_bytes(b[0..8] .try_into().unwrap()),
            frame_offset:   u64::from_le_bytes(b[8..16].try_into().unwrap()),
            frame_len:      u32::from_le_bytes(b[16..20].try_into().unwrap()),
            frame_raw_len:  u32::from_le_bytes(b[20..24].try_into().unwrap()),
        }
    }
}

/// Write a v2 (chunked) DEM file.
///
/// Each non-ocean group cell's detail block is an independently-compressed zstd
/// frame.  The group peaks layer is one additional frame.  A footer at the end
/// points to the TOC, so a reader can seek directly to the relevant chunks
/// without decompressing the whole file.
///
/// `progress` is called after each chunk is compressed with `(done, total)`.
/// Pass `|_, _| {}` for no progress output.  The callback must be `Sync` because
/// chunk compression runs in parallel via rayon.
pub fn write_dem_chunked(
    path:               &Path,
    group_res:          u8,
    detail_res:         u8,
    group_value_offset: f32,
    group_value_scale:  f32,
    groups:             &[DemGroupData],
    zstd_level:         i32,
    progress:           impl Fn(usize, usize) + Sync,
) -> Result<()> {
    let index_slots    = geoid_slot_count(group_res);
    let slots_per_grp  = dem_slot_count(group_res, detail_res);
    let block_raw_len  = DETAIL_BLK_HDR + slots_per_grp * 2;

    // Sort by slot_index for deterministic output.
    let mut sorted: Vec<&DemGroupData> = groups.iter().collect();
    sorted.sort_unstable_by_key(|g| g.slot_index);

    // Build and compress the group peaks frame.
    let mut grp_raw = Vec::with_capacity(GROUP_HDR + index_slots * 2);
    grp_raw.extend_from_slice(&group_value_offset.to_le_bytes());
    grp_raw.extend_from_slice(&group_value_scale.to_le_bytes());
    let mut grp_slots = vec![0u16; index_slots];
    for g in &sorted { grp_slots[g.slot_index] = g.group_raw; }
    for &s in &grp_slots { grp_raw.extend_from_slice(&s.to_le_bytes()); }
    let grp_frame = zstd::encode_all(grp_raw.as_slice(), zstd_level)
        .context("compressing group peaks frame")?;

    // Compress each detail block into its own frame in parallel (slot order preserved by rayon).
    let detail_groups: Vec<&&DemGroupData> = sorted.iter()
        .filter(|g| g.detail.is_some())
        .collect();
    let chunk_count = detail_groups.len();
    let counter = AtomicUsize::new(0);

    let chunk_frame_results: Vec<anyhow::Result<Vec<u8>>> = detail_groups
        .par_iter()
        .map(|g| {
            let d = g.detail.as_ref().unwrap();
            let mut raw = Vec::with_capacity(block_raw_len);
            raw.extend_from_slice(&d.value_offset.to_le_bytes());
            raw.extend_from_slice(&d.value_scale.to_le_bytes());
            for &s in &d.slots { raw.extend_from_slice(&s.to_le_bytes()); }
            let compressed = zstd::encode_all(raw.as_slice(), zstd_level)
                .context("compressing chunk frame")?;
            let done = counter.fetch_add(1, Ordering::Relaxed) + 1;
            progress(done, chunk_count);
            Ok(compressed)
        })
        .collect();

    let chunk_frames: Vec<Vec<u8>> = chunk_frame_results
        .into_iter()
        .collect::<anyhow::Result<_>>()?;

    // Compute layout (all sizes known now — write in one sequential pass).
    let group_frame_offset = FILE_HEADER_V2 as u64;
    let mut cur_offset = group_frame_offset + grp_frame.len() as u64;

    let mut toc: Vec<ChunkTocEntry> = Vec::with_capacity(chunk_count);
    for (g, frame) in detail_groups.iter().zip(chunk_frames.iter()) {
        let frame_raw_len = (DETAIL_BLK_HDR + slots_per_grp * 2) as u32;
        toc.push(ChunkTocEntry {
            group_cell_raw: g.group_cell_raw,
            frame_offset:   cur_offset,
            frame_len:      frame.len() as u32,
            frame_raw_len,
        });
        cur_offset += frame.len() as u64;
    }
    let toc_offset = cur_offset;

    // Write file.
    let mut w = BufWriter::new(
        File::create(path).with_context(|| format!("Creating {}", path.display()))?,
    );

    // Header (32 bytes)
    w.write_all(&DEM_MAGIC.to_le_bytes())?;
    w.write_all(&[VERSION_V2, group_res, detail_res, 0u8])?;
    w.write_all(&(index_slots as u32).to_le_bytes())?;
    w.write_all(&(chunk_count as u32).to_le_bytes())?;
    w.write_all(&group_frame_offset.to_le_bytes())?;
    w.write_all(&(grp_frame.len() as u32).to_le_bytes())?;
    w.write_all(&(grp_raw.len() as u32).to_le_bytes())?;

    // Group peaks frame
    w.write_all(&grp_frame)?;

    // Chunk frames
    for frame in &chunk_frames { w.write_all(frame)?; }

    // TOC
    for entry in &toc { w.write_all(&entry.to_bytes())?; }

    // Footer (16 bytes)
    w.write_all(&DEM_MAGIC.to_le_bytes())?;
    w.write_all(&(chunk_count as u32).to_le_bytes())?;
    w.write_all(&toc_offset.to_le_bytes())?;

    w.flush()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// ChunkedDemFile — lazy reader for v2 files
// ---------------------------------------------------------------------------

/// Seekable reader for a v2 chunked DEM file.
///
/// The group peaks layer is always held in memory (small).  Detail chunks are
/// loaded on demand — call [`load_chunk`] / [`load_for_cells`] before querying
/// detail elevations, and [`unload_chunk`] / [`unload_all`] to release RAM.
///
/// `ChunkedDemFile` is `Send + Sync`; wrap in `Arc` to share across threads.
pub struct ChunkedDemFile {
    file:          Mutex<File>,
    pub group_res:     u8,
    pub detail_res:    u8,
    pub group_offset:  f32,
    pub group_scale:   f32,
    pub index_slots:   usize,
    pub slots_per_grp: usize,
    group_slots:   Box<[u16]>,                          // [index_slots] — always loaded
    toc:           Box<[ChunkTocEntry]>,                // [chunk_count]
    toc_by_slot:   Box<[Option<u32>]>,                  // [index_slots] → toc index
    detail_blocks: RwLock<Box<[Option<Box<[u8]>>]>>,    // [index_slots] — lazily populated
}

impl ChunkedDemFile {
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path)
            .with_context(|| format!("open {}", path.display()))?;

        // Read and validate header.
        let mut hdr = [0u8; FILE_HEADER_V2];
        file.read_exact(&mut hdr).context("read v2 header")?;

        let magic = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        anyhow::ensure!(magic == DEM_MAGIC, "not a valid DEM file (bad magic)");
        anyhow::ensure!(hdr[4] == VERSION_V2, "expected v2 DEM file (version byte = {})", hdr[4]);

        let group_res   = hdr[5];
        let detail_res  = hdr[6];
        let index_slots = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize;
        let chunk_count = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
        let grp_frame_offset = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
        let grp_frame_len    = u32::from_le_bytes(hdr[24..28].try_into().unwrap()) as usize;

        // Read footer to get toc_offset (seek from end).
        file.seek(SeekFrom::End(-(FOOTER_SIZE as i64)))
            .context("seek to footer")?;
        let mut footer = [0u8; FOOTER_SIZE];
        file.read_exact(&mut footer).context("read footer")?;
        let fmagic      = u32::from_le_bytes(footer[0..4].try_into().unwrap());
        let fchunks     = u32::from_le_bytes(footer[4..8].try_into().unwrap()) as usize;
        let toc_offset  = u64::from_le_bytes(footer[8..16].try_into().unwrap());
        anyhow::ensure!(fmagic == DEM_MAGIC, "bad footer magic");
        anyhow::ensure!(fchunks == chunk_count, "footer/header chunk_count mismatch");

        // Read TOC.
        file.seek(SeekFrom::Start(toc_offset)).context("seek to TOC")?;
        let mut toc_raw = vec![0u8; chunk_count * TOC_ENTRY_SIZE];
        file.read_exact(&mut toc_raw).context("read TOC")?;
        let toc: Box<[ChunkTocEntry]> = toc_raw
            .chunks_exact(TOC_ENTRY_SIZE)
            .map(ChunkTocEntry::from_bytes)
            .collect::<Vec<_>>()
            .into_boxed_slice();

        // Build slot → toc-index map.
        let mut toc_by_slot: Vec<Option<u32>> = vec![None; index_slots];
        for (i, entry) in toc.iter().enumerate() {
            let slot = geoid_slot_index(entry.group_cell_raw, group_res);
            toc_by_slot[slot] = Some(i as u32);
        }

        // Decompress group peaks frame.
        file.seek(SeekFrom::Start(grp_frame_offset)).context("seek to group frame")?;
        let mut grp_compressed = vec![0u8; grp_frame_len];
        file.read_exact(&mut grp_compressed).context("read group frame")?;
        let grp_raw = zstd::decode_all(grp_compressed.as_slice())
            .context("decompress group peaks frame")?;
        anyhow::ensure!(grp_raw.len() >= GROUP_HDR + index_slots * 2, "group frame truncated");

        let group_offset = f32::from_le_bytes(grp_raw[0..4].try_into().unwrap());
        let group_scale  = f32::from_le_bytes(grp_raw[4..8].try_into().unwrap());
        let group_slots: Box<[u16]> = grp_raw[GROUP_HDR..]
            .chunks_exact(2)
            .take(index_slots)
            .map(|c| u16::from_le_bytes(c.try_into().unwrap()))
            .collect::<Vec<_>>()
            .into_boxed_slice();

        let slots_per_grp = dem_slot_count(group_res, detail_res);
        let detail_blocks = RwLock::new(vec![None::<Box<[u8]>>; index_slots].into_boxed_slice());

        Ok(ChunkedDemFile {
            file: Mutex::new(file),
            group_res, detail_res,
            group_offset, group_scale,
            index_slots, slots_per_grp,
            group_slots,
            toc,
            toc_by_slot: toc_by_slot.into_boxed_slice(),
            detail_blocks,
        })
    }

    // -------------------------------------------------------------------------
    // Chunk management
    // -------------------------------------------------------------------------

    /// Load the detail chunk for `group_cell` from disk.
    ///
    /// Returns `true` if the chunk exists (land, has detail), `false` for ocean
    /// or groups without a detail block.  A no-op if already loaded.
    pub fn load_chunk(&self, group_cell: CellIndex) -> Result<bool> {
        let g_slot = geoid_slot_index(u64::from(group_cell), self.group_res);
        let toc_idx = match self.toc_by_slot[g_slot] {
            Some(i) => i as usize,
            None    => return Ok(false),
        };

        // Fast path: already loaded.
        {
            if self.detail_blocks.read().unwrap()[g_slot].is_some() {
                return Ok(true);
            }
        }

        let entry = &self.toc[toc_idx];
        let compressed = {
            let mut f = self.file.lock().unwrap();
            f.seek(SeekFrom::Start(entry.frame_offset))
                .with_context(|| format!("seek chunk slot {g_slot}"))?;
            let mut buf = vec![0u8; entry.frame_len as usize];
            f.read_exact(&mut buf)
                .with_context(|| format!("read chunk slot {g_slot}"))?;
            buf
        };
        let decompressed = zstd::decode_all(compressed.as_slice())
            .with_context(|| format!("decompress chunk slot {g_slot}"))?;

        let mut blocks = self.detail_blocks.write().unwrap();
        if blocks[g_slot].is_none() {
            blocks[g_slot] = Some(decompressed.into_boxed_slice());
        }
        Ok(true)
    }

    /// Unload the detail chunk for `group_cell`, freeing its RAM.
    ///
    /// Returns `true` if a chunk was actually unloaded.
    pub fn unload_chunk(&self, group_cell: CellIndex) -> bool {
        let g_slot = geoid_slot_index(u64::from(group_cell), self.group_res);
        let mut blocks = self.detail_blocks.write().unwrap();
        blocks[g_slot].take().is_some()
    }

    /// Load detail chunks for all cells in `cells`.  Cells with no detail block
    /// are silently skipped.  Returns the number of chunks newly loaded.
    pub fn load_for_cells(
        &self,
        cells: impl IntoIterator<Item = CellIndex>,
    ) -> Result<usize> {
        let mut loaded = 0usize;
        for cell in cells {
            if self.load_chunk(cell)? { loaded += 1; }
        }
        Ok(loaded)
    }

    /// Unload all currently-held detail chunks.
    pub fn unload_all(&self) {
        let mut blocks = self.detail_blocks.write().unwrap();
        for b in blocks.iter_mut() { *b = None; }
    }

    /// How many detail chunks are currently loaded into RAM.
    pub fn loaded_chunk_count(&self) -> usize {
        self.detail_blocks.read().unwrap().iter().filter(|b| b.is_some()).count()
    }

    // -------------------------------------------------------------------------
    // Elevation queries (same semantics as DemFile)
    // -------------------------------------------------------------------------

    /// Max-peak elevation for `group_cell` (O(1), always available).
    #[inline]
    pub fn group_peak(&self, group_cell: CellIndex) -> Option<f32> {
        let slot = geoid_slot_index(u64::from(group_cell), self.group_res);
        let raw  = self.group_slots[slot];
        if raw == 0 { None } else { Some(self.group_offset + self.group_scale * raw as f32) }
    }

    /// Detail elevation for `detail_cell` within `group_parent`.
    ///
    /// Returns `None` if the chunk is not loaded or the slot is zero (ocean).
    /// Call [`load_chunk`] first.
    #[inline]
    pub fn detail_elev(&self, detail_cell: CellIndex, group_parent: CellIndex) -> Option<f32> {
        let g_slot = geoid_slot_index(u64::from(group_parent), self.group_res);
        let blocks = self.detail_blocks.read().unwrap();
        let block  = blocks[g_slot].as_deref()?;
        let d_slot = child_slot_index(u64::from(detail_cell), self.group_res, self.detail_res);
        let d_offset = f32::from_le_bytes(block[0..4].try_into().unwrap());
        let d_scale  = f32::from_le_bytes(block[4..8].try_into().unwrap());
        let raw_off  = DETAIL_BLK_HDR + d_slot * 2;
        let raw = u16::from_le_bytes(block[raw_off..raw_off + 2].try_into().unwrap());
        if raw == 0 { None } else { Some(d_offset + d_scale * raw as f32) }
    }

    pub fn total_chunk_count(&self) -> usize { self.toc.len() }
}
