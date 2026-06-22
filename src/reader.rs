//! Memory-mapped readers for `.h3dem` and `.h3g` files produced by this crate.
//!
//! # File format recap (24-byte little-endian header + u16 values)
//!
//! ```text
//!  [0..4]   f32  value_offset   – add to (scale × raw) to get metres
//!  [4..8]   f32  value_scale    – metres per u16 step
//!  [8..16]  u64  parent_h3_id  – group cell id; 0 for geoid file
//!  [16]     u8   child_res     – H3 resolution of stored cells
//!  [17..20] u8×3 padding
//!  [20..24] u32  value_count   – number of u16 values
//!  [24..]   u16× values        – quantised elevations / undulations
//! ```
//!
//! Reconstruction: `metres = offset + scale * raw_u16`
//!
//! # Lookup strategy
//!
//! Both readers build an in-memory `HashMap<u64, u32>` (H3 cell id → array
//! index) once when a file is first opened.  After that, every lookup is:
//!
//! 1. Resolve lat/lng → `CellIndex` (H3 library, ~10 ns)
//! 2. Hash lookup in the index map (O(1))
//! 3. Read 2 bytes from the mmap (usually L1/L2 cache if recently accessed)
//!
//! `DemReader` adds an LRU cache of open group files so that the index maps
//! for recently used groups stay warm without keeping *all* files mapped.

use std::collections::HashMap;
use std::fs::File;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use h3o::{CellIndex, LatLng, Resolution};
use lru::LruCache;
use memmap2::Mmap;

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

const HEADER_BYTES: usize = 24;

struct Header {
    value_offset: f32,
    value_scale: f32,
    child_res: Resolution,
    value_count: u32,
}

fn parse_header(data: &[u8]) -> Header {
    let value_offset = f32::from_le_bytes(data[0..4].try_into().unwrap());
    let value_scale = f32::from_le_bytes(data[4..8].try_into().unwrap());
    let child_res_u8 = data[16];
    let value_count = u32::from_le_bytes(data[20..24].try_into().unwrap());
    let child_res =
        Resolution::try_from(child_res_u8).expect("corrupt file: invalid resolution byte");
    Header { value_offset, value_scale, child_res, value_count }
}

/// Read a single quantised value at `index` and convert to metres.
///
/// This is the innermost hot path — inlined so the compiler can fold the
/// constant HEADER_BYTES offset and keep offset/scale in registers across
/// repeated calls to the same mmap.
#[inline(always)]
fn decode(mmap: &Mmap, offset: f32, scale: f32, index: usize) -> f32 {
    let byte_off = HEADER_BYTES + index * 2;
    let raw = u16::from_le_bytes([mmap[byte_off], mmap[byte_off + 1]]);
    offset + scale * raw as f32
}

fn open_mmap(path: &Path) -> Result<Mmap> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    // SAFETY: the mapped file is read-only and not truncated while held.
    let mmap =
        unsafe { Mmap::map(&file) }.with_context(|| format!("mmap {}", path.display()))?;
    // Individual cell lookups are random; hint the OS so it won't waste
    // read-ahead I/O on sequential prefetch.
    #[cfg(unix)]
    let _ = mmap.advise(memmap2::Advice::Random);
    Ok(mmap)
}

// ---------------------------------------------------------------------------
// DEM reader
// ---------------------------------------------------------------------------

/// Per-group-file state: a memory-mapped file and a pre-built cell index.
struct GroupData {
    mmap: Mmap,
    value_offset: f32,
    value_scale: f32,
    /// H3 cell id (u64) → position in the values array.
    index: HashMap<u64, u32>,
}

impl GroupData {
    fn open(path: &Path, parent: CellIndex, child_res: Resolution) -> Result<Self> {
        let mmap = open_mmap(path)?;
        let hdr = parse_header(&mmap);

        // Build the index by iterating children in the same order as the writer:
        //   parent.children(child_res).enumerate()
        // This is a one-time O(count) cost; subsequent lookups are O(1).
        let mut index = HashMap::with_capacity(hdr.value_count as usize);
        for (i, cell) in parent.children(child_res).enumerate() {
            index.insert(u64::from(cell), i as u32);
        }

        Ok(GroupData { mmap, value_offset: hdr.value_offset, value_scale: hdr.value_scale, index })
    }

    #[inline]
    fn get(&self, cell: CellIndex) -> Option<f32> {
        let &idx = self.index.get(&u64::from(cell))?;
        Some(decode(&self.mmap, self.value_offset, self.value_scale, idx as usize))
    }
}

/// Memory-mapped reader for a directory of `.h3dem` group files.
///
/// An LRU cache keeps the most-recently-used group files mapped and indexed
/// so lookups within the same geographic area stay in L2/L3 cache.  The
/// reader is `Send + Sync`; wrap in an `Arc` to share across threads.
///
/// # Cache sizing
///
/// Each group file is very small (≈4–5 KB at the default resolutions), but
/// the in-memory index adds ~20 KB of `HashMap` overhead per group.  A cache
/// of 64 groups uses roughly 1.5 MB — increase if queries span many distinct
/// geographic regions simultaneously.
pub struct DemReader {
    dem_dir: PathBuf,
    group_res: Resolution,
    child_res: Resolution,
    cache: Mutex<LruCache<u64, Arc<GroupData>>>,
}

impl DemReader {
    /// Create a reader.
    ///
    /// * `dem_dir` – directory containing the `.h3dem` files.
    /// * `group_res` – the `--group-resolution` used when the files were generated.
    /// * `child_res` – the `--resolution` used when the files were generated.
    /// * `cache_files` – max group files kept open simultaneously. 64 is a
    ///   good default; raise for workloads spanning many distinct groups.
    pub fn new(
        dem_dir: impl AsRef<Path>,
        group_res: Resolution,
        child_res: Resolution,
        cache_files: usize,
    ) -> Self {
        DemReader {
            dem_dir: dem_dir.as_ref().to_owned(),
            group_res,
            child_res,
            cache: Mutex::new(LruCache::new(
                NonZeroUsize::new(cache_files.max(1)).unwrap(),
            )),
        }
    }

    /// Elevation in metres (ellipsoidal) for an H3 cell at `child_res`.
    ///
    /// Returns `None` for ocean / no-data cells — either the group file does
    /// not exist (the group was entirely ocean) or the cell was unmapped.
    pub fn elevation_at_cell(&self, cell: CellIndex) -> Result<Option<f32>> {
        let parent = cell
            .parent(self.group_res)
            .ok_or_else(|| anyhow::anyhow!("cell resolution is coarser than group resolution"))?;
        Ok(self.group_for(parent)?.and_then(|g| g.get(cell)))
    }

    /// Elevation in metres (ellipsoidal) for the H3 cell at `child_res`
    /// that covers the given (lat, lng) in degrees.
    pub fn elevation_at(&self, lat: f64, lng: f64) -> Result<Option<f32>> {
        let ll = LatLng::new(lat, lng).context("invalid lat/lng")?;
        let cell = ll.to_cell(self.child_res);
        self.elevation_at_cell(cell)
    }

    /// Warm the cache for a geographic area before a burst of lookups.
    ///
    /// Pass an iterator of cells at *any* resolution ≥ `group_res`; their
    /// enclosing group files are opened and indexed eagerly.  Duplicate
    /// parents are deduplicated automatically via the LRU.
    pub fn prefetch(&self, cells: impl IntoIterator<Item = CellIndex>) -> Result<()> {
        for cell in cells {
            let parent = if cell.resolution() == self.group_res {
                cell
            } else {
                cell.parent(self.group_res).ok_or_else(|| {
                    anyhow::anyhow!("cell resolution is coarser than group resolution")
                })?
            };
            self.group_for(parent)?;
        }
        Ok(())
    }

    /// Warm the cache for all groups that cover the bounding box
    /// `[lat_min, lat_max] × [lng_min, lng_max]`.
    pub fn prefetch_bbox(
        &self,
        lat_min: f64,
        lat_max: f64,
        lng_min: f64,
        lng_max: f64,
    ) -> Result<()> {
        // Sample the corners and interior at group resolution to find all
        // touching groups.  A coarse grid at group_res is sufficient.
        let corners = [
            (lat_min, lng_min),
            (lat_min, lng_max),
            (lat_max, lng_min),
            (lat_max, lng_max),
            ((lat_min + lat_max) / 2.0, (lng_min + lng_max) / 2.0),
        ];
        let cells: Vec<CellIndex> = corners
            .into_iter()
            .filter_map(|(lat, lng)| {
                LatLng::new(lat, lng)
                    .ok()
                    .map(|ll| ll.to_cell(self.group_res))
            })
            .collect();
        self.prefetch(cells)
    }

    /// The group resolution this reader was opened with.
    pub fn group_resolution(&self) -> Resolution {
        self.group_res
    }

    /// The child (sample) resolution this reader was opened with.
    pub fn child_resolution(&self) -> Resolution {
        self.child_res
    }

    // Fetch (and cache) the GroupData for `parent`, returning None if the
    // group file does not exist (ocean-only group).
    fn group_for(&self, parent: CellIndex) -> Result<Option<Arc<GroupData>>> {
        let id = u64::from(parent);

        // Fast path: already cached.
        {
            let mut cache = self.cache.lock().unwrap();
            if let Some(data) = cache.get(&id) {
                return Ok(Some(Arc::clone(data)));
            }
        }

        // Slow path: open the file.  The lock is released while doing I/O so
        // other threads can serve cache hits concurrently.  Two threads racing
        // on the same parent will both open the file; the second put() simply
        // overwrites the first with an equivalent Arc — benign.
        let path = self.dem_dir.join(format!("{parent}.h3dem"));
        if !path.exists() {
            return Ok(None);
        }

        let data = Arc::new(GroupData::open(&path, parent, self.child_res)?);
        self.cache.lock().unwrap().put(id, Arc::clone(&data));
        Ok(Some(data))
    }
}

// ---------------------------------------------------------------------------
// Geoid reader
// ---------------------------------------------------------------------------

/// Memory-mapped reader for a single `.h3g` geoid-undulation file.
///
/// The cell index (~1–2 MB for resolution 4) is built once at open time and
/// held in memory.  All subsequent lookups are lock-free — the reader can be
/// shared across threads via `Arc<GeoidReader>` without contention.
pub struct GeoidReader {
    mmap: Mmap,
    value_offset: f32,
    value_scale: f32,
    resolution: Resolution,
    /// H3 cell id (u64) → position in the values array.
    index: HashMap<u64, u32>,
}

impl GeoidReader {
    /// Open the geoid file at `path` (e.g. `egm96-h3r4.h3g`).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let mmap = open_mmap(path)?;
        let hdr = parse_header(&mmap);

        // Reproduce the writer's iteration order exactly:
        //   CellIndex::base_cells().flat_map(|base| base.children(resolution))
        let mut index = HashMap::with_capacity(hdr.value_count as usize);
        for (i, cell) in CellIndex::base_cells()
            .flat_map(|base| base.children(hdr.child_res))
            .enumerate()
        {
            index.insert(u64::from(cell), i as u32);
        }

        Ok(GeoidReader {
            mmap,
            value_offset: hdr.value_offset,
            value_scale: hdr.value_scale,
            resolution: hdr.child_res,
            index,
        })
    }

    /// Geoid undulation in metres for an H3 cell at the geoid's resolution.
    ///
    /// Returns `None` only if `cell` is at the wrong resolution.
    #[inline]
    pub fn undulation_at_cell(&self, cell: CellIndex) -> Option<f32> {
        let &idx = self.index.get(&u64::from(cell))?;
        Some(decode(&self.mmap, self.value_offset, self.value_scale, idx as usize))
    }

    /// Geoid undulation in metres for the H3 cell covering (lat, lng) in degrees.
    ///
    /// The point is snapped to the nearest cell centre at the geoid's
    /// resolution — no interpolation.
    pub fn undulation_at(&self, lat: f64, lng: f64) -> Result<Option<f32>> {
        let ll = LatLng::new(lat, lng).context("invalid lat/lng")?;
        let cell = ll.to_cell(self.resolution);
        Ok(self.undulation_at_cell(cell))
    }

    /// The H3 resolution of the cells stored in this geoid file.
    pub fn resolution(&self) -> Resolution {
        self.resolution
    }

    /// Convert an ellipsoidal elevation to mean-sea-level (orthometric) height
    /// for a given cell.
    ///
    /// `ellipsoidal_m = msl_m + undulation`, so `msl_m = ellipsoidal_m - undulation`.
    #[inline]
    pub fn to_msl(&self, cell: CellIndex, ellipsoidal_m: f32) -> Option<f32> {
        Some(ellipsoidal_m - self.undulation_at_cell(cell)?)
    }
}
