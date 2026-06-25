# h3dem

Re-project DEM and EGM96 geoid data onto [H3](https://h3geo.org/) cells.

Pure-Rust replacement for the original C++/S2/GeographicLib implementation.
No C or C++ dependencies — builds with `cargo build`.

---

## Four-parameter configuration

| Parameter | CLI flag | Docker ARG | Default |
|---|---|---|---|
| Geoid resolution | `--geoid-resolution` | `GEOID_RES` | 3 |
| Coarse DEM resolution | `--coarse-resolution` | `COARSE_RES` | 6 |
| Fine DEM resolution | `--fine-resolution` | `FINE_RES` | 9 |
| Fine-file group resolution | `--group-resolution` | `GROUP_RES` | 3 |
| Variance threshold (m) | `--variance-threshold` | `VARIANCE_THRESHOLD` | 50.0 |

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
h3dem geoid ~/geoids ~/output --geoid-resolution 3
# writes ~/output/egm96-h3r3.h3g  (~84 KB)
```

### Generate DEM files

```sh
h3dem dem ~/dem/15 ~/output \
  --coarse-resolution 6 \
  --fine-resolution 9 \
  --group-resolution 3 \
  --variance-threshold 50.0
# writes ~/output/dem-coarse-h3r6.h3dem   (~27 MB, one global file)
# writes ~/output/{token}.h3dem            (~229 KB each, one per bumpy group cell)
```

---

## Docker

### On-demand generation (runtime image)

```sh
docker build -t h3dem .

docker run --rm \
  -v "$PWD/geoid-src:/data/geoid:ro" \
  -v "$PWD/output:/data/output" \
  h3dem geoid /data/geoid /data/output --geoid-resolution 3

docker run --rm \
  -v "$PWD/dem/15:/data/tiles:ro" \
  -v "$PWD/output:/data/output" \
  h3dem dem /data/tiles /data/output \
    --coarse-resolution 6 --fine-resolution 9 \
    --group-resolution 3 --variance-threshold 50.0
```

### Publishing pre-converted data images

**Geoid image** (downloads egm96-5.pgm automatically):

```sh
docker buildx build \
  --build-arg GEOID_RES=3 \
  --target geoid-data \
  -t wegylexy/h3egm:egm96-r3 \
  --push .
```

**DEM image** (supply 15-X.tif tiles as a named build context):

```sh
docker buildx build \
  --build-context tiles=/path/to/dem/15-tiles \
  --build-arg COARSE_RES=6 \
  --build-arg FINE_RES=9 \
  --build-arg GROUP_RES=3 \
  --build-arg VARIANCE_THRESHOLD=50.0 \
  --target dem-data \
  -t wegylexy/h3dem:6-9-g3 \
  --push .
```

Migration from old S2 image tags:

| Old tag | New tag | Build args |
|---|---|---|
| `wegylexy/s2egm:egm96-s11` | `wegylexy/h3egm:egm96-r3` | `GEOID_RES=3` |
| `wegylexy/s2dem:6-14_peak` | `wegylexy/h3dem:6-9-g3` | `COARSE_RES=6 FINE_RES=9 GROUP_RES=3` |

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
COPY --from=wegylexy/h3egm:egm96-r3 /data/geoid /data/geoid
COPY --from=wegylexy/h3dem:6-9-g3   /data/dem   /data/dem

CMD ["my-app"]
```

Corresponding Rust code:

```rust
use h3dem::{DemReader, GeoidReader};
use h3o::Resolution;

fn main() -> anyhow::Result<()> {
    let geoid = GeoidReader::open("/data/geoid/egm96-h3r3.h3g")?;
    let dem   = DemReader::open(
        "/data/dem/dem-coarse-h3r6.h3dem",  // coarse global file
        "/data/dem",                          // fine group directory
        Resolution::Nine,                     // FINE_RES
        Resolution::Three,                    // GROUP_RES
        64,                                   // LRU cache entries
    )?;

    let lat = 51.5074_f64;
    let lng = -0.1278_f64;

    // Fine-first lookup (uses detail if the area is bumpy, coarse otherwise).
    let peak: Option<f32> = dem.elevation_at(lat, lng)?;

    // Coarse-only O(1) lookup — fast LOS early-out.
    let coarse: Option<f32> = dem.coarse_elevation_at(lat, lng)?;

    // IDW-smoothed lookup over the coarse k=1 ring — gradient display.
    let smooth: Option<f32> = dem.elevation_at_smooth(lat, lng)?;

    // Query at any H3 resolution.
    use h3o::LatLng;
    let fine_cell = LatLng::new(lat, lng)?.to_cell(Resolution::Twelve);
    let elev: Option<f32> = dem.elevation_at_cell_any(fine_cell)?;

    // Geoid undulation and MSL conversion.
    let und: f32 = geoid.undulation_at(lat, lng)?;
    let gps_m = 45.0_f32; // metres above WGS84 ellipsoid
    let msl = gps_m - und;

    println!("fine:   {peak:?} m");
    println!("coarse: {coarse:?} m");
    println!("smooth: {smooth:?} m");
    println!("MSL:    {msl:.1} m");
    Ok(())
}
```

---

## Output format

All output files share a **12-byte** little-endian header followed by a flat u16 slot array.

```
Offset  Size  Field          Notes
     0     4  f32 offset     metres; value = offset + scale × raw_u16
                              DEM files: raw = 0 is ocean / no-fine-data sentinel
     4     4  f32 scale      metres per u16 step
     8     1  u8  parent_res 0 for global files; GROUP_RES for fine group files
     9     1  u8  child_res  H3 resolution of stored cells
    10     2  u16 padding    zero
    12   …   u16[]           slot array
```

### Output files

| File | Naming | Slot index | Slot count |
|---|---|---|---|
| Geoid | `egm96-h3r{G}.h3g` | `geoid_slot_index(cell, G)` | 122 × 7^G |
| Coarse DEM | `dem-coarse-h3r{C}.h3dem` | `geoid_slot_index(cell, C)` | 122 × 7^C |
| Fine DEM group | `{group_token}.h3dem` | `child_slot_index(cell, GRP, F)` | 7^(F−GRP) |

Pentagon cells (12 per resolution) have direction = 1 missing; those slots
are zero-filled and never queried by a valid H3 cell ID.

### Approximate file sizes (defaults G=3, C=6, F=9, GRP=3)

| File | Slots | Size |
|---|---|---|
| Geoid (res 3) | 122 × 7³ = 41,846 | ~84 KB |
| Coarse DEM (res 6) | 122 × 7⁶ = 14,353,178 | ~27 MB |
| Fine group (res 9 in res-3 group) | 7⁶ = 117,649 per file | ~229 KB/file |

The number of fine group files depends on terrain and `--variance-threshold`.
Only GROUP_RES cells that contain at least one "bumpy" coarse cell are written.

### DEM sentinel encoding

DEM files reserve raw u16 = 0 for ocean / no-fine-data.  Land cells are encoded as:

```
raw  = 1 + round((elevation − min_land) / scale)
value_offset (header) = min_land − scale   → raw = 0 decodes below min_land (sentinel)
```

### Rust reader API

```rust
use h3dem::{DemReader, GeoidReader};
use h3o::Resolution;

// --- Geoid ---
let geoid = GeoidReader::open("egm96-h3r3.h3g")?;
let und: f32 = geoid.undulation_at(51.5, -0.1)?;
let und: f32 = geoid.undulation_at_smooth(51.5, -0.1)?;   // IDW

// --- DEM ---
let dem = DemReader::open(
    "dem-coarse-h3r6.h3dem",   // coarse file
    "./dem-dir",                // fine group directory
    Resolution::Nine,           // FINE_RES
    Resolution::Three,          // GROUP_RES
    64,                         // LRU cache entries
)?;

let elev:   Option<f32> = dem.elevation_at(51.5, -0.1)?;           // fine → coarse
let coarse: Option<f32> = dem.coarse_elevation_at(51.5, -0.1)?;    // coarse only
let smooth: Option<f32> = dem.elevation_at_smooth(51.5, -0.1)?;    // IDW over coarse ring
let any:    Option<f32> = dem.elevation_at_cell_any(cell)?;         // any resolution

dem.prefetch_bbox(51.0, 52.0, -1.0, 0.0)?;   // warm LRU cache for a region
```

---

## H3 resolution reference

| Res | Avg area | Edge (km) | Typical use |
|-----|----------|-----------|-------------|
| 3 | 12,393 km² | 59 | Geoid sampling; fine DEM grouping |
| 6 | 36 km² | 3.2 | Coarse DEM (peak-culling layer) |
| 9 | 0.105 km² | 0.17 | Fine DEM (terrain-detail layer) |

---

## Memory note

The DEM build subcommand loads all 24 source tiles simultaneously.
At 15 arc-second resolution each tile is ~300 MB — plan for **8 GB RAM** during generation.
