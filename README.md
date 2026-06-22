# h3dem

Re-project DEM and EGM96 geoid data onto [H3](https://h3geo.org/) cells.

Pure-Rust replacement for the original C++/S2/GeographicLib implementation.
No C or C++ dependencies — builds with a plain `cargo build`.

## Data preparation

### Geoid (EGM96)

Download the 5-arc-minute geoid file from GeographicLib:

```sh
# Direct URL (GeographicLib source distribution)
curl -O https://downloads.sourceforge.net/project/geographiclib/geoids-distrib/egm96-5.tar.bz2
tar xjf egm96-5.tar.bz2        # extracts egm96-5.pgm
```

Or install the GeographicLib utility and run:
```sh
geographiclib-get-geoids egm96-5
```

### DEM tiles

Download the 15 arc-second DEM tiles from
<http://viewfinderpanoramas.org/Coverage%20map%20viewfinderpanoramas_org15.htm>.

The tool expects 24 combined tiles named **`15-A.tif`** through **`15-X.tif`**
(4 latitude bands × 6 longitude bands, each covering 45°×60°).

## Building

```sh
cargo build --release
# binary at target/release/h3dem
```

## Usage

```
h3dem geoid <GEOID_DIR> <OUTPUT_DIR> [--resolution <0-15>]
h3dem dem   <TILE_DIR>  <OUTPUT_DIR> [--group-resolution <r>] [--resolution <r>]
```

### Generate geoid file

```sh
h3dem geoid ~/geoids ~/output --resolution 4
# writes ~/output/egm96-h3r4.h3g
```

### Generate DEM files

```sh
h3dem dem ~/dem/15 ~/output --group-resolution 3 --resolution 7
# writes one *.h3dem file per non-ocean group cell
```

## Docker

```sh
docker build -t h3dem .

# Geoid at H3 resolution 4
docker run --rm \
  -v "$PWD/geoid:/data/geoid:ro" \
  -v "$PWD/output:/data/output" \
  h3dem geoid /data/geoid /data/output --resolution 4

# DEM: group res 3, sample res 7
docker run --rm \
  -v "$PWD/dem/15:/data/tiles:ro" \
  -v "$PWD/output:/data/output" \
  h3dem dem /data/tiles /data/output --group-resolution 3 --resolution 7
```

## Output format

All output files share a 24-byte little-endian header followed by u16 values.

```
Offset  Size  Type   Field
     0     4  f32    value_offset     — add to scaled pixel to get metres
     4     4  f32    value_scale      — metres per u16 LSB
     8     8  u64    parent_h3_cell   — H3 cell ID of the group; 0 for global geoid
    16     1  u8     child_resolution — H3 resolution of the stored cells
    17     3  u8[3]  padding
    20     4  u32    value_count

    24   count*2  u16[]  quantised elevations in h3o children() enumeration order
```

Reconstruct elevation:  `metres = value_offset + value_scale × pixel`

### File naming

| Mode   | Extension | Filename example          |
|--------|-----------|---------------------------|
| Geoid  | `.h3g`    | `egm96-h3r4.h3g`          |
| DEM    | `.h3dem`  | `83283475fffffff.h3dem`   |

### Lookup (DEM)

```rust
// Given an H3 cell at child_resolution, find its elevation:
let parent = cell.parent(group_resolution)?;
let file = format!("{parent}.h3dem");
// Read header → offset, scale, child_res, count
// Enumerate parent.children(child_res) — same order as stored values
// Find the index of `cell` in that enumeration → index into the value array
```

## H3 resolution reference

| Res | Avg area    | Edge (km) | Suggested use          |
|-----|-------------|-----------|------------------------|
|   3 | ~12,393 km² |  ~59      | DEM group files        |
|   4 |  ~1,770 km² |  ~22      | Geoid / DEM groups     |
|   5 |    ~252 km² |   ~8.5    | Geoid sampling         |
|   7 |    ~5.2 km² |   ~1.2    | DEM 15″ sampling       |
|   8 |   ~0.74 km² |   ~0.46   | DEM 15″ high-res       |

## Memory note

The DEM subcommand loads all 24 source tiles simultaneously.
At 15 arc-second resolution each tile is ~300 MB, so plan for **≥ 8 GB RAM**.

## Original C++ implementation

The original S2-based C++ sources are preserved in [`cpp/`](cpp/).
