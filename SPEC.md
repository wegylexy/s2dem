## Geodetic Terrain & DEM Visibility System — Specification

Provides vertical-reference and terrain data for real-time LOS raycasting at
sub-7.6 m (25 ft) vertical accuracy, fitting within a 600 MB RAM ceiling.

---

### 1. Configuration Parameters

| Parameter | CLI flag | Docker ARG | Default | Role |
|---|---|---|---|---|
| `GEOID_RES` | `--geoid-resolution` | `GEOID_RES` | 5 | H3 resolution for geoid sampling |
| `RESOLUTION` | `--resolution` | `RESOLUTION` | 8 | H3 resolution for the detail terrain layer |
| `GROUP_RES` | `--group-resolution` | `GROUP_RES` | 3 | H3 resolution for the group (LOS pre-scan) layer |
| `VARIANCE_RESOLUTION` | `--variance-resolution` | `VARIANCE_RESOLUTION` | 0 (= resolution − 2) | H3 resolution at which σ is evaluated |
| `VARIANCE_THRESHOLD` | `--variance-threshold` | `VARIANCE_THRESHOLD` | 0 (all land) | σ threshold to store detail for a group |

Constraints: `GROUP_RES < VARIANCE_RESOLUTION < RESOLUTION`.

---

### 2. Three-Layer Architecture

```
Layer 0 — Geoid (EGM96, res GEOID_RES)
  Separate file: egm96-r{GEOID_RES}.h3g.  O(1) lookup.
  Converts GPS ellipsoidal height to mean sea level (MSL):
    H_msl = H_ellipsoid − geoid_undulation

Layer 1 — Group layer (max peak, res GROUP_RES)
  Embedded in the combined DEM file.  O(1) lookup.
  Stores the maximum land elevation (MSL) within each GROUP_RES cell.
  Used as fast LOS pre-scan gate:
    if ray altitude > group_peak → ray clears the entire group.

Layer 2 — Detail layer (fine terrain, res RESOLUTION)
  Embedded in the combined DEM file.  O(1) lookup.
  Stored only for groups whose elevation σ exceeds VARIANCE_THRESHOLD.
  Used for accurate LOS check when the group layer is insufficient.
  Falls back to group_peak when detail is absent (flat/ocean groups).
```

Layers 1 and 2 share a single `.h3dem` file — one file per configuration.
The group layer is the LOS pre-scan index: a zero slot means ocean.

LOS traversal:
1. Test group_peak at GROUP_RES — if ray clears, skip group entirely.
2. Otherwise, read detail elevation for each RESOLUTION cell along the ray.
   Falls back to group_peak for flat-area cells with no stored detail.

---

### 3. Variance Filter (Detail Sparsity)

For each group cell:
1. For each variance cell (at VARIANCE_RESOLUTION) within the group:
   a. Sample elevation at every detail child within it.
   b. Compute σ (standard deviation) of land (non-zero) elevations.
   c. **If σ ≥ threshold:** store all land detail cells within this variance cell.
2. If any variance cell was bumpy, write a detail block for the group.

VARIANCE_RESOLUTION determines σ window size:
- Default auto (= RESOLUTION − 2): 7^2 = 49 detail cells per σ window ≈ 3 km² at res 8.
- Lower → coarser σ windows, larger blocks stored or skipped as a unit.
- Higher → finer σ windows, more selective detail storage.

Detail slots for flat variance cells within a bumpy group remain 0.

---

### 4. Combined DEM File Format (`dem-r{G}-{D}.h3dem`)

All fields little-endian.

```
Header (16 bytes):
  [0..4]   u32  magic = 0x4D443348  ("H3DM")
  [4]      u8   version = 1
  [5]      u8   group_res
  [6]      u8   detail_res
  [7]      u8   padding
  [8..12]  u32  index_slots   = 122 × 7^group_res
  [12..16] u32  detail_count  — number of groups with detail blocks

Group section (immediately after header):
  [0..4]   f32  group_value_offset  — shared encoding for all group peaks
  [4..8]   f32  group_value_scale
  [8..]    u16  × index_slots       — max peak per group cell (0 = ocean)

Detail index (immediately after group section):
  u64  × index_slots
  — byte offset from file start to the detail block for this group
  — 0 = no detail (flat group or ocean)

Detail blocks (remaining data, sorted by slot index):
  [0..4]  f32  detail_value_offset  — per-group encoding
  [4..8]  f32  detail_value_scale
  [8..]   u16  × 7^(detail_res − group_res)
  — 0 = ocean / flat sentinel within the group
```

#### DEM sentinel encoding

`raw = 0` is reserved for ocean / flat areas.  Land is encoded:

```
raw    = 1 + round((elevation − min_land) / scale)
offset = min_land − scale    →  raw=1 decodes to min_land exactly
```

#### Slot index formulas

| Layer | Index formula | Slot count |
|---|---|---|
| Geoid | `geoid_slot_index(cell, res)` | 122 × 7^res |
| Group layer | `geoid_slot_index(group_cell, group_res)` | 122 × 7^group_res |
| Detail layer | `child_slot_index(detail_cell, group_res, detail_res)` | 7^(detail_res − group_res) |

Pentagon cells (12 per level) have direction = 1 missing; those slots remain 0
and are never queried by a valid CellIndex.

---

### 5. File Naming

| File | Pattern | Example (defaults) |
|---|---|---|
| Geoid | `egm96-r{G}.h3g` | `egm96-r5.h3g` |
| Combined DEM | `dem-r{GRP}-{D}.h3dem` | `dem-r3-8.h3dem` |
| Variance metadata | `dem-meta.tsv` | `dem-meta.tsv` |

---

### 6. File Sizes (defaults: GEOID_RES=5, GROUP_RES=3, RESOLUTION=8, VARIANCE_THRESHOLD=0)

| File | Notes | Size |
|---|---|---|
| Geoid (res 5) | 122 × 7^5 = 2,016,842 valid slots × 2 B + 12 B header | ~4 MB |
| DEM fixed overhead | 16 B header + 83,692 B group array + 334,768 B detail index | ~409 KB |
| DEM detail data (default, σ ≥ 0) | 14,746 land groups × 33,622 B | ~473 MB |
| DEM detail data (σ ≥ 100 m) | ~7,135 groups (half of land) | ~229 MB |
| DEM detail data (σ ≥ 500 m) | ~656 groups (high-relief only) | ~21 MB |

**Default is threshold=0** — every non-ocean cell gets its actual elevation.
The σ filter only makes sense when targeting a specific size budget:

```sh
h3dem dem ./tiles ./dist                              # ~473 MB, all land
h3dem dem ./tiles ./dist --variance-threshold 100    # ~229 MB
h3dem dem ./tiles ./dist --variance-threshold 500    # ~21 MB
# Or trim after the fact without regenerating:
h3dem trim ./dist --max-size 100M
h3dem trim ./dist --min-variance 100.0
```

For excluded groups (σ < threshold) the detail layer falls back to group_peak,
which overestimates by at most σ metres.  At σ = 5 m the error cap is 5 m but
the size saving is only ~5% — not worth it.

All pages are mmap'd; only accessed groups are resident in RAM at any time.

---

### 7. Docker Stages

```
deps         → pre-build Rust dependencies
builder      → compile h3dem binary
geoid-data   → download egm96-5.pgm, run `h3dem geoid`, embed result
dem-data     → copy 15-*.tif via --build-context tiles=…, run `h3dem dem`,
               embed combined DEM file
```

#### Docker ARGs

| ARG | Default | Used in stage |
|---|---|---|
| `GEOID_RES` | 5 | geoid-data |
| `RESOLUTION` | 8 | dem-data |
| `GROUP_RES` | 3 | dem-data |
| `VARIANCE_RESOLUTION` | 0 | dem-data |
| `VARIANCE_THRESHOLD` | 5.0 | dem-data |

---

### 8. Rust Reader API (summary)

```rust
// Geoid
let geoid = GeoidReader::open("egm96-r5.h3g")?;
let und: f32 = geoid.undulation_at(lat, lng)?;
let und: f32 = geoid.undulation_at_smooth(lat, lng)?;  // IDW k=1

// DEM
let dem = DemReader::open("dem-r3-8.h3dem")?;

let peak: Option<f32> = dem.peak_at(lat, lng)?;              // group layer (LOS gate)
let elev: Option<f32> = dem.elevation_at(lat, lng)?;         // detail → group fallback
let cell_elev: Option<f32> = dem.elevation_at_cell(cell)?;   // exact cell lookup
let any_elev: Option<f32> = dem.elevation_at_cell_any(cell)?;// any resolution
```

---

### 9. Constraints

* **RAM ceiling:** < 600 MB (mmap'd; only accessed pages are resident).
* **Vertical accuracy:** < 7.6 m error (EGM96 geoid at res 5 contributes < 1 m).
* **Lookup complexity:** O(1) for geoid, group layer, and detail layer.
* **Tooling:** `h3o` (indexing), `memmap2` (IO), `rayon` (parallel build).
