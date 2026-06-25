# h3dem

Re-project DEM and EGM96 geoid data onto [H3](https://h3geo.org/) cells.

Pure-Rust replacement for the original C++/S2/GeographicLib implementation.
No C or C++ dependencies — builds with `cargo build`.

---

## Configuration

| Parameter | CLI flag | Docker ARG | Default |
|---|---|---|---|
| Geoid resolution | `--geoid-resolution` | `GEOID_RES` | 5 |
| DEM detail resolution | `--resolution` | `RESOLUTION` | 8 |
| DEM group (pre-scan) resolution | `--group-resolution` | `GROUP_RES` | 3 |
| Variance resolution | `--variance-resolution` | `VARIANCE_RESOLUTION` | 0 (auto = resolution − 2) |
| Variance threshold (m) | `--variance-threshold` | `VARIANCE_THRESHOLD` | 5.0 |

---

## Data preparation

### Geoid (EGM96)

```sh
curl -O https://downloads.sourceforge.net/project/geographiclib/geoids-distrib/egm96-5.tar.bz2
tar xjf egm96-5.tar.bz2   # extracts egm96-5.pgm
```

### DEM tiles

Download the 15 arc-second tiles from
<http://viewfinderpanoramas.org/Coverage%20map%20viewfinderpanoramas_org15.htm>.

The tool expects **`15-A.tif`** through **`15-X.tif`**
(4 latitude bands × 6 longitude bands, each 45°×60°).

---

## Building

```sh
cargo build --release
# binary at target/release/h3dem
```

---

## Usage

### Generate geoid file

```sh
h3dem geoid ~/geoids ~/output --geoid-resolution 5
# writes ~/output/egm96-r5.h3g  (~4 MB)
```

### Generate DEM file

```sh
h3dem dem ~/dem/15 ~/output \
  --resolution 8 \
  --group-resolution 3 \
  --variance-threshold 5.0
# writes ~/output/dem-r3-8.h3dem  (~6 MB after σ ≥ 5 m trim)
# writes ~/output/dem-meta.tsv    (per-group variance metadata)
```

### Analyze and trim

```sh
# Show variance distribution and size estimates
h3dem analyze ~/output

# Trim to keep only groups with σ ≥ 50 m (dry run first)
h3dem trim ~/output --min-variance 50.0 --dry-run
h3dem trim ~/output --min-variance 50.0

# Or trim to a size target
h3dem trim ~/output --max-size 20M
```

---

## Docker

### On-demand generation (runtime image)

```sh
docker build -t h3dem .

docker run --rm \
  -v "$PWD/geoid-src:/data/geoid:ro" \
  -v "$PWD/output:/data/output" \
  h3dem geoid /data/geoid /data/output --geoid-resolution 5

docker run --rm \
  -v "$PWD/dem/15:/data/tiles:ro" \
  -v "$PWD/output:/data/output" \
  h3dem dem /data/tiles /data/output \
    --resolution 8 --group-resolution 3 --variance-threshold 5.0
```

### Publishing pre-converted data images

**Geoid image** (downloads egm96-5.pgm automatically):

```sh
docker buildx build \
  --build-arg GEOID_RES=5 \
  --target geoid-data \
  -t wegylexy/h3egm:egm96-r5 \
  --push .
```

**DEM image** (supply 15-X.tif tiles as a named build context):

```sh
docker buildx build \
  --build-context tiles=/path/to/dem/15-tiles \
  --build-arg RESOLUTION=8 \
  --build-arg GROUP_RES=3 \
  --build-arg VARIANCE_THRESHOLD=5.0 \
  --target dem-data \
  -t wegylexy/h3dem:r3-8 \
  --push .
```

Migration from old S2 image tags:

| Old tag | New tag | Build args |
|---|---|---|
| `wegylexy/s2egm:egm96-s11` | `wegylexy/h3egm:egm96-r5` | `GEOID_RES=5` |
| `wegylexy/s2dem:6-14_peak` | `wegylexy/h3dem:r3-8` | `RESOLUTION=8 GROUP_RES=3` |

### Consuming data images in a downstream Dockerfile

```dockerfile
# ── app builder ───────────────────────────────────────────────────────────────
FROM rust:1-slim AS app-builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main(){}' > src/main.rs && cargo build --release && rm -rf src/
COPY src/ ./src/
RUN touch src/main.rs && cargo build --release

# ── runtime ───────────────────────────────────────────────────────────────────
FROM debian:bookworm-slim
COPY --from=app-builder /app/target/release/my-app /usr/local/bin/my-app

# Embed pre-converted elevation data — no source tiles or binaries needed.
COPY --from=wegylexy/h3egm:egm96-r5 /data/geoid /data/geoid
COPY --from=wegylexy/h3dem:r3-8     /data/dem   /data/dem

CMD ["my-app"]
```

Corresponding Rust code:

```rust
use h3dem::{DemReader, GeoidReader};

fn main() -> anyhow::Result<()> {
    let geoid = GeoidReader::open("/data/geoid/egm96-r5.h3g")?;
    let dem   = DemReader::open("/data/dem/dem-r3-8.h3dem")?;

    let lat = 51.5074_f64;
    let lng = -0.1278_f64;

    // Fast group-layer lookup — O(1) max peak, for LOS pre-scan.
    let peak: Option<f32> = dem.peak_at(lat, lng)?;

    // Best available elevation: detail if stored, else group peak.
    let elev: Option<f32> = dem.elevation_at(lat, lng)?;

    // Query at any H3 resolution.
    use h3o::LatLng;
    let cell = LatLng::new(lat, lng)?.to_cell(dem.detail_resolution());
    let cell_elev: Option<f32> = dem.elevation_at_cell(cell)?;

    // Geoid undulation and MSL conversion.
    let und: f32  = geoid.undulation_at(lat, lng)?;
    let gps_m = 45.0_f32;  // metres above WGS84 ellipsoid
    let msl   = gps_m - und;

    println!("group peak: {peak:?} m");
    println!("detail:     {elev:?} m");
    println!("MSL:        {msl:.1} m");
    Ok(())
}
```

---

## Output files

### Geoid (`.h3g`)

12-byte little-endian header + flat u16 slot array.

```
Offset  Size  Field
     0     4  f32 value_offset   metres
     4     4  f32 value_scale    metres per u16 step
     8     1  u8  parent_res     always 0
     9     1  u8  child_res      H3 resolution
    10     2  u16 padding (zero)
    12   …   u16[]               geoid_slot_index(cell, child_res) → slot
```

### Combined DEM (`.h3dem`)

Single file containing both the group (pre-scan) layer and the detail layer.

```
Header (16 bytes, little-endian):
  [0..4]   u32  magic = 0x4D443348  ("H3DM")
  [4]      u8   version = 1
  [5]      u8   group_res     — LOS pre-scan resolution (default 3)
  [6]      u8   detail_res    — fine terrain resolution (default 8)
  [7]      u8   padding
  [8..12]  u32  index_slots   = 122 × 7^group_res
  [12..16] u32  detail_count  — groups with detail blocks

Group section (immediately after header):
  [0..4]   f32  group_value_offset  (shared across all group cells)
  [4..8]   f32  group_value_scale
  [8..]    u16  × index_slots       — max peak per group cell (0 = ocean)
                Slot: geoid_slot_index(group_cell, group_res)

Detail index (immediately after group section):
  u64  × index_slots  — byte offset from file start to detail block (0 = no detail)

Detail blocks (one per bumpy group, in slot order):
  [0..4]  f32  detail_value_offset
  [4..8]  f32  detail_value_scale
  [8..]   u16  × 7^(detail_res − group_res)  — fine elevations (0 = flat/ocean)
               Slot: child_slot_index(detail_cell, group_res, detail_res)
```

### File sizes (defaults: group_res=3, detail_res=8, σ ≥ 5 m)

| Component | Size |
|---|---|
| Geoid (res 5) | ~4 MB |
| DEM group layer (res 3, 41,846 slots) | ~82 KB |
| DEM detail index (41,846 × 8 B) | ~327 KB |
| DEM detail data (~167 groups × 33 KB/group) | ~5.5 MB |
| **DEM total** | **~6 MB** |

All land at detail_res=8 (threshold=0): ~411 MB.

---

## H3 resolution reference

| Res | Avg area | Edge (km) | Typical use |
|-----|----------|-----------|-------------|
| 3 | 12,393 km² | 59 | DEM group layer (LOS pre-scan) |
| 5 | 252 km² | 8.5 | Geoid sampling (matches EGM96 9.26 km grid) |
| 6 | 36 km² | 3.2 | Variance evaluation window (default) |
| 8 | 0.74 km² | 0.46 | DEM detail layer (≈ 15″ source resolution) |

---

## Memory note

The DEM build subcommand loads all 24 source tiles simultaneously.
At 15 arc-second resolution each tile is ~300 MB — plan for **8 GB RAM** during generation.
