## Geodetic Terrain & DEM Visibility System — Specification

Provides vertical-reference and terrain data for real-time LOS raycasting at
sub-7.6 m (25 ft) vertical accuracy, fitting within a 600 MB RAM ceiling.

---

### 1. Four-Parameter Configuration

| Parameter | CLI flag | Docker ARG | Default | Role |
|---|---|---|---|---|
| `GEOID_RES` | `--geoid-resolution` | `GEOID_RES` | 3 | H3 resolution for geoid sampling |
| `COARSE_RES` | `--coarse-resolution` | `COARSE_RES` | 6 | H3 resolution for the peak-culling layer |
| `FINE_RES` | `--fine-resolution` | `FINE_RES` | 9 | H3 resolution for the terrain-detail layer |
| `GROUP_RES` | `--group-resolution` | `GROUP_RES` | 3 | H3 resolution used to group fine DEM files |

Constraints: `GEOID_RES ≤ COARSE_RES < FINE_RES`, `GROUP_RES ≤ COARSE_RES`.

---

### 2. Tri-Layer Architecture

```
Layer 0 — Geoid (EGM96, res GEOID_RES)
  One global file.  O(1) lookup for vertical datum correction.
  H_msl = H_ellipsoid − H_geoid

Layer 1 — Coarse DEM (peak elevation, res COARSE_RES)
  One global file.  O(1) lookup for early-out LOS culling:
  if ray altitude > coarse_peak → ray clears entire coarse cell.

Layer 2 — Fine DEM (detail elevation, res FINE_RES)
  One file per GROUP_RES group cell, written only when the group
  contains at least one "bumpy" coarse cell (σ ≥ variance_threshold).
  Raw slot value = 0 means "no fine data — use layer 1."
  Provides sub-coarse terrain detail for complex terrain.
```

LOS traversal:
1. Test coarse cell peak — if ray clears, advance to next coarse cell.
2. Otherwise, descend to fine cell — read fine value (or coarse peak if slot = 0).

---

### 3. Variance Filter (Sparsity Pipeline)

For each coarse cell:
1. Sample elevation at every fine child within it.
2. Compute σ (standard deviation) of land (non-zero) elevations.
3. **If σ < threshold:** flat area — only the coarse file stores the peak.
4. **If σ ≥ threshold:** bumpy area — fine slots for this coarse cell are
   filled into the parent GROUP_RES group file.

A GROUP_RES group file is written only when at least one of its coarse children
is bumpy.  Fine slots for flat coarse cells within the same group remain 0.

---

### 4. Binary File Format (all files)

12-byte little-endian header + flat u16 slot array:

```
Offset  Size  Field          Notes
     0     4  f32 offset     metres; value = offset + scale × raw_u16
                              (raw = 0 is reserved as ocean / no-fine-data
                               sentinel for DEM files; geoid uses 0 normally)
     4     4  f32 scale      metres per u16 step
     8     1  u8  parent_res 0 for global files (geoid, coarse DEM)
     9     1  u8  child_res  resolution of stored cells
    10     2  u16 padding    zero
    12   …   u16[]           slot array (see below)
```

#### Slot counts and indices

| File | parent_res | child_res | Slot count | Index formula |
|---|---|---|---|---|
| Geoid | 0 | GEOID_RES | 122 × 7^G | `geoid_slot_index(cell, G)` |
| Coarse DEM | 0 | COARSE_RES | 122 × 7^C | `geoid_slot_index(cell, C)` |
| Fine DEM group | GROUP_RES | FINE_RES | 7^(F−GRP) | `child_slot_index(cell, GRP, F)` |

Pentagon cells (12 per level) have direction = 1 missing; those slots remain 0
and are never queried by a valid CellIndex.

---

### 5. File Naming

| File | Pattern | Example (defaults) |
|---|---|---|
| Geoid | `egm96-h3r{G}.h3g` | `egm96-h3r3.h3g` |
| Coarse DEM | `dem-coarse-h3r{C}.h3dem` | `dem-coarse-h3r6.h3dem` |
| Fine DEM group | `{group_token}.h3dem` | `83283475fffffff.h3dem` |

The coarse and fine DEM files live in the same output directory.  The coarse
file is distinguished by the `dem-coarse-h3r` prefix.

---

### 6. Approximate File Sizes (defaults: G=3, C=6, F=9, GRP=3)

| File | Slot count | Size |
|---|---|---|
| Geoid (res 3) | 122 × 343 = 41,846 | ~84 KB |
| Coarse DEM (res 6) | 122 × 117,649 = 14,353,178 | ~27 MB |
| Fine DEM group (res 9 in res-3 group) | 7^6 = 117,649 per file | ~229 KB/file |

Number of fine group files: depends on how many GROUP_RES cells contain
at least one bumpy COARSE_RES cell (controlled by `--variance-threshold`).
Mountainous terrain with a 50 m threshold produces roughly 3,000–6,000 files
(~700 MB–1.4 GB on disk).  Raise the threshold to reduce file count; only
the pages of accessed files are loaded into RAM.

---

### 7. Docker Stages

```
deps         → pre-build Rust dependencies
builder      → compile h3dem binary
geoid-data   → download egm96-5.pgm, run `h3dem geoid`, embed result
dem-data     → copy 15-*.tif via --build-context tiles=…, run `h3dem dem`,
               embed coarse file + fine group files
```

#### Docker ARGs

| ARG | Default | Used in stage |
|---|---|---|
| `GEOID_RES` | 3 | geoid-data |
| `COARSE_RES` | 6 | dem-data |
| `FINE_RES` | 9 | dem-data |
| `GROUP_RES` | 3 | dem-data |
| `VARIANCE_THRESHOLD` | 50.0 | dem-data |

---

### 8. Rust Reader API (summary)

```rust
// Geoid
let geoid = GeoidReader::open("egm96-h3r3.h3g")?;
let und: f32 = geoid.undulation_at(lat, lng)?;
let und: f32 = geoid.undulation_at_smooth(lat, lng)?;  // IDW

// DEM
let dem = DemReader::open(
    "dem-coarse-h3r6.h3dem",   // coarse file
    "./dem-dir",                // fine group directory
    Resolution::Nine,           // FINE_RES
    Resolution::Three,          // GROUP_RES
    64,                         // LRU cache entries
)?;
let elev: Option<f32> = dem.elevation_at(lat, lng)?;           // fine → coarse fallback
let coarse: Option<f32> = dem.coarse_elevation_at(lat, lng)?;  // coarse only
let smooth: Option<f32> = dem.elevation_at_smooth(lat, lng)?;  // IDW over coarse ring
let elev: Option<f32> = dem.elevation_at_cell_any(cell)?;      // any resolution
```

---

### 9. Constraints

* **RAM ceiling:** < 600 MB (mmap'd; only accessed pages are resident).
* **Vertical accuracy:** < 7.6 m error (EGM96 geoid at res 3 contributes < 5 m).
* **Lookup complexity:** O(1) for geoid and coarse DEM; O(1) for fine DEM (one mmap slot read).
* **Tooling:** `h3o` (indexing), `memmap2` (IO), `rayon` (parallel build).
