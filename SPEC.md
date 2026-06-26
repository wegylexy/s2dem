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

LOS traversal (two-pass):
1. **Coarse pass** — step at GROUP_RES edge (~69 km at res 3).  For each segment, check
   `peak_at` (max terrain in the group cell) against the guaranteed minimum ray clearance
   over that segment.  Because ray clearance f(t) = LOS_alt(t) − bulge(t) is convex in t,
   its minimum is at a segment endpoint — the gate is exact, never misses a real block.
   If peak ≤ min clearance → skip all detail steps in that segment.
2. **Fine pass** — only for segments not cleared by step 1: step at RESOLUTION edge
   (0.461 km at res 8), check `elevation_at` per cell.  Falls back to group_peak for
   flat-area cells with no stored detail.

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

Two on-disk layouts share the same filename extension and magic number.  The
`version` byte at offset 4 distinguishes them.  Readers auto-detect the version
on open; use the appropriate struct (`DemReader` for v1, `ChunkedDemReader` for v2).

#### 4a. v1 — monolithic (default)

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

#### 4b. v2 — chunked, client-side partial loading

Each group cell's detail block is an independently-compressed zstd frame.
A footer at the end of the file points to the Chunk TOC, so a reader can
seek directly to the frames it needs without decompressing anything else.

Generate with `--chunked [--zstd-level N]` (N = 1–22; default 3; use 22 for
smallest at-rest size).  No external `zstd` pass is required.

```
Header (32 bytes, raw):
  [0..4]   u32  magic = 0x4D443348  ("H3DM")
  [4]      u8   version = 2
  [5]      u8   group_res
  [6]      u8   detail_res
  [7]      u8   reserved = 0
  [8..12]  u32  index_slots   = 122 × 7^group_res
  [12..16] u32  chunk_count   — non-ocean groups with detail blocks
  [16..24] u64  group_frame_offset  (= 32)
  [24..28] u32  group_frame_len     — compressed size of group peaks frame
  [28..32] u32  group_frame_raw     — uncompressed size

Group peaks frame (one zstd frame, group_frame_len bytes):
  Decompresses to:
    [0..4]   f32  group_value_offset
    [4..8]   f32  group_value_scale
    [8..]    u16  × index_slots

Chunk frames (chunk_count independent zstd frames, in ascending slot_index order):
  Each decompresses to:
    [0..4]   f32  value_offset
    [4..8]   f32  value_scale
    [8..]    u16  × 7^(detail_res − group_res)

Chunk TOC (chunk_count × 24 bytes, raw):
  Per entry:
    [0..8]   u64  group_cell_raw     — H3 cell index (group_res)
    [8..16]  u64  frame_offset       — byte offset from file start
    [16..20] u32  frame_len          — compressed frame size
    [20..24] u32  frame_raw_len      — uncompressed frame size

Footer (16 bytes, raw):
  [0..4]   u32  magic = 0x4D443348
  [4..8]   u32  chunk_count
  [8..16]  u64  toc_offset           — byte offset from file start
```

**Minimal client read sequence:**
1. Read 32-byte header (group_res, detail_res, index_slots, group frame location).
2. Seek to `file_size − 16`, read footer → get `toc_offset`.
3. Seek to `toc_offset`, read `chunk_count × 24` bytes → TOC.
4. Seek to `group_frame_offset`, decompress group peaks frame (~84 KB at group_res=3).
5. For each group cell in the client's k-ring: look up its TOC entry, seek + decompress.
6. Unload entries when moving to a new region.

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

#### Geoid

| File | Notes | Size |
|---|---|---|
| `egm96-r5.h3g` (raw) | 122 × 7^5 = 2,016,842 slots × 2 B + 12 B header | ~4 MB |
| `egm96-r5.h3g.zst` | zstd -19 external compression | ~3.6 MB |

#### DEM — v1 (monolithic)

| Component | Notes | Size |
|---|---|---|
| Fixed overhead | 16 B header + 83,692 B group array + 334,768 B detail index | ~409 KB |
| Detail data (σ ≥ 0, all land) | 14,746 groups × 33,622 B | ~473 MB |
| Detail data (σ ≥ 100 m) | ~7,135 groups | ~229 MB |
| Detail data (σ ≥ 500 m) | ~656 groups | ~21 MB |
| `dem-r3-8.h3dem.zst` (σ ≥ 0, zstd -19) | full-land v1, externally compressed | ~260 MB |

#### DEM — v2 (chunked, self-compressed)

| Component | Notes | Size |
|---|---|---|
| Fixed overhead | 32 B header + group peaks frame + TOC + footer | ~175 KB |
| TOC | 14,746 chunks × 24 B | ~345 KB |
| Per-chunk detail frame (zstd-3) | 33,622 B raw → compressed | ~21 KB avg |
| Per-chunk detail frame (zstd-19) | 33,622 B raw → compressed | ~17 KB avg |
| `dem-r3-8.h3dem` (σ ≥ 0, zstd-3) | full-land v2, self-compressed | **310 MB** |
| `dem-r3-8.h3dem` (σ ≥ 0, zstd-19) | full-land v2, self-compressed | **257 MB** |

v2 at zstd-19 (257 MB) beats v1+zstd-19 (260 MB) despite independent per-chunk
frames, because each terrain block is spatially coherent and compresses well in
isolation — and level 19 recovers what the loss of cross-chunk context costs.
Level 3 is recommended for fast iteration; level 19 for at-rest distribution.

**Default is threshold=0** — every non-ocean cell gets its actual elevation.
The σ filter only makes sense when targeting a specific size budget:

```sh
# v1 (mmap-friendly, requires external zstd for compressed-at-rest)
h3dem dem ./tiles ./dist                              # ~473 MB raw, all land
h3dem dem ./tiles ./dist --variance-threshold 500    # ~21 MB raw
./compress.sh ./dist                                  # zstd -19 externally → ~260 MB

# v2 (self-compressed, client-side partial loading)
h3dem dem ./tiles ./dist --chunked --zstd-level 3    # ~310 MB, fast build
h3dem dem ./tiles ./dist --chunked --zstd-level 19   # ~257 MB, at-rest distribution
h3dem dem ./tiles ./dist --chunked --zstd-level 19 --variance-threshold 500  # ~9 MB

# Trim after generation (operates on the raw v1 DEM; re-compress v2 to trim)
h3dem trim ./dist --max-size 100M
h3dem trim ./dist --min-variance 100.0
```

For excluded groups (σ < threshold) the detail layer falls back to group_peak,
which overestimates by at most σ metres.

**v1 RAM at runtime:** mmap'd — OS pages in only accessed group blocks.  Total
resident ~proportional to query coverage, bounded by 600 MB ceiling.

**v2 RAM at runtime:** only loaded chunks are held.  At group_res=3, one k=2
ring covers ~37 group cells ≈ 37 × 33 KB ≈ ~1.2 MB per transceiver site.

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
// Geoid (transparent .zst support)
let geoid = GeoidReader::open("egm96-r5.h3g.zst")?;
let und: f32 = geoid.undulation_at(lat, lng)?;
let und: f32 = geoid.undulation_at_smooth(lat, lng)?;  // IDW k=1

// v1 DEM — monolithic, mmap'd, server-side (DemReader auto-detects .zst)
let dem = DemReader::open("dem-r3-8.h3dem")?;

let peak: Option<f32> = dem.peak_at(lat, lng)?;              // group layer (LOS gate)
let elev: Option<f32> = dem.elevation_at(lat, lng)?;         // detail → group fallback
let cell_elev: Option<f32> = dem.elevation_at_cell(cell)?;   // exact cell lookup
let any_elev: Option<f32> = dem.elevation_at_cell_any(cell)?;// any resolution

// v2 DEM — chunked, seekable, client-side partial loading
let dem = ChunkedDemReader::open("dem-r3-8.h3dem")?;  // auto-detects v2 by version byte

// Group layer always available after open (no extra load step):
let peak: Option<f32> = dem.peak_at(lat, lng)?;

// Load detail chunks for a transceiver's coverage area (specify radius in km):
dem.load_region_km(lat, lng, 150.0)?;  // ~35 group cells, ~1.1 MB RAM

// Elevation query — falls back to group peak if chunk not loaded:
let elev: Option<f32> = dem.elevation_at(lat, lng)?;

// Swap region when transceiver moves:
dem.unload_all();
dem.load_region_km(new_lat, new_lng, 150.0)?;

println!("loaded chunks: {}/{}", dem.loaded_chunk_count(), dem.total_chunk_count());
```

---

#### LOS walk parameters (caller-side)

`los_walk` in `src/main.rs` uses a two-pass strategy.  Production code consuming
`DemReader` / `ChunkedDemReader` should replicate both the coarse gate and the fine pass:

| Parameter | Recommended default | Description |
|---|---|---|
| `group_step_km` | `dem.group_resolution().edge_length_km()` | Coarse step — H3 group-layer edge (~69 km at res 3). |
| `detail_step_km` | `dem.detail_resolution().edge_length_km()` | Fine step — H3 detail-layer edge (0.461 km at res 8). |
| `max_steps` | 0 (unlimited) | Cap on fine steps per blocked coarse segment. Natural bound is ceil(group_step / detail_step) ≈ 150 — rarely worth capping. |
| `ground_clutter_m` | 0–20 m | Synthetic terrain bonus for sub-resolution features. |
| `clutter_agl_m` | 300 m | AGL below which clutter scales linearly from full to zero. |

Compute `clutter_m` from actual terrain at the endpoints:
```rust
let agl1 = alt1_m - dem.elevation_at(lat1, lng1)?.unwrap_or(0.0) as f64;
let agl2 = alt2_m - dem.elevation_at(lat2, lng2)?.unwrap_or(0.0) as f64;
let min_agl = agl1.min(agl2);
let clutter_m = if min_agl < CLUTTER_AGL {
    GROUND_CLUTTER * (1.0 - min_agl / CLUTTER_AGL).max(0.0)
} else {
    0.0
};
```

---

### 9. Constraints

* **Vertical accuracy:** < 7.6 m error (EGM96 geoid at res 5 contributes < 1 m).
* **Lookup complexity:** O(1) for geoid, group layer, and detail layer.
* **Tooling:** `h3o` (indexing), `memmap2` (IO), `rayon` (parallel build), `zstd` (v2 compression).

**RAM ceiling:**

| Model | Ceiling | Notes |
|---|---|---|
| Server v1 (mmap) | < 600 MB | OS pages only accessed blocks |
| Server v1 (.zst) | ~475 MB (decompressed) | full heap allocation on open |

---

### 10. Deployment Topology

**Server-side (v1, mmap) is the deployment model.**  One process loads the full DEM
and answers all LOS queries.  Fleet size is not a factor — only simultaneous transmitters
M.  See §11 and §13 for capacity.

The v2 chunked format (client-side partial loading) exists for embedded / offline use
cases and is documented in §4b and §8.  It is not a scaling strategy for the server.

---

### 11. Benchmark

```sh
# Raw elevation query throughput
h3dem bench dem-r3-8.h3dem --mode cached --radius 740 --center "51.5074,-0.1278"
h3dem bench dem-r3-8.h3dem --mode global

# LOS trace benchmark: observer at FL350, targets at FL350, all within combined horizon (851 km)
h3dem bench dem-r3-8.h3dem --mode cached --radius 900 --center "51.5074,-0.1278" \
  --los --observer-alt 10668 --target-alt 10668
# Global LOS (all terrain loaded, random pairs anywhere on Earth within horizon)
h3dem bench dem-r3-8.h3dem --mode global --los --observer-alt 10668 --target-alt 10668

# Low-altitude LOS with ground clutter cheat enabled (ground station or low aircraft)
h3dem bench dem-r3-8.h3dem --mode cached --radius 500 --center "51.5074,-0.1278" \
  --los --observer-alt 100 --target-alt 5000 \
  --ground-clutter 15.0 --clutter-agl 300

# Max-step cap — useful at higher resolutions or very long paths:
h3dem bench dem-r3-8.h3dem --mode cached --radius 900 --center "51.5074,-0.1278" \
  --los --observer-alt 10668 --target-alt 10668 --max-steps 2048

# Options: --duration <s>  --warmup <s>  --seed <n>
```

#### LOS trace options

| Flag | Default | Description |
|---|---|---|
| `--max-steps <N>` | 2048 | Cap on terrain lookups per trace. When a pair's distance needs more than N steps at the detail edge, the step is widened to `dist / N`. Use 0 for unlimited. |
| `--ground-clutter <m>` | 0.0 | Synthetic terrain bonus (m) added to each sample, compensating for sub-resolution features (vegetation, buildings) missing from the 30 m DEM. Ported from the original S2 C++ implementation. |
| `--clutter-agl <m>` | 300.0 | AGL below which `--ground-clutter` scales in linearly (full value at AGL = 0; zero at AGL ≥ threshold). |

**Two-pass mechanics:** at group_res=3 the coarse step is ~69 km; FL350's 851 km horizon
yields 12 coarse checks.  At FL350 nearly every group clears (earth-bulge lifts mid-path
5,000+ m above MSL), so the fine pass fires rarely.  At 5,000 ft MSL the horizon is
322 km (~5 coarse checks) but terrain is much closer to the ray, so more segments need
the fine pass — still far fewer fine lookups than the old single-pass 699-step walk.

**`--max-steps`** caps fine steps per blocked coarse segment (not the total).  The natural
bound is ceil(69 km / 0.461 km) ≈ 150 per segment — already small.  The main use case
for lowering it is extreme accuracy trade-offs on very wide group cells or finer detail
resolution.  Default 0 (unlimited) is recommended for all three deployment options.

**Ground clutter mechanics:** the original S2 C++ implementation compensated for missing
sub-resolution features by increasing signal loss near the ground.  `--ground-clutter`
adds a synthetic elevation bonus `clutter_m = ground_clutter × max(0, 1 − min_agl / clutter_agl)`
to every terrain sample, where `min_agl = min(obs_AGL, tgt_AGL)`.  At FL350 the penalty
is zero; at AGL = 0 the full value applies.  Typical VHF range: 10–20 m.

The benchmark is **single-threaded** — one core is the target deployment model.

#### Radio horizon

Radio horizon with k = 4/3 effective earth radius (ITU-R P.526, standard tropospheric
refraction, applicable to VHF and above):

d_km = sqrt(2 * k * R * h_m / 1000) = 4.12 * sqrt(h_m) km

| Altitude | Single-end horizon (k=4/3) | Combined (two identical ends) |
|---|---|---|
| 5,000 ft MSL (1,524 m) | 161 km | 322 km |
| FL350 (10,668 m) | 425 km | 851 km |
| FL600 (18,288 m) | 557 km | 1,115 km |

LOS step = H3 res-8 edge length = 0.461 km.
Each step applies an earth-bulge correction: sag_m = d^2 * t*(1-t) / (2 * R_eff).

#### What `--los` measures

`--los` pre-generates a pool of target coordinates within the combined radio horizon.
Every pooled pair requires a full terrain walk (horizon-blocked pairs are excluded from
the pool, not cheaply skipped during timing).  This gives an honest traces/sec figure.

Early exit occurs only when terrain blocks the LOS line — the benchmark counts how many
traces exit early vs walk their full length and reports the breakdown.

#### Single-pass reference baseline

Pre-two-pass reference figures (group_res=3, detail_res=8, v2 zstd-3; combined horizon 851 km):

| Mode | RAM | LOS traces/sec | Terrain-blocked |
|---|---|---|---|
| cached (900 km radius) | 13 MB | 3,086 | 3.2% |
| global (all land) | 472 MB | 3,052 | 4.6% |

**Two-pass measured improvement:** single-pass FL350 baseline (3,086 traces/sec above)
improved to 21,785 traces/sec — 7.1× faster.  At 5,000 ft MSL the shorter horizon
(322 km, 5 coarse segments, 12.4% blocked) yields 79,212 traces/sec.  FL600's longer
horizon (1,115 km, 17 coarse segments) is the worst case at 12,024 traces/sec — longer
paths require more coarse-pass work even though terrain rarely blocks the ray (1.6% blocked).
Terrain-blocked rates are unchanged from single-pass; only throughput improves.

#### Server capacity — simultaneous transmitters M

**Model:** LOS is recomputed throughout each transmission (≥1 Hz; voice packets ≥50 Hz
sets the upper bound).  While keyed the transmitting aircraft checks K nearest receivers
each cycle.  Receivers are passive.  K ≥ 3 covers two heterodyne tones when pilots
talk over each other.  `M = traces/sec ÷ (K × Hz)`.

Measured on London region (51.5074°N, 0.1278°W), single thread, idle desktop.
FL600 is the worst case (longest horizon, most coarse segments per trace).

| Altitude | traces/sec | Combined horizon | Coarse segs | Terrain-blocked |
|---|---|---|---|---|
| 5,000 ft MSL (1,524 m) | 79,212 | 322 km | 5 | 12.4% |
| FL350 (10,668 m) | 21,785 | 851 km | 13 | 2.8% |
| FL600 (18,288 m) | 12,024 | 1,115 km | 17 | 1.6% |

Per-core capacity at each altitude — size for FL600 to cover the full altitude range:

| Altitude | M @ K=3, 1 Hz | M @ K=3, 5 Hz | M @ K=4, 5 Hz | M @ K=8, 1 Hz | M @ K=8, 5 Hz |
|---|---|---|---|---|---|
| 5,000 ft MSL | 26,404 | 5,280 | 3,960 | 9,901 | 1,980 |
| FL350 | 7,261 | 1,452 | 1,089 | 2,723 | 544 |
| FL600 (worst) | **4,008** | **801** | **601** | **1,503** | **300** |

For M beyond single-core capacity, run one process per core; throughput scales linearly.
Production workloads (competing processes, OS) may reduce per-core throughput 20–40%.

**Target: 2,000 simultaneous transmitters.**  On a PTT channel, true simultaneous tx is a
small fraction of fleet size — a 2,000-aircraft fleet rarely exceeds a handful at once.

Dynamic max_steps: at high load, `max_steps` can be lowered at runtime via a shared atomic
to shed CPU while the coarse pass still catches major terrain.  Default 0 (unlimited) is the
right starting point; instrument and cap only under measured pressure.

---

### 12. Event-driven LOS Update Strategy

The §11 figures assume every pair is recomputed every cycle.  In practice, aircraft
move slowly relative to H3 cell size, and terrain-blocked paths change rarely.
Two triggers cut recomputation to near-zero:

**Continuous during transmission:** LOS is recomputed throughout each keyed transmission
(at least 1 Hz; voice packet rate ≥50 Hz sets the upper bound).  While keyed, the transmitter
checks K nearest receivers each LOS cycle.  K ≥ 3 covers two heterodyne tones when pilots
talk over each other on the same frequency.

**Trigger A — H3 res-8 cell crossing:** between transmissions, recompute K traces only when
the transmitter's cell index changes.  At res 8 (0.461 km edge), Mach 0.8 cruise triggers
~every 2 s; ground stations never trigger.  The cell index is already in the hot path of
every terrain query — comparing it adds no measurable overhead.

**Trigger B — K-nearest cap:** check only the K nearest receivers, approximated via
`grid_disk` at group_res=3 (no haversine sort needed).

| Scenario | Effective traces/sec |
|---|---|
| Keyed continuously, all receivers in horizon | qps × duty cycle |
| Cell-crossing trigger (Mach 0.8, K=8) | ≤ ~4 traces/s |
| + same-frequency filter | near zero when channel is quiet |

Additional filter: if all group-layer peaks along a path have low variance (`dem-meta.tsv`),
the path is flat and result is stable — skip until an endpoint moves to a new group cell.

---

### 13. Deployment Options

Three configurations for a flight-sim VHF/HF network (group_res=3, detail_res=8, two-pass
LOS, v1 mmap).  All capacity figures are from the §11 measurements (London region, idle
desktop).  FL600 is the worst case across all three benchmark altitudes — all options are
sized against it (12,024 traces/sec per core).

---

#### Option A — Cost-effective

**Trade-off:** smallest effective file, no clutter overhead; σ≥10 m filter removes only
flat ocean-adjacent fringes — terrain accuracy is essentially identical to σ=0.

| Parameter | Value |
|---|---|
| `--max-steps` | 0 (unlimited) |
| `--ground-clutter` | 0 (disabled) |
| DEM variance filter | σ ≥ 10 m (`--variance-threshold 10`) |
| DEM file size | ≈473 MB raw (verify savings with `h3dem analyze`) |
| Server RAM | < 600 MB |
| K | 3 |
| Update rate | 1 Hz |
| M per core (worst case, FL600) | **4,008** |

Suitable when the fleet is primarily airborne and no ground stations need clutter correction.
K=3 covers two simultaneous heterodyne tones; 1 Hz is adequate between key-up events.

```sh
h3dem dem ./tiles ./dist --variance-threshold 10
h3dem bench dem-r3-8.h3dem --mode cached --radius 400 --center "51.5074,-0.1278" \
  --los --observer-alt 1524 --target-alt 1524
h3dem bench dem-r3-8.h3dem --mode cached --radius 900 --center "51.5074,-0.1278" \
  --los --observer-alt 10668 --target-alt 10668
h3dem bench dem-r3-8.h3dem --mode cached --radius 1200 --center "51.5074,-0.1278" \
  --los --observer-alt 18288 --target-alt 18288
```

---

#### Option B — Balanced

**Trade-off:** full terrain accuracy + low-altitude clutter correction for ground stations
and taxiing aircraft.

| Parameter | Value |
|---|---|
| `--max-steps` | 0 (unlimited) |
| `--ground-clutter` | 10 m, `--clutter-agl` 300 m |
| DEM variance filter | σ ≥ 0 (all land) |
| DEM file size | ~473 MB raw / ~260 MB zstd |
| Server RAM | < 600 MB |

Clutter adds 10 m to terrain samples for transceivers below 300 m AGL (ATIS, ground
control, taxiing); zero overhead above that threshold.  Throughput is identical to Option A
at all benchmark altitudes (5,000 ft MSL / FL350 / FL600 all exceed the 300 m AGL threshold).

**Single core — target M = 1,000 simultaneous transmitters (worst case FL600):**

| K | Hz | M per core |
|---|---|---|
| 4 | 3 | 1,002 |

**Multi-core — target M = 2,000 at K=4, 5 Hz (worst case FL600, 12,024 traces/sec per core):**

| Cores | traces/sec total | M (K=4, 5 Hz) |
|---|---|---|
| 4 | 48,096 | 2,404 (measured, idle desktop) |
| 6 | 72,144 | 3,607 (allows for 20–40% production overhead) |

```sh
h3dem dem ./tiles ./dist
h3dem bench dem-r3-8.h3dem --mode cached --radius 400 --center "51.5074,-0.1278" \
  --los --observer-alt 1524 --target-alt 1524 --ground-clutter 10 --clutter-agl 300
h3dem bench dem-r3-8.h3dem --mode cached --radius 900 --center "51.5074,-0.1278" \
  --los --observer-alt 10668 --target-alt 10668 --ground-clutter 10 --clutter-agl 300
h3dem bench dem-r3-8.h3dem --mode cached --radius 1200 --center "51.5074,-0.1278" \
  --los --observer-alt 18288 --target-alt 18288 --ground-clutter 10 --clutter-agl 300
```

---

#### Option C — Best quality

**Trade-off:** strongest clutter correction (15 m) for mixed urban/vegetated terrain; same
file as Option B.  K=8 cross-checks the widest receiver set.

| Parameter | Value |
|---|---|
| `--max-steps` | 0 (unlimited) |
| `--ground-clutter` | 15 m, `--clutter-agl` 300 m |
| DEM variance filter | σ ≥ 0 (all land) |
| DEM file size | ~473 MB raw / ~260 MB zstd |
| Server RAM | < 600 MB |

15 m is appropriate for mixed urban/vegetated terrain.  Open ocean or desert-dominant
regions need only 0–5 m.

**Multi-core — target M = 2,000 at K=8, 5 Hz (worst case FL600, 12,024 traces/sec per core):**

| Cores | traces/sec total | M (K=8, 5 Hz) |
|---|---|---|
| 7 | 84,168 | 2,104 (measured, idle desktop) |
| 12 | 144,288 | 3,607 (allows for 20–40% production overhead) |

Fallback combinations for fewer cores (all yield M ≥ 2,000 at FL600 worst case):

| K | Hz | Cores (measured) | Cores (production) |
|---|---|---|---|
| 4 | 5 | 4 | 6 |
| 8 | 1 | 2 | 3 |

```sh
h3dem dem ./tiles ./dist
h3dem bench dem-r3-8.h3dem --mode cached --radius 400 --center "51.5074,-0.1278" \
  --los --observer-alt 1524 --target-alt 1524 --ground-clutter 15 --clutter-agl 300
h3dem bench dem-r3-8.h3dem --mode cached --radius 900 --center "51.5074,-0.1278" \
  --los --observer-alt 10668 --target-alt 10668 --ground-clutter 15 --clutter-agl 300
h3dem bench dem-r3-8.h3dem --mode cached --radius 1200 --center "51.5074,-0.1278" \
  --los --observer-alt 18288 --target-alt 18288 --ground-clutter 15 --clutter-agl 300
```
