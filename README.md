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

**v1 — monolithic (default, server-side)**

```sh
h3dem dem ~/dem/15 ~/output \
  --resolution 8 \
  --group-resolution 3
# writes ~/output/dem-r3-8.h3dem  (~473 MB, all land)
# writes ~/output/dem-meta.tsv    (per-group variance metadata)
#
# Compress for storage/distribution (requires system zstd):
./compress.sh ~/output          # adds .zst, removes raw file
```

**v2 — chunked, self-compressed (client-side partial loading)**

```sh
h3dem dem ~/dem/15 ~/output \
  --resolution 8 \
  --group-resolution 3 \
  --chunked \
  --zstd-level 19
# writes ~/output/dem-r3-8.h3dem  (~257 MB, all land, self-compressed at zstd-19)
# No external zstd pass needed — compression is built into the format.
# Use --zstd-level 3 for fast iteration (~310 MB, same data, ~10× faster build).
```

v2 at zstd-19 is slightly smaller than v1+zstd-19 (257 MB vs 260 MB) despite
independent per-chunk compression, because terrain blocks are spatially coherent
and compress well in isolation.  Level 22 gives marginally smaller files but is
impractically slow; level 19 is the recommended sweet spot.

### Client-side usage (v2)

```rust
use h3dem::ChunkedDemReader;

let dem = ChunkedDemReader::open("/data/dem/dem-r3-8.h3dem")?;

// Register a transceiver — load terrain within 150 km (~1.1 MB RAM):
dem.load_region_km(lat, lng, 150.0)?;

// LOS queries run purely in-process, no server round-trip:
let terrain_m: Option<f32> = dem.elevation_at(target_lat, target_lng)?;

// Move the transceiver — swap to the new region:
dem.unload_all();
dem.load_region_km(new_lat, new_lng, 150.0)?;
```

### Benchmark

```sh
# Raw elevation query throughput (upper-bound reference)
h3dem bench dem-r3-8.h3dem --mode cached --radius 740 --center "51.5074,-0.1278"
h3dem bench dem-r3-8.h3dem --mode global

# LOS trace benchmark — pairs pre-filtered to combined radio horizon
h3dem bench dem-r3-8.h3dem --mode cached --radius 900 --center "51.5074,-0.1278" \
  --los --observer-alt 10668 --target-alt 10668
h3dem bench dem-r3-8.h3dem --mode global --los --observer-alt 10668 --target-alt 10668
```

On an idle consumer desktop (v2 zstd-3, FL350 both ends): **~3,086 LOS traces/sec**
single-threaded, with earth-bulge correction at 0.531 km step.  The program prints
a K-nearest active-transceiver capacity table — K=3 supports ~2,000 transceivers
on one server thread at 1 Hz; K=6 supports ~1,000.  Client-side offloading removes
the server ceiling entirely (each transceiver uses its own core, O(K) work per cycle).

Run one `ChunkedDemReader` per transceiver thread; each holds its own region with no lock contention.

See [SPEC.md §10–12](SPEC.md) for radio horizon formulae, full capacity tables, server vs
client architecture, and the event-driven K-nearest update strategy.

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

12-byte little-endian header + flat u16 slot array.  See [SPEC.md](SPEC.md) for full layout.

### Combined DEM (`.h3dem`) — two versions

The file extension and magic number (`H3DM`) are the same for both versions.
Version is identified by the byte at offset 4 (`1` = v1, `2` = v2).

**v1** (default): monolithic — 16-byte header, flat group array, detail index, detail blocks
in slot order.  Designed for server-side mmap use.  Compress externally with `./compress.sh`.

**v2** (`--chunked`): each detail block is an independent zstd frame.  32-byte header,
group peaks frame, N chunk frames, flat Chunk TOC, 16-byte footer.  Self-compressed —
no external zstd step needed.  Designed for client-side partial loading via `ChunkedDemReader`.

See [SPEC.md §4](SPEC.md) for byte-level layout of both versions.

### File sizes (group_res=3, detail_res=8, all land)

| File | Threshold | Size |
|---|---|---|
| `dem-r3-8.h3dem` (v1, raw) | σ ≥ 0 | ~473 MB |
| `dem-r3-8.h3dem.zst` (v1, zstd -19) | σ ≥ 0 | **260 MB** |
| `dem-r3-8.h3dem` (v2, zstd-3) | σ ≥ 0 | 310 MB |
| `dem-r3-8.h3dem` (v2, zstd-19) | σ ≥ 0 | **257 MB** |
| `egm96-r5.h3g` (raw) | — | ~4 MB |
| `egm96-r5.h3g.zst` (zstd -19) | — | ~3.6 MB |

v2 at zstd-19 (257 MB) is the smallest single at-rest file — 1% smaller than
v1+zstd-19 despite per-chunk independent compression, because terrain blocks
compress well in isolation at level 19.  Use level 3 for fast dev iteration.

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
