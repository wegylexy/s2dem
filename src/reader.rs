//! Memory-mapped readers for `.h3g` (geoid) and `.h3dem` (DEM) files.
//!
//! # File format
//!
//! All files share a 12-byte little-endian header followed by a flat u16 slot array:
//!
//! ```text
//!  [0..4]   f32  value_offset   metres; value = offset + scale × raw_u16
//!                               (raw = 0 is sentinel for DEM files: ocean / no-fine-data)
//!  [4..8]   f32  value_scale    metres per u16 step
//!  [8]      u8   parent_res     0 for global files; GROUP_RES for fine group files
//!  [9]      u8   child_res      H3 resolution of the stored cells
//!  [10..12] u16  padding (zero)
//!  [12..]   u16  slot array
//! ```
//!
//! # Slot indices
//!
//! - **Geoid / Coarse DEM** (global): `geoid_slot_index(cell, child_res)`
//! - **Fine DEM group file**: `child_slot_index(fine_cell, group_res, fine_res)`
//!
//! See [`crate::index`] for the bit-extraction formulas.

use std::fs::File;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use h3o::{CellIndex, LatLng, Resolution};
use lru::LruCache;
use memmap2::Mmap;

use crate::index::{child_slot_index, dem_slot_count, geoid_slot_count, geoid_slot_index};

// ---------------------------------------------------------------------------
// Header
// ---------------------------------------------------------------------------

const HEADER_BYTES: usize = 12;

struct Header {
    value_offset: f32,
    value_scale:  f32,
    parent_res:   u8,
    child_res:    u8,
}

fn parse_header(data: &[u8]) -> Header {
    Header {
        value_offset: f32::from_le_bytes(data[0..4].try_into().unwrap()),
        value_scale:  f32::from_le_bytes(data[4..8].try_into().unwrap()),
        parent_res:   data[8],
        child_res:    data[9],
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn open_mmap(path: &Path) -> Result<Mmap> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    // SAFETY: file is read-only and held open for the lifetime of the Mmap.
    let mmap = unsafe { Mmap::map(&file) }
        .with_context(|| format!("mmap {}", path.display()))?;
    #[cfg(unix)]
    let _ = mmap.advise(memmap2::Advice::Random);
    Ok(mmap)
}

/// Decode a slot from a geoid file.  Raw = 0 is a valid geoid value.
#[inline(always)]
fn decode_geoid(mmap: &Mmap, offset: f32, scale: f32, slot: usize) -> f32 {
    let byte_off = HEADER_BYTES + slot * 2;
    let raw = u16::from_le_bytes([mmap[byte_off], mmap[byte_off + 1]]);
    offset + scale * raw as f32
}

/// Decode a slot from a DEM file.  Raw = 0 → `None` (ocean / no-fine-data sentinel).
#[inline(always)]
fn decode_dem(mmap: &Mmap, offset: f32, scale: f32, slot: usize) -> Option<f32> {
    let byte_off = HEADER_BYTES + slot * 2;
    let raw = u16::from_le_bytes([mmap[byte_off], mmap[byte_off + 1]]);
    if raw == 0 { None } else { Some(offset + scale * raw as f32) }
}

// ---------------------------------------------------------------------------
// Fine-group data (per GROUP_RES cell)
// ---------------------------------------------------------------------------

/// Memory-mapped fine DEM group file: one `.h3dem` file per GROUP_RES cell.
struct FineGroup {
    mmap:         Mmap,
    value_offset: f32,
    value_scale:  f32,
    group_res:    u8,
    fine_res:     u8,
}

impl FineGroup {
    fn open(path: &Path) -> Result<Self> {
        let mmap = open_mmap(path)?;
        let hdr  = parse_header(&mmap);

        let expected = HEADER_BYTES + dem_slot_count(hdr.parent_res, hdr.child_res) * 2;
        anyhow::ensure!(
            mmap.len() >= expected,
            "fine DEM file {} truncated (expected ≥ {} bytes, got {})",
            path.display(), expected, mmap.len()
        );

        Ok(FineGroup {
            mmap,
            value_offset: hdr.value_offset,
            value_scale:  hdr.value_scale,
            group_res:    hdr.parent_res,
            fine_res:     hdr.child_res,
        })
    }

    /// Elevation for `fine_cell`.  Returns `None` for ocean/no-fine-data (raw = 0)
    /// or resolution mismatch.
    #[inline]
    fn get(&self, fine_cell: CellIndex) -> Option<f32> {
        if u8::from(fine_cell.resolution()) != self.fine_res {
            return None;
        }
        let slot = child_slot_index(u64::from(fine_cell), self.group_res, self.fine_res);
        decode_dem(&self.mmap, self.value_offset, self.value_scale, slot)
    }
}

// ---------------------------------------------------------------------------
// DEM reader
// ---------------------------------------------------------------------------

/// Tri-layer DEM reader: coarse (global mmap) + fine (per-group LRU cache).
///
/// ## Lookup logic
///
/// 1. Convert (lat, lng) to the `fine_res` H3 cell.
/// 2. Find its `group_res` parent.
/// 3. If a fine group file exists for that parent: read the fine slot.
///    - If slot == 0 (flat area): fall back to step 4.
/// 4. Read the `coarse_res` cell from the global coarse file.
///    - If slot == 0 there too: ocean → `None`.
///
/// ## Resolution convention
///
/// - `coarse_res` < `fine_res`; `group_res` ≤ `coarse_res`.
/// - The coarse file is named `dem-coarse-h3r{C}.h3dem` and lives in the
///   same directory as the fine group files.
///
/// `DemReader` is `Send + Sync`; share via `Arc` across threads.
pub struct DemReader {
    // Coarse global file (all cells at coarse_res, indexed by geoid_slot_index).
    coarse_mmap:   Mmap,
    coarse_offset: f32,
    coarse_scale:  f32,
    coarse_res:    Resolution,

    // Fine group files (indexed by child_slot_index, one per group_res cell).
    fine_dir:  PathBuf,
    fine_res:  Resolution,
    group_res: Resolution,
    cache:     Mutex<LruCache<u64, Arc<FineGroup>>>,
}

impl DemReader {
    /// Open the coarse DEM file and prepare the fine-group directory.
    ///
    /// * `coarse_path` — path to `dem-coarse-h3r{C}.h3dem`.
    /// * `fine_dir` — directory containing fine `.h3dem` group files.
    /// * `fine_res` — the `--fine-resolution` used when generating.
    /// * `group_res` — the `--group-resolution` used when generating.
    /// * `cache_files` — max open fine group files (64 is a good default).
    pub fn open(
        coarse_path: impl AsRef<Path>,
        fine_dir: impl AsRef<Path>,
        fine_res: Resolution,
        group_res: Resolution,
        cache_files: usize,
    ) -> Result<Self> {
        let coarse_path = coarse_path.as_ref();
        let coarse_mmap = open_mmap(coarse_path)?;
        let hdr = parse_header(&coarse_mmap);

        let coarse_res = Resolution::try_from(hdr.child_res)
            .map_err(|_| anyhow::anyhow!("corrupt coarse DEM file: invalid resolution byte"))?;

        let expected = HEADER_BYTES + geoid_slot_count(hdr.child_res) * 2;
        anyhow::ensure!(
            coarse_mmap.len() >= expected,
            "coarse DEM file {} truncated (expected ≥ {} bytes, got {})",
            coarse_path.display(), expected, coarse_mmap.len()
        );

        Ok(DemReader {
            coarse_offset: hdr.value_offset,
            coarse_scale:  hdr.value_scale,
            coarse_mmap,
            coarse_res,
            fine_dir: fine_dir.as_ref().to_owned(),
            fine_res,
            group_res,
            cache: Mutex::new(LruCache::new(
                NonZeroUsize::new(cache_files.max(1)).unwrap(),
            )),
        })
    }

    // -------------------------------------------------------------------------
    // Primary lookups
    // -------------------------------------------------------------------------

    /// Peak elevation at (lat °, lng °).
    ///
    /// Queries the fine layer first (higher accuracy); falls back to the coarse
    /// layer if no fine data is available for that location.  Returns `None`
    /// for ocean / no-data.
    pub fn elevation_at(&self, lat: f64, lng: f64) -> Result<Option<f32>> {
        let fine_cell = LatLng::new(lat, lng)
            .context("invalid lat/lng")?
            .to_cell(self.fine_res);
        self.elevation_at_cell(fine_cell)
    }

    /// Peak elevation for a cell at `fine_res`.
    ///
    /// Fine layer is tried first; falls back to coarse if slot = 0 or no file.
    pub fn elevation_at_cell(&self, fine_cell: CellIndex) -> Result<Option<f32>> {
        // Fine lookup.
        if let Some(group_parent) = fine_cell.parent(self.group_res) {
            if let Some(fg) = self.fine_group_for(group_parent)? {
                if let Some(val) = fg.get(fine_cell) {
                    return Ok(Some(val));
                }
                // slot == 0: flat area, fall through to coarse.
            }
        }
        // Coarse fallback.
        let coarse_cell = fine_cell
            .parent(self.coarse_res)
            .ok_or_else(|| anyhow::anyhow!("fine_res ≤ coarse_res; check DemReader config"))?;
        Ok(self.coarse_lookup(coarse_cell))
    }

    /// Elevation for a cell at **any** H3 resolution.
    ///
    /// | Query vs fine_res | Behaviour |
    /// |---|---|
    /// | Equal | [`elevation_at_cell`] |
    /// | Finer | Snap to fine_res parent → [`elevation_at_cell`] |
    /// | Coarser but ≥ coarse_res | Snap centre to fine_res → [`elevation_at_cell`] |
    /// | Coarser than coarse_res | Snap centre to coarse_res → coarse-only lookup |
    pub fn elevation_at_cell_any(&self, cell: CellIndex) -> Result<Option<f32>> {
        let qr = cell.resolution();
        let fr = self.fine_res;
        let cr = self.coarse_res;

        if qr == fr {
            return self.elevation_at_cell(cell);
        }
        if qr > fr {
            // Finer than fine_res: snap to fine_res parent.
            let snapped = cell.parent(fr)
                .ok_or_else(|| anyhow::anyhow!("resolution ordering error"))?;
            return self.elevation_at_cell(snapped);
        }
        // Coarser than fine_res.
        let ll: LatLng = cell.into();
        if qr >= cr {
            // Between coarse and fine: snap centre to fine_res.
            let snapped = ll.to_cell(fr);
            return self.elevation_at_cell(snapped);
        }
        // Coarser than coarse: snap centre to coarse_res.
        let coarse_cell = ll.to_cell(cr);
        Ok(self.coarse_lookup(coarse_cell))
    }

    // -------------------------------------------------------------------------
    // Coarse-only lookups
    // -------------------------------------------------------------------------

    /// Peak elevation at (lat °, lng °) using the coarse layer only.
    ///
    /// Fast O(1) lookup; useful for LOS early-out where fine detail is not
    /// needed.
    pub fn coarse_elevation_at(&self, lat: f64, lng: f64) -> Result<Option<f32>> {
        let cell = LatLng::new(lat, lng)
            .context("invalid lat/lng")?
            .to_cell(self.coarse_res);
        Ok(self.coarse_lookup(cell))
    }

    // -------------------------------------------------------------------------
    // Smooth / interpolated lookups
    // -------------------------------------------------------------------------

    /// Elevation at (lat °, lng °) with IDW smoothing over the k=1 ring of
    /// coarse cells.
    ///
    /// Produces a smooth gradient across coarse cell boundaries.  Always uses
    /// the coarse layer for consistency (mixing fine and coarse values in the
    /// same IDW ring is semantically ambiguous).
    pub fn elevation_at_smooth(&self, lat: f64, lng: f64) -> Result<Option<f32>> {
        let center = LatLng::new(lat, lng)
            .context("invalid lat/lng")?
            .to_cell(self.coarse_res);
        self.coarse_idw_k1(center, lat, lng)
    }

    /// Like [`elevation_at_cell_any`] but applies IDW smoothing over the k=1
    /// ring at the appropriate coarse resolution for a gradient effect.
    pub fn elevation_at_cell_smooth(&self, query_cell: CellIndex) -> Result<Option<f32>> {
        let ll: LatLng = query_cell.into();
        let center = ll.to_cell(self.coarse_res);
        self.coarse_idw_k1(center, ll.lat(), ll.lng())
    }

    // -------------------------------------------------------------------------
    // Pre-warming
    // -------------------------------------------------------------------------

    /// Eagerly open fine group files for all `cells` (at any resolution ≥ group_res).
    pub fn prefetch(&self, cells: impl IntoIterator<Item = CellIndex>) -> Result<()> {
        for cell in cells {
            if let Some(parent) = cell.parent(self.group_res) {
                self.fine_group_for(parent)?;
            }
        }
        Ok(())
    }

    /// Eagerly open fine group files touching `[lat_min, lat_max] × [lng_min, lng_max]`.
    pub fn prefetch_bbox(
        &self,
        lat_min: f64, lat_max: f64,
        lng_min: f64, lng_max: f64,
    ) -> Result<()> {
        let lat_mid = (lat_min + lat_max) / 2.0;
        let lng_mid = (lng_min + lng_max) / 2.0;
        let samples = [
            (lat_min, lng_min), (lat_min, lng_max),
            (lat_max, lng_min), (lat_max, lng_max),
            (lat_mid, lng_mid), (lat_min, lng_mid),
            (lat_max, lng_mid), (lat_mid, lng_min),
            (lat_mid, lng_max),
        ];
        let cells: Vec<CellIndex> = samples.into_iter().filter_map(|(la, lo)| {
            LatLng::new(la, lo).ok().map(|ll| ll.to_cell(self.group_res))
        }).collect();
        self.prefetch(cells)
    }

    // -------------------------------------------------------------------------
    // Accessors
    // -------------------------------------------------------------------------

    pub fn coarse_resolution(&self) -> Resolution { self.coarse_res }
    pub fn fine_resolution(&self)   -> Resolution { self.fine_res }
    pub fn group_resolution(&self)  -> Resolution { self.group_res }

    // -------------------------------------------------------------------------
    // Private helpers
    // -------------------------------------------------------------------------

    fn coarse_lookup(&self, coarse_cell: CellIndex) -> Option<f32> {
        let slot = geoid_slot_index(u64::from(coarse_cell), u8::from(self.coarse_res));
        decode_dem(&self.coarse_mmap, self.coarse_offset, self.coarse_scale, slot)
    }

    fn coarse_idw_k1(&self, center: CellIndex, lat: f64, lng: f64) -> Result<Option<f32>> {
        let mut weighted_sum = 0.0f64;
        let mut weight_total = 0.0f64;

        for neighbor in center.grid_disk_safe(1) {
            if let Some(val) = self.coarse_lookup(neighbor) {
                let n_ll: LatLng = neighbor.into();
                let dlat = n_ll.lat() - lat;
                let dlng = n_ll.lng() - lng;
                // 1e-14 prevents division by zero when query is exactly at a cell centre.
                let d2 = (dlat * dlat + dlng * dlng).max(1e-14);
                weighted_sum += val as f64 / d2;
                weight_total += 1.0 / d2;
            }
        }

        if weight_total == 0.0 { return Ok(None); }
        Ok(Some((weighted_sum / weight_total) as f32))
    }

    /// Return the cached FineGroup for `group_parent`, opening it if needed.
    /// Returns `Ok(None)` if the group file does not exist (flat / all-ocean group).
    fn fine_group_for(&self, group_parent: CellIndex) -> Result<Option<Arc<FineGroup>>> {
        let id = u64::from(group_parent);

        // Fast path: LRU hit.
        {
            let mut cache = self.cache.lock().unwrap();
            if let Some(fg) = cache.get(&id) {
                return Ok(Some(Arc::clone(fg)));
            }
        }

        // Slow path: open file.  Lock released during I/O so other threads can
        // serve cache hits concurrently.
        let path = self.fine_dir.join(format!("{group_parent}.h3dem"));
        if !path.exists() {
            return Ok(None); // flat or all-ocean group
        }

        let fg = Arc::new(FineGroup::open(&path)?);
        self.cache.lock().unwrap().put(id, Arc::clone(&fg));
        Ok(Some(fg))
    }
}

// ---------------------------------------------------------------------------
// Geoid reader
// ---------------------------------------------------------------------------

/// Memory-mapped reader for a single `.h3g` geoid-undulation file.
///
/// Lookups are O(1) — the slot index is computed directly from the H3 cell
/// ID bits (see [`crate::index`]).  Share via `Arc<GeoidReader>`; no locks needed.
pub struct GeoidReader {
    mmap:         Mmap,
    value_offset: f32,
    value_scale:  f32,
    resolution:   Resolution,
}

impl GeoidReader {
    /// Open a `.h3g` geoid file (e.g. `egm96-h3r3.h3g`).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let mmap = open_mmap(path)?;
        let hdr  = parse_header(&mmap);

        let resolution = Resolution::try_from(hdr.child_res)
            .map_err(|_| anyhow::anyhow!("corrupt geoid file: invalid resolution byte"))?;

        let expected = HEADER_BYTES + geoid_slot_count(hdr.child_res) * 2;
        anyhow::ensure!(
            mmap.len() >= expected,
            "geoid file {} truncated (expected ≥ {} bytes, got {})",
            path.display(), expected, mmap.len()
        );

        Ok(GeoidReader { mmap, value_offset: hdr.value_offset, value_scale: hdr.value_scale, resolution })
    }

    /// Geoid undulation in metres for a cell at this file's resolution.
    /// Returns `None` only when `cell` is at the wrong resolution.
    #[inline]
    pub fn undulation_at_cell(&self, cell: CellIndex) -> Option<f32> {
        if cell.resolution() != self.resolution { return None; }
        let slot = geoid_slot_index(u64::from(cell), u8::from(self.resolution));
        Some(decode_geoid(&self.mmap, self.value_offset, self.value_scale, slot))
    }

    /// Geoid undulation in metres for the point (lat °, lng °).
    pub fn undulation_at(&self, lat: f64, lng: f64) -> Result<f32> {
        let cell = LatLng::new(lat, lng)
            .context("invalid lat/lng")?
            .to_cell(self.resolution);
        let slot = geoid_slot_index(u64::from(cell), u8::from(self.resolution));
        Ok(decode_geoid(&self.mmap, self.value_offset, self.value_scale, slot))
    }

    /// Like [`undulation_at`] but with IDW smoothing over the k=1 ring.
    pub fn undulation_at_smooth(&self, lat: f64, lng: f64) -> Result<f32> {
        let center = LatLng::new(lat, lng)
            .context("invalid lat/lng")?
            .to_cell(self.resolution);

        let mut weighted_sum = 0.0f64;
        let mut weight_total = 0.0f64;

        for neighbor in center.grid_disk_safe(1) {
            if let Some(val) = self.undulation_at_cell(neighbor) {
                let n_ll: LatLng = neighbor.into();
                let dlat = n_ll.lat() - lat;
                let dlng = n_ll.lng() - lng;
                let d2 = (dlat * dlat + dlng * dlng).max(1e-14);
                weighted_sum += val as f64 / d2;
                weight_total += 1.0 / d2;
            }
        }

        if weight_total == 0.0 { return self.undulation_at(lat, lng); }
        Ok((weighted_sum / weight_total) as f32)
    }

    /// The H3 resolution of the cells in this file.
    pub fn resolution(&self) -> Resolution { self.resolution }

    /// Convert an ellipsoidal elevation to mean-sea-level height.
    /// `msl = ellipsoidal − undulation`
    #[inline]
    pub fn to_msl(&self, cell: CellIndex, ellipsoidal_m: f32) -> Option<f32> {
        Some(ellipsoidal_m - self.undulation_at_cell(cell)?)
    }
}
