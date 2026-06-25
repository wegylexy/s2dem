# Migration: S2 → H3

This document compares the original C++/S2 tool (`s2dem`) with the Rust/H3
replacement (`h3dem`): binary format, file naming, lookup algorithm, and
equivalent resolution levels.

---

## Binary format

### Old format (`*.s2g`, `*.s2dem`) — 24-byte header

```
Offset  Size  Type   Field
     0     4  f32    value_offset
     4     4  f32    value_scale
     8     8  u64    begin_cell_id   — first S2 cell ID in the sequence
    16     8  u64    end_cell_id     — one-past-last S2 cell ID

    24   count*2  u16[]  values, one per S2 cell in begin..end order
```

S2 cells at a given level are laid out on a Hilbert space-filling curve so
their IDs are sequential.  Cell count = `(end_id - begin_id) / stride` —
O(1) index, no auxiliary structure.

### New format (`*.h3g`, `*.h3dem`) — 12-byte header

```
Offset  Size  Type   Field
     0     4  f32    value_offset
     4     4  f32    value_scale
     8     1  u8     parent_res     — DEM: group resolution; geoid: 0
     9     1  u8     child_res      — H3 resolution of stored cells
    10     2  u16    padding (zero)
    12   …    u16[]  slot array (fixed size, see below)
```

Values are **not** stored sequentially.  Each cell maps to a slot at a
position computed purely from the cell ID's bits — no HashMap, no scan.

#### Slot index formula

H3 cell IDs encode a direction digit (0–6) at each resolution level in bits
`(45−3r)..(47−3r)` for resolution `r`.  For a child at resolution `C`
under a parent at resolution `P`:

```
slot_index = d[P+1] × 7^(C-P-1)  +  d[P+2] × 7^(C-P-2)  +  …  +  d[C]
```

This is computed by a simple loop over at most 15 bit-shift/mask/multiply
operations — effectively O(1).

Pentagon cells (12 per level) skip direction=1; those slots are zero-filled
and never queried (no valid `CellIndex` maps to them).

#### Slot counts

| File type | Slot count                     |
|-----------|-------------------------------|
| DEM       | `7^(child_res − parent_res)` per group file |
| Geoid     | `122 × 7^child_res`  (one global file)      |

The geoid slot index additionally incorporates the base-cell number
(bits 45–51 of the raw cell ID):
`slot = base_cell × 7^res + child_slot_index(cell, 0, res)`

---

## File naming

| Mode   | Old name example         | New name example             |
|--------|--------------------------|------------------------------|
| Geoid  | `egm96-s7.s2g`           | `egm96-h3r5.h3g`             |
| DEM    | `<s2token>.s2dem`        | `<h3token>.h3dem`            |

S2 tokens are base-4 strings (e.g. `1/0313012`); H3 tokens are 15-digit hex
strings (e.g. `83283475fffffff`).

---

## Lookup algorithm

### Old (S2)

S2 cells at a fixed level are sequentially ordered by their 64-bit ID:

```
index = (query_cell_id - begin_cell_id) / id_stride
value = offset + scale * data[index]
```

O(1) with no auxiliary data structure.

### New (H3)

The compact format uses **direct bit extraction** — no HashMap, no scan:

```rust
use h3dem::index::{child_slot_index, geoid_slot_index};

// --- DEM lookup ---
let parent = query_cell.parent(group_res)?;
// open `{parent}.h3dem` (mmap), read 12-byte header
let slot = child_slot_index(u64::from(query_cell), group_res_u8, child_res_u8);
let byte_off = 12 + slot * 2;
let raw = u16::from_le_bytes([mmap[byte_off], mmap[byte_off + 1]]);
let metres = offset + scale * raw as f32;

// --- Geoid lookup ---
// open `egm96-h3r{res}.h3g` (mmap), read 12-byte header
let slot = geoid_slot_index(u64::from(query_cell), res_u8);
let byte_off = 12 + slot * 2;
let raw = u16::from_le_bytes([mmap[byte_off], mmap[byte_off + 1]]);
let metres = offset + scale * raw as f32;
```

Or use the high-level reader which handles mmap lifecycle and LRU caching:

```rust
use h3dem::{DemReader, GeoidReader};

let dem = DemReader::new("./output", group_res, child_res, /*cache=*/64);
let elev = dem.elevation_at(lat, lng)?;         // instant — no HashMap
let geoid = GeoidReader::open("egm96-h3r4.h3g")?;
let und = geoid.undulation_at(lat, lng)?;       // instant — no HashMap
```

---

## Equivalent resolution levels

Cell areas are averages; H3 hexagons are not perfectly uniform.

| S2 level | S2 avg area   | H3 res | H3 avg area   | Notes                        |
|----------|---------------|--------|---------------|------------------------------|
|        5 | 83,019 km²    |      3 | 12,393 km²    | coarse grouping              |
|        6 | 20,755 km²    |      3 | 12,393 km²    |                              |
|        7 |  5,189 km²    |      3 | 12,393 km²    |                              |
|        8 |  1,297 km²    |      4 |  1,770 km²    | closest match                |
|        9 |    324 km²    |      5 |    252 km²    | closest match                |
|       10 |     81 km²    |      5 |    252 km²    |                              |
|       11 |     20 km²    |      6 |     36 km²    |                              |
|       12 |      5 km²    |      7 |    5.16 km²   | closest match                |
|       13 |    1.3 km²    |      7 |    5.16 km²   |                              |
|       14 |   0.32 km²    |      8 |    0.74 km²   |                              |
|       15 |   0.08 km²    |      9 |   0.105 km²   | closest match                |

The area ratio between adjacent H3 resolutions is 7; between S2 levels it is 4.
There is no perfect 1-to-1 mapping — choose the H3 resolution whose cell area
best suits your application's precision requirement.

### Recommended replacements for common invocations

| Old command                                          | New command                                                             |
|------------------------------------------------------|-------------------------------------------------------------------------|
| `s2dem g  ~/geoids      ~/out 7`                     | `h3dem geoid ~/geoids ~/out --resolution 5`                             |
| `s2dem g  ~/geoids      ~/out 10`                    | `h3dem geoid ~/geoids ~/out --resolution 6`                             |
| `s2dem dem ~/dem/15 ~/out 4 8`                       | `h3dem dem ~/dem/15 ~/out --group-resolution 3 --resolution 7`          |
| `s2dem dem ~/dem/15 ~/out 5 12`                      | `h3dem dem ~/dem/15 ~/out --group-resolution 4 --resolution 8`          |

---

## Cell count comparison

| S2 level | S2 cell count       | H3 res | H3 cell count   |
|----------|---------------------|--------|-----------------|
|        5 |         6,144       |      3 |       41,162    |
|        7 |        98,304       |      4 |      288,122    |
|        8 |       393,216       |      5 |    2,016,842    |
|       10 |     6,291,456       |      6 |   14,117,882    |
|       12 |   100,663,296       |      7 |   98,825,162    |
|       15 | 6,442,450,944       |      9 | 4,842,432,842   |

---

## Dependency comparison

| Concern         | Old (C++)                        | New (Rust)                  |
|-----------------|----------------------------------|-----------------------------|
| Cell indexing   | libs2 (C++)                      | h3o (pure Rust)             |
| Geoid heights   | GeographicLib (C++)              | built-in PGM reader + bilinear interpolation |
| GeoTIFF reading | libtiff + libgeotiff (C)         | tiff crate (pure Rust)      |
| Parallelism     | std::thread manual pool          | rayon work-stealing pool    |
| Build system    | CMake + find_library             | Cargo                       |
| Docker image    | requires dev libs in image       | statically linked, slim image |
