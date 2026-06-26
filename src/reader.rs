//! Memory-mapped readers for `.h3g` (geoid) and `.h3dem` (combined DEM) files.
//!
//! # DEM lookup logic
//!
//! 1. Convert (lat, lng) to a detail-res H3 cell.
//! 2. Find its group-res parent.
//! 3. Try the detail block for that group (O(1) via pack index).
//!    - If the group has no detail or the detail slot is 0: fall back to step 4.
//! 4. Return the group-layer peak for the group cell, or `None` for ocean.
//!
//! [`DemReader`] is `Send + Sync`; share via `Arc` across threads.

use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result};
use h3o::{CellIndex, LatLng, Resolution};
use memmap2::Mmap;
use std::fs::File;

use crate::index::{geoid_slot_count, geoid_slot_index};
use crate::pack::{ChunkedDemFile, DemFile};

// ---------------------------------------------------------------------------
// Backing store — mmap for raw files, heap buffer for .zst files
// ---------------------------------------------------------------------------

enum MappedData {
    Mmap(Mmap),
    Buf(Vec<u8>),
}

impl std::ops::Deref for MappedData {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Mmap(m) => m,
            Self::Buf(v) => v,
        }
    }
}

fn open_mmap(path: &Path) -> Result<Mmap> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mmap = unsafe { Mmap::map(&file) }
        .with_context(|| format!("mmap {}", path.display()))?;
    #[cfg(unix)]
    let _ = mmap.advise(memmap2::Advice::Random);
    Ok(mmap)
}

/// Open a raw or zstd-compressed file.  `.zst` extension → decompress into memory.
fn open_data(path: &Path) -> Result<MappedData> {
    if path.extension().and_then(|e| e.to_str()) == Some("zst") {
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let mut decoder = zstd::Decoder::new(file)
            .with_context(|| format!("zstd open {}", path.display()))?;
        let mut buf = Vec::new();
        decoder.read_to_end(&mut buf)
            .with_context(|| format!("zstd decompress {}", path.display()))?;
        Ok(MappedData::Buf(buf))
    } else {
        open_mmap(path).map(MappedData::Mmap)
    }
}

// ---------------------------------------------------------------------------
// Geoid reader — 12-byte header + flat u16 slot array
// ---------------------------------------------------------------------------

const GEOID_HEADER: usize = 12;

/// Memory-mapped reader for a single `.h3g` (or `.h3g.zst`) geoid-undulation file.
pub struct GeoidReader {
    mmap:         MappedData,
    value_offset: f32,
    value_scale:  f32,
    resolution:   Resolution,
}

impl GeoidReader {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let mmap = open_data(path)?;

        let value_offset = f32::from_le_bytes(mmap[0..4].try_into().unwrap());
        let value_scale  = f32::from_le_bytes(mmap[4..8].try_into().unwrap());
        let child_res    = mmap[9];

        let resolution = Resolution::try_from(child_res)
            .map_err(|_| anyhow::anyhow!("corrupt geoid file: invalid resolution byte"))?;

        let expected = GEOID_HEADER + geoid_slot_count(child_res) * 2;
        anyhow::ensure!(
            mmap.len() >= expected,
            "geoid file {} truncated (expected ≥ {} bytes, got {})",
            path.display(), expected, mmap.len()
        );

        Ok(GeoidReader { mmap, value_offset, value_scale, resolution })
    }

    #[inline]
    pub fn undulation_at_cell(&self, cell: CellIndex) -> Option<f32> {
        if cell.resolution() != self.resolution { return None; }
        let slot = geoid_slot_index(u64::from(cell), u8::from(self.resolution));
        let b = GEOID_HEADER + slot * 2;
        let raw = u16::from_le_bytes(self.mmap[b..b + 2].try_into().unwrap());
        Some(self.value_offset + self.value_scale * raw as f32)
    }

    pub fn undulation_at(&self, lat: f64, lng: f64) -> Result<f32> {
        let cell = LatLng::new(lat, lng)
            .context("invalid lat/lng")?
            .to_cell(self.resolution);
        let slot = geoid_slot_index(u64::from(cell), u8::from(self.resolution));
        let b = GEOID_HEADER + slot * 2;
        let raw = u16::from_le_bytes(self.mmap[b..b + 2].try_into().unwrap());
        Ok(self.value_offset + self.value_scale * raw as f32)
    }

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

    pub fn resolution(&self) -> Resolution { self.resolution }

    #[inline]
    pub fn to_msl(&self, cell: CellIndex, ellipsoidal_m: f32) -> Option<f32> {
        Some(ellipsoidal_m - self.undulation_at_cell(cell)?)
    }
}

// ---------------------------------------------------------------------------
// DEM reader — wraps a combined `.h3dem` file
// ---------------------------------------------------------------------------

/// Three-layer DEM reader backed by a single combined `.h3dem` file.
///
/// - **Group layer** (low resolution): max peak per group cell.
///   Use [`peak_at`] for fast LOS pre-scan — check only whether terrain
///   may block the line of sight before committing to fine lookups.
/// - **Detail layer** (high resolution): fine terrain for bumpy groups.
///   Use [`elevation_at`] for accurate LOS check.
pub struct DemReader {
    dem:        DemFile,
    group_res:  Resolution,
    detail_res: Resolution,
}

impl DemReader {
    /// Open a combined DEM file (e.g. `dem-r3-8.h3dem`).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let dem = DemFile::open(path.as_ref())?;
        let group_res = Resolution::try_from(dem.group_res)
            .map_err(|_| anyhow::anyhow!("corrupt DEM file: invalid group_res byte"))?;
        let detail_res = Resolution::try_from(dem.detail_res)
            .map_err(|_| anyhow::anyhow!("corrupt DEM file: invalid detail_res byte"))?;
        Ok(DemReader { dem, group_res, detail_res })
    }

    // -------------------------------------------------------------------------
    // Group layer (fast LOS pre-scan)
    // -------------------------------------------------------------------------

    /// Max-peak elevation for the group cell containing (lat °, lng °).
    ///
    /// Returns `None` for ocean.  O(1).  Use as first LOS gate.
    pub fn peak_at(&self, lat: f64, lng: f64) -> Result<Option<f32>> {
        let cell = LatLng::new(lat, lng)
            .context("invalid lat/lng")?
            .to_cell(self.group_res);
        Ok(self.dem.group_peak(cell))
    }

    /// Max-peak elevation for a group-resolution cell.
    pub fn peak_at_cell(&self, group_cell: CellIndex) -> Option<f32> {
        self.dem.group_peak(group_cell)
    }

    // -------------------------------------------------------------------------
    // Best available elevation
    // -------------------------------------------------------------------------

    /// Elevation at (lat °, lng °): detail layer if available, else group peak.
    ///
    /// Returns `None` for ocean / no-data.
    pub fn elevation_at(&self, lat: f64, lng: f64) -> Result<Option<f32>> {
        let detail_cell = LatLng::new(lat, lng)
            .context("invalid lat/lng")?
            .to_cell(self.detail_res);
        self.elevation_at_cell(detail_cell)
    }

    /// Elevation for a cell at `detail_res`.
    pub fn elevation_at_cell(&self, detail_cell: CellIndex) -> Result<Option<f32>> {
        let group_parent = detail_cell
            .parent(self.group_res)
            .ok_or_else(|| anyhow::anyhow!("detail_res ≤ group_res; check DemReader config"))?;

        if let Some(v) = self.dem.detail_elev(detail_cell, group_parent) {
            return Ok(Some(v));
        }
        Ok(self.dem.group_peak(group_parent))
    }

    /// Elevation for a cell at **any** H3 resolution.
    pub fn elevation_at_cell_any(&self, cell: CellIndex) -> Result<Option<f32>> {
        let qr = cell.resolution();
        if qr == self.detail_res {
            return self.elevation_at_cell(cell);
        }
        if qr > self.detail_res {
            let snapped = cell.parent(self.detail_res)
                .ok_or_else(|| anyhow::anyhow!("resolution ordering error"))?;
            return self.elevation_at_cell(snapped);
        }
        // qr < detail_res: snap to detail_res via cell centre
        let ll: LatLng = cell.into();
        self.elevation_at(ll.lat(), ll.lng())
    }

    // -------------------------------------------------------------------------
    // No-op pre-warming (mmap'd — OS handles paging)
    // -------------------------------------------------------------------------

    pub fn prefetch(&self, _cells: impl IntoIterator<Item = CellIndex>) -> Result<()> { Ok(()) }
    pub fn prefetch_bbox(
        &self, _lat_min: f64, _lat_max: f64, _lng_min: f64, _lng_max: f64,
    ) -> Result<()> { Ok(()) }

    // -------------------------------------------------------------------------
    // Accessors
    // -------------------------------------------------------------------------

    pub fn group_resolution(&self)  -> Resolution { self.group_res }
    pub fn detail_resolution(&self) -> Resolution { self.detail_res }
}

// ---------------------------------------------------------------------------
// ChunkedDemReader — lazy-loading reader for v2 `.h3dem` files
// ---------------------------------------------------------------------------

/// DEM reader backed by a v2 chunked file.
///
/// The group peaks layer is always available.  Detail elevations are available
/// only for chunks that have been explicitly loaded via [`load_region_km`] or
/// [`load_for_cells`].
///
/// Typical client workflow:
/// ```text
/// let r = ChunkedDemReader::open("dem.h3dem")?;
/// r.load_region_km(lat, lng, 150.0)?;   // load terrain within 150 km of site
/// // ... LOS queries ...
/// r.unload_all();                        // swap region when transceiver moves
/// r.load_region_km(new_lat, new_lng, 150.0)?;
/// ```
///
/// `ChunkedDemReader` is `Send + Sync`; share via `Arc`.
pub struct ChunkedDemReader {
    dem:        ChunkedDemFile,
    group_res:  Resolution,
    detail_res: Resolution,
}

impl ChunkedDemReader {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let dem = ChunkedDemFile::open(path.as_ref())?;
        let group_res = Resolution::try_from(dem.group_res)
            .map_err(|_| anyhow::anyhow!("corrupt DEM file: invalid group_res"))?;
        let detail_res = Resolution::try_from(dem.detail_res)
            .map_err(|_| anyhow::anyhow!("corrupt DEM file: invalid detail_res"))?;
        Ok(ChunkedDemReader { dem, group_res, detail_res })
    }

    // -------------------------------------------------------------------------
    // Region management
    // -------------------------------------------------------------------------

    /// Convert a radius in kilometres to a discrete H3 ring count at group resolution.
    ///
    /// Returned value `k` guarantees that `grid_disk(k)` covers all group cells
    /// whose centres lie within `radius_km` of `center`.  Uses the average edge
    /// length at group resolution as the conversion factor.
    pub fn radius_km_to_ring(&self, radius_km: f64) -> u32 {
        let edge_km = self.group_res.edge_length_km();
        (radius_km / edge_km).ceil() as u32
    }

    /// Load all detail chunks within `radius_km` of the given lat/lng position.
    ///
    /// This is the primary region-loading API.  Internally converts the radius to
    /// a discrete H3 ring count at group resolution.
    ///
    /// Returns the number of chunks newly loaded from disk.
    pub fn load_region_km(&self, lat: f64, lng: f64, radius_km: f64) -> Result<usize> {
        let center = LatLng::new(lat, lng).context("invalid lat/lng")?.to_cell(self.group_res);
        let k = self.radius_km_to_ring(radius_km);
        self.dem.load_for_cells(center.grid_disk_safe(k))
    }

    /// Low-level region loader — load all detail chunks within `k` H3 rings of
    /// `center_group_cell`.  Prefer [`load_region_km`] for user-facing code.
    pub fn load_region(&self, center_group_cell: CellIndex, k: u32) -> Result<usize> {
        anyhow::ensure!(
            center_group_cell.resolution() == self.group_res,
            "center_group_cell must be at group resolution ({:?})", self.group_res,
        );
        self.dem.load_for_cells(center_group_cell.grid_disk_safe(k))
    }

    /// Load detail chunks for an explicit set of group-resolution cells.
    pub fn load_for_cells(
        &self,
        cells: impl IntoIterator<Item = CellIndex>,
    ) -> Result<usize> {
        self.dem.load_for_cells(cells)
    }

    /// Unload the detail chunk for a single group cell.
    pub fn unload_chunk(&self, group_cell: CellIndex) -> bool {
        self.dem.unload_chunk(group_cell)
    }

    /// Unload all detail chunks, freeing their RAM.
    pub fn unload_all(&self) {
        self.dem.unload_all();
    }

    /// Number of detail chunks currently held in RAM.
    pub fn loaded_chunk_count(&self) -> usize {
        self.dem.loaded_chunk_count()
    }

    // -------------------------------------------------------------------------
    // Group layer (always available)
    // -------------------------------------------------------------------------

    /// Max-peak elevation for the group cell containing (lat °, lng °).
    ///
    /// Returns `None` for ocean.  O(1).  No chunk load required.
    pub fn peak_at(&self, lat: f64, lng: f64) -> Result<Option<f32>> {
        let cell = LatLng::new(lat, lng).context("invalid lat/lng")?.to_cell(self.group_res);
        Ok(self.dem.group_peak(cell))
    }

    pub fn peak_at_cell(&self, group_cell: CellIndex) -> Option<f32> {
        self.dem.group_peak(group_cell)
    }

    // -------------------------------------------------------------------------
    // Detail layer (requires chunk to be loaded first)
    // -------------------------------------------------------------------------

    /// Elevation at (lat °, lng °): detail layer if the chunk is loaded and has
    /// data, otherwise falls back to the group peak.
    pub fn elevation_at(&self, lat: f64, lng: f64) -> Result<Option<f32>> {
        let detail_cell = LatLng::new(lat, lng)
            .context("invalid lat/lng")?
            .to_cell(self.detail_res);
        self.elevation_at_cell(detail_cell)
    }

    pub fn elevation_at_cell(&self, detail_cell: CellIndex) -> Result<Option<f32>> {
        let group_parent = detail_cell
            .parent(self.group_res)
            .ok_or_else(|| anyhow::anyhow!("detail_res ≤ group_res"))?;
        if let Some(v) = self.dem.detail_elev(detail_cell, group_parent) {
            return Ok(Some(v));
        }
        Ok(self.dem.group_peak(group_parent))
    }

    // -------------------------------------------------------------------------
    // Accessors
    // -------------------------------------------------------------------------

    pub fn group_resolution(&self)      -> Resolution { self.group_res }
    pub fn detail_resolution(&self)     -> Resolution { self.detail_res }
    pub fn total_chunk_count(&self)     -> usize      { self.dem.total_chunk_count() }
    /// Uncompressed size of one detail chunk in bytes.
    pub fn chunk_raw_bytes(&self)       -> usize      { 8 + self.dem.slots_per_grp * 2 }
}
