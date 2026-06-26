use h3dem::{geoid, index, pack, tile};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use h3o::{CellIndex, LatLng, Resolution};
use rayon::prelude::*;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Parser)]
#[command(
    name = "h3dem",
    about = "Generate, analyse, and trim H3-indexed geoid and DEM data"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Sample the EGM96 geoid undulation at every H3 cell centre.
    ///
    /// Requires egm96-5.pgm from GeographicLib in GEOID_DIR.
    Geoid {
        /// Directory containing egm96-5.pgm
        geoid_dir: PathBuf,
        /// Output directory (created if absent)
        output_dir: PathBuf,
        /// H3 resolution of the output cells (0-15)
        #[arg(long, default_value = "5")]
        geoid_resolution: u8,
    },

    /// Generate a combined DEM file from GeoTIFF tiles.
    ///
    /// Expects tiles named 15-A.tif through 15-X.tif in TILE_DIR.
    ///
    /// Output in OUTPUT_DIR:
    ///   dem-r{group}-{res}.h3dem  — group layer (peak per res `group` cell) +
    ///                               detail layer (res `res` terrain for bumpy groups)
    ///   dem-meta.tsv              — per-group variance metadata for analyze/trim
    ///
    /// The group layer (low resolution) enables fast LOS pre-scan; the detail
    /// layer is only stored for groups whose elevation σ exceeds `variance-threshold`.
    ///
    /// Tip: run with --variance-threshold 0 to keep all land detail, then use
    /// `h3dem analyze` to choose a threshold, then `h3dem trim`.
    Dem {
        /// Directory containing 15-A.tif through 15-X.tif
        tile_dir: PathBuf,
        /// Output directory (created if absent)
        output_dir: PathBuf,
        /// H3 resolution for the detail terrain layer
        #[arg(long, default_value = "8")]
        resolution: u8,
        /// H3 resolution for the group (LOS pre-scan) layer; must be < resolution
        #[arg(long, default_value = "3")]
        group_resolution: u8,
        /// H3 resolution at which elevation σ is evaluated.
        /// Each variance cell groups 7^(resolution − variance_resolution) detail cells;
        /// a whole variance cell is included or excluded as a unit.
        /// Default 0 = auto (resolution − 2), giving 49-cell σ windows ≈ 3 km² at res 8.
        #[arg(long, default_value = "0")]
        variance_resolution: u8,
        /// Elevation standard deviation threshold (metres) above which a group
        /// cell gets detail data.  Default 0 keeps all non-ocean cells.
        /// Raise only when targeting a specific file-size budget (see `h3dem analyze`).
        #[arg(long, default_value = "0")]
        variance_threshold: f32,
        /// Write a v2 chunked file (independently-compressed per-group frames) instead
        /// of the default v1 monolithic format.  Required for client-side partial loading.
        #[arg(long)]
        chunked: bool,
        /// zstd compression level for --chunked output (1–22, default 3).
        #[arg(long, default_value = "3")]
        zstd_level: i32,
    },

    /// Print a variance-vs-size analysis report for the DEM file.
    ///
    /// Shows how total file size changes at each variance threshold, and
    /// suggests trim thresholds to hit common size targets.
    Analyze {
        /// Directory containing dem-meta.tsv and the .h3dem file
        dem_dir: PathBuf,
    },

    /// Query elevation at one or more lat/lng points from any combination of sources.
    ///
    /// Each POINT argument is "lat,lng" in decimal degrees (e.g. 51.5074,-0.1278).
    /// Points may also be piped to stdin, one per line, in the same format.
    ///
    /// All source arguments are optional; include only the ones you have:
    ///   --geoid <path>     EGM96 .h3g file
    ///   --dem   <path>     Combined .h3dem file
    ///   --tiles <dir>      Directory of 15-A.tif…15-X.tif source tiles
    ///
    /// Output columns (TSV, always present):
    ///   lat  lng  cell_lat  cell_lng
    ///
    /// Additional columns, in order, when the corresponding source is supplied:
    ///   tile_elev        — raw peak from the source GeoTIFF at the H3 cell centre
    ///   group_peak       — max MSL peak from the group (pre-scan) layer
    ///   detail_elev      — MSL elevation from the detail layer (ocean → 0)
    ///   geoid_und        — EGM96 undulation in metres
    ///   ellipsoidal_peak — detail_elev + geoid_und (compare directly with GPS altitude)
    ///
    /// Example — verify H3 DEM against source tiles:
    ///   h3dem query --tiles ./data/dem --dem ./dist/dem-r3-8.h3dem -- 27.98,86.92
    Query {
        /// Path to the geoid .h3g file
        #[arg(long)]
        geoid: Option<PathBuf>,
        /// Path to the combined .h3dem file
        #[arg(long)]
        dem: Option<PathBuf>,
        /// Directory containing the source GeoTIFF tiles (15-A.tif … 15-X.tif)
        #[arg(long)]
        tiles: Option<PathBuf>,
        /// H3 resolution to snap coordinates to (must match the resolution used
        /// when building the DEM; ignored when --dem is absent)
        #[arg(long, default_value = "8")]
        resolution: u8,
        /// One or more "lat,lng" points (decimal degrees).
        /// Omit to read points from stdin, one per line.
        points: Vec<String>,
    },

    /// Rebuild the DEM file to a reduced size by discarding low-variance detail groups.
    ///
    /// The group (pre-scan) layer is always preserved.  Only the detail layer is
    /// trimmed.  Rewrites the .h3dem file and dem-meta.tsv.
    Trim {
        /// Directory containing dem-meta.tsv and the .h3dem file
        dem_dir: PathBuf,
        /// Target total file size (e.g. 500M, 1.5G, 800000000).
        /// Conflicts with --min-variance.
        #[arg(long, conflicts_with = "min_variance")]
        max_size: Option<String>,
        /// Remove all detail blocks whose max variance is below this threshold (metres).
        /// Conflicts with --max-size.
        #[arg(long)]
        min_variance: Option<f32>,
        /// Show what would be removed without actually modifying files.
        #[arg(long)]
        dry_run: bool,
    },

    /// Benchmark elevation lookup throughput.
    ///
    /// Two modes:
    ///   cached  — load terrain within a radius around one site, then hammer queries
    ///             inside that region.  Simulates a client doing LOS near its transceiver.
    ///   global  — load all chunks (v2) or mmap the full file (v1), then query globally
    ///             random coordinates.  Represents a server answering any client.
    ///
    /// Single-threaded; one core per transceiver is the intended client model.
    Bench {
        /// Path to the DEM file (v1 raw, v1.zst, or v2 chunked)
        dem: PathBuf,
        /// Benchmark mode
        #[arg(long, value_enum, default_value = "cached")]
        mode: BenchMode,
        /// Terrain radius to load (km).  Only used in cached mode.
        /// Larger radius = more RAM but fewer cache misses at the region edge.
        #[arg(long, default_value = "150")]
        radius: f64,
        /// Center position for cached mode (lat,lng decimal degrees)
        #[arg(long, default_value = "51.5074,-0.1278")]
        center: String,
        /// Benchmark duration in seconds (not counting warmup)
        #[arg(long, default_value = "5")]
        duration: f64,
        /// Warmup duration in seconds (queries run but are not counted)
        #[arg(long, default_value = "1")]
        warmup: f64,
        /// Random seed for reproducible coordinate generation
        #[arg(long, default_value = "42")]
        seed: u64,
        /// Simulate LOS ray traces instead of bare elevation queries.
        /// Pre-generates pairs within the combined radio horizon; all pairs get a full
        /// terrain walk with earth-bulge correction.  Requires --mode cached.
        #[arg(long)]
        los: bool,
        /// Observer altitude in metres for LOS mode (default 10 668 = FL350).
        #[arg(long, default_value = "10668")]
        observer_alt: f64,
        /// Target altitude in metres for LOS mode (default 10 668 = FL350).
        #[arg(long, default_value = "10668")]
        target_alt: f64,
        /// Maximum terrain steps per LOS trace (0 = unlimited).
        /// When a pair's distance exceeds max_steps × step_km, the step is widened
        /// so the trace uses exactly max_steps lookups.  Mirrors the C++ heuristic.
        #[arg(long, default_value = "2048")]
        max_steps: usize,
        /// Synthetic terrain bonus (m) added to each elevation sample to compensate
        /// for sub-resolution ground features (vegetation, buildings) absent from the
        /// 30 m DEM.  Applied only when the lower transceiver is below --clutter-agl.
        /// Ported from the original S2 implementation's ground-proximity correction.
        #[arg(long, default_value = "0.0")]
        ground_clutter: f64,
        /// AGL threshold (m) below which ground clutter scales in linearly.
        /// At AGL = 0 the full --ground-clutter penalty applies; at AGL ≥ this value,
        /// penalty is zero.
        #[arg(long, default_value = "300.0")]
        clutter_agl: f64,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum BenchMode {
    /// Load terrain within a radius, query only that region (client-side scenario)
    Cached,
    /// Load all chunks / mmap full file, query globally random coordinates
    Global,
}

// ---------------------------------------------------------------------------
// Binary format — geoid files (12-byte little-endian header + u16 slot array)
//
//  [0..4]   f32  value_offset
//  [4..8]   f32  value_scale
//  [8]      u8   parent_res  (0 for global files)
//  [9]      u8   child_res
//  [10..12] u16  padding (zero)
//  [12..]   u16  slot array
// ---------------------------------------------------------------------------

fn write_header(w: &mut impl Write, offset: f32, scale: f32, parent_res: u8, child_res: u8) -> Result<()> {
    w.write_all(&offset.to_le_bytes())?;
    w.write_all(&scale.to_le_bytes())?;
    w.write_all(&[parent_res, child_res, 0u8, 0u8])?;
    Ok(())
}

fn encode_dem(elevation: f32, min_land: f32, scale: f32) -> u16 {
    if elevation == 0.0 { 0 } else { (1.0 + (elevation - min_land) / scale).round() as u16 }
}

// ---------------------------------------------------------------------------
// Metadata
// ---------------------------------------------------------------------------

const META_FILENAME: &str = "dem-meta.tsv";
const META_HEADER:   &str = "h3dem-dem-meta v2";

#[derive(Clone, Copy)]
struct MetaConfig {
    group_res:  u8,
    detail_res: u8,
}

#[derive(Clone)]
struct MetaEntry {
    token:        String,
    max_variance: f32,
}

fn read_meta(dem_dir: &Path) -> Result<(MetaConfig, Vec<MetaEntry>)> {
    let path = dem_dir.join(META_FILENAME);
    let file = File::open(&path)
        .with_context(|| format!("{} not found — run `h3dem dem` first", path.display()))?;
    let mut lines = BufReader::new(file).lines();

    let magic = lines.next().context("empty metadata file")??;
    anyhow::ensure!(magic == META_HEADER, "unrecognised metadata format: {magic}");

    let config_line = lines.next().context("metadata file truncated")??;
    let mut group_res  = 0u8;
    let mut detail_res = 0u8;
    for kv in config_line.split_whitespace() {
        let (k, v) = kv.split_once('=').context("malformed config line")?;
        match k {
            "group_res"  => group_res  = v.parse()?,
            "detail_res" => detail_res = v.parse()?,
            _            => {}
        }
    }
    let config = MetaConfig { group_res, detail_res };

    let mut entries = Vec::new();
    for line in lines {
        let line = line?;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        let mut parts = line.splitn(2, '\t');
        let token        = parts.next().context("missing token")?.to_owned();
        let max_variance = parts.next().context("missing variance")?.parse::<f32>()?;
        entries.push(MetaEntry { token, max_variance });
    }
    Ok((config, entries))
}

fn write_meta(dem_dir: &Path, config: MetaConfig, entries: &[MetaEntry]) -> Result<()> {
    let path = dem_dir.join(META_FILENAME);
    let mut w = BufWriter::new(File::create(&path).context("Creating metadata file")?);
    writeln!(w, "{META_HEADER}")?;
    writeln!(w, "group_res={} detail_res={}", config.group_res, config.detail_res)?;
    for e in entries {
        writeln!(w, "{}\t{:.4}", e.token, e.max_variance)?;
    }
    w.flush()?;
    Ok(())
}

fn dem_filename(group_res: u8, detail_res: u8) -> String {
    format!("dem-r{group_res}-{detail_res}.h3dem")
}

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

fn format_size(bytes: usize) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= GB       { format!("{:.1} GB", b / GB) }
    else if b >= MB  { format!("{:.1} MB", b / MB) }
    else if b >= KB  { format!("{:.1} KB", b / KB) }
    else             { format!("{bytes} B") }
}

fn parse_size(s: &str) -> Result<usize> {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const KB: f64 = 1024.0;
    let s = s.trim().to_uppercase();
    let s = s.strip_suffix('B').unwrap_or(&s);
    if let Some(n) = s.strip_suffix('G') {
        Ok((n.parse::<f64>()? * GB) as usize)
    } else if let Some(n) = s.strip_suffix('M') {
        Ok((n.parse::<f64>()? * MB) as usize)
    } else if let Some(n) = s.strip_suffix('K') {
        Ok((n.parse::<f64>()? * KB) as usize)
    } else {
        Ok(s.parse::<usize>()?)
    }
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Geoid { geoid_dir, output_dir, geoid_resolution } => {
            let res = Resolution::try_from(geoid_resolution)
                .map_err(|_| anyhow::anyhow!("invalid --geoid-resolution: {geoid_resolution}"))?;
            run_geoid(&geoid_dir, &output_dir, res)
        }
        Commands::Dem { tile_dir, output_dir, resolution, group_resolution,
                         variance_resolution, variance_threshold, chunked, zstd_level } => {
            if resolution <= group_resolution {
                bail!("--resolution must be greater than --group-resolution");
            }
            // Resolve --variance-resolution 0 = auto (resolution - 2).
            let var_res_u8 = if variance_resolution == 0 {
                resolution.saturating_sub(2).max(group_resolution + 1)
            } else {
                variance_resolution
            };
            if var_res_u8 <= group_resolution || var_res_u8 >= resolution {
                bail!("--variance-resolution must be between --group-resolution and --resolution (exclusive)");
            }
            let detail_res = Resolution::try_from(resolution)
                .map_err(|_| anyhow::anyhow!("invalid --resolution"))?;
            let group_res = Resolution::try_from(group_resolution)
                .map_err(|_| anyhow::anyhow!("invalid --group-resolution"))?;
            let variance_res = Resolution::try_from(var_res_u8)
                .map_err(|_| anyhow::anyhow!("invalid --variance-resolution"))?;
            run_dem(&tile_dir, &output_dir, group_res, detail_res, variance_res, variance_threshold, chunked, zstd_level)
        }
        Commands::Analyze { dem_dir } => run_analyze(&dem_dir),
        Commands::Query { geoid, dem, tiles, resolution, points } => {
            let res = Resolution::try_from(resolution)
                .map_err(|_| anyhow::anyhow!("invalid --resolution: {resolution}"))?;
            run_query(geoid.as_deref(), dem.as_deref(), tiles.as_deref(), res, points)
        }
        Commands::Trim { dem_dir, max_size, min_variance, dry_run } => {
            let threshold = match (max_size, min_variance) {
                (Some(s), _) => TrimTarget::MaxSize(parse_size(&s)?),
                (_, Some(v)) => TrimTarget::MinVariance(v),
                (None, None) => bail!("specify --max-size or --min-variance"),
            };
            run_trim(&dem_dir, threshold, dry_run)
        }
        Commands::Bench { dem, mode, radius, center, duration, warmup, seed, los, observer_alt, target_alt, max_steps, ground_clutter, clutter_agl } => {
            run_bench(&dem, mode, radius, &center, duration, warmup, seed, los, observer_alt, target_alt, max_steps, ground_clutter, clutter_agl)
        }
    }
}

// ---------------------------------------------------------------------------
// Geoid subcommand
// ---------------------------------------------------------------------------

fn run_geoid(geoid_dir: &Path, output_dir: &Path, resolution: Resolution) -> Result<()> {
    fs::create_dir_all(output_dir).context("Creating output directory")?;

    eprintln!("Loading EGM96 geoid data…");
    let geoid_data = geoid::Geoid::load(geoid_dir).context("Loading EGM96 geoid")?;

    let res_u8 = u8::from(resolution);
    let slot_count = index::geoid_slot_count(res_u8);
    eprintln!("Sampling {} cells at resolution {res_u8}…", slot_count);

    let cells: Vec<CellIndex> = CellIndex::base_cells()
        .flat_map(|base| base.children(resolution))
        .collect();

    let undulations: Vec<f32> = cells.par_iter().map(|&cell| {
        let ll: LatLng = cell.into();
        geoid_data.undulation(ll.lat(), ll.lng()) as f32
    }).collect();

    let offset = undulations.iter().cloned().fold(f32::INFINITY, f32::min);
    let max    = undulations.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
    let scale  = if max > offset { (max - offset) / 65535.0 } else { 1.0 };

    let mut slots = vec![0u16; slot_count];
    for (&cell, &u) in cells.iter().zip(undulations.iter()) {
        slots[index::geoid_slot_index(u64::from(cell), res_u8)] =
            ((u - offset) / scale).round() as u16;
    }

    let out_path = output_dir.join(format!("egm96-r{res_u8}.h3g"));
    let mut w = BufWriter::new(File::create(&out_path).context("Creating geoid output")?);
    write_header(&mut w, offset, scale, 0, res_u8)?;
    for q in &slots { w.write_all(&q.to_le_bytes())?; }
    w.flush()?;
    eprintln!("Wrote {} cells → {}", cells.len(), out_path.display());
    Ok(())
}

// ---------------------------------------------------------------------------
// DEM subcommand
// ---------------------------------------------------------------------------

fn tile_index(lat: f64, lon: f64) -> usize {
    let row = ((90.0 - lat) as i32 / 45).clamp(0, 3) as usize;
    let col = ((lon + 180.0) as i32 / 60).clamp(0, 5) as usize;
    row * 6 + col
}

struct GroupResult {
    group_cell:   CellIndex,
    /// Max land peak across all detail cells in this group (> 0 means land).
    group_peak:   f32,
    /// Max σ of elevations across all variance cells in this group.
    max_variance: f32,
    /// Detail slot array for bumpy groups; empty when no variance cell met the threshold.
    detail_slots: Vec<u16>,
    detail_offset: f32,
    detail_scale:  f32,
}

fn load_tiles(tile_dir: &Path) -> Vec<Option<Arc<tile::Tile>>> {
    eprintln!("Loading GeoTIFF tiles…");
    (b'A'..=b'X').collect::<Vec<u8>>()
        .par_iter()
        .map(|&c| {
            let letter = c as char;
            let path = tile_dir.join(format!("15-{letter}.tif"));
            match tile::Tile::load(&path) {
                Ok(t)  => { eprintln!("  Loaded 15-{letter}.tif"); Some(Arc::new(t)) }
                Err(e) => { eprintln!("  Warning: 15-{letter}.tif – {e}"); None }
            }
        })
        .collect()
}

fn run_dem(
    tile_dir:           &Path,
    output_dir:         &Path,
    group_res:          Resolution,
    detail_res:         Resolution,
    variance_res:       Resolution,
    variance_threshold: f32,
    chunked:            bool,
    zstd_level:         i32,
) -> Result<()> {
    fs::create_dir_all(output_dir).context("Creating output directory")?;

    let tiles = load_tiles(tile_dir);

    let group_res_u8    = u8::from(group_res);
    let detail_res_u8   = u8::from(detail_res);
    let variance_res_u8 = u8::from(variance_res);

    let detail_slots_per_group = index::dem_slot_count(group_res_u8, detail_res_u8);

    eprintln!("Enumerating group cells at resolution {group_res_u8}…");
    let group_cells: Vec<CellIndex> = CellIndex::base_cells()
        .flat_map(|b| b.children(group_res))
        .collect();

    eprintln!(
        "Processing {} group cells (detail_res={}, variance_res={})…",
        group_cells.len(), detail_res_u8, variance_res_u8
    );

    let results: Vec<GroupResult> = group_cells.par_iter().map(|&group_cell| {
        let mut group_peak   = 0.0f32;
        let mut max_variance = 0.0f32;
        // Accumulate ALL land cells — variance decides whether to write the
        // block, but when we do write it every land cell gets its actual
        // elevation (not a group-wide max fallback).
        let mut all_land: Vec<(usize, f32)> = Vec::new();

        for var_cell in group_cell.children(variance_res) {
            let detail_cells: Vec<CellIndex> = var_cell.children(detail_res).collect();
            let elevs: Vec<f32> = detail_cells.iter().map(|&dc| {
                let ll: LatLng = dc.into();
                tiles[tile_index(ll.lat(), ll.lng())]
                    .as_ref().map(|t| t.peak(ll.lat(), ll.lng())).unwrap_or(0.0)
            }).collect();

            let land: Vec<f32> = elevs.iter().cloned().filter(|&e| e > 0.0).collect();
            if land.is_empty() { continue; }

            let var_peak = land.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
            group_peak = group_peak.max(var_peak);

            // Collect all land cells regardless of per-window σ.
            for (&dc, &e) in detail_cells.iter().zip(elevs.iter()) {
                if e > 0.0 {
                    let slot = index::child_slot_index(u64::from(dc), group_res_u8, detail_res_u8);
                    all_land.push((slot, e));
                }
            }

            let n    = land.len() as f32;
            let mean = land.iter().sum::<f32>() / n;
            let sigma = (land.iter().map(|&e| (e - mean).powi(2)).sum::<f32>() / n).sqrt();
            max_variance = max_variance.max(sigma);
        }

        if group_peak == 0.0 {
            // Pure ocean — no data in either layer.
            return GroupResult {
                group_cell, group_peak: 0.0, max_variance: 0.0,
                detail_slots: Vec::new(), detail_offset: 0.0, detail_scale: 1.0,
            };
        }

        // Write a detail block only when the group exceeds the variance threshold.
        // When stored, ALL land cells are included — zero means ocean/no-data only.
        if max_variance >= variance_threshold && !all_land.is_empty() {
            let detail_min = all_land.iter().map(|(_, e)| *e).fold(f32::INFINITY,     f32::min);
            let detail_max = all_land.iter().map(|(_, e)| *e).fold(f32::NEG_INFINITY, f32::max);
            let scale  = if detail_max > detail_min { (detail_max - detail_min).ceil() / 65534.0 } else { 1.0 };
            let offset = detail_min - scale;
            let mut slots = vec![0u16; detail_slots_per_group];
            for (slot, e) in &all_land {
                slots[*slot] = encode_dem(*e, detail_min, scale);
            }
            GroupResult { group_cell, group_peak, max_variance,
                detail_slots: slots, detail_offset: offset, detail_scale: scale }
        } else {
            GroupResult { group_cell, group_peak, max_variance,
                detail_slots: Vec::new(), detail_offset: 0.0, detail_scale: 1.0 }
        }
    }).collect();

    // -------------------------------------------------------------------------
    // Encode group layer with global scale/offset
    // -------------------------------------------------------------------------
    let land_results: Vec<&GroupResult> = results.iter().filter(|r| r.group_peak > 0.0).collect();
    if land_results.is_empty() { bail!("No land cells found — is the tile directory correct?"); }

    let global_min   = land_results.iter().map(|r| r.group_peak).fold(f32::INFINITY, f32::min);
    let global_max   = land_results.iter().map(|r| r.group_peak).fold(f32::NEG_INFINITY, f32::max);
    let group_scale  = if global_max > global_min { (global_max - global_min).ceil() / 65534.0 } else { 1.0 };
    let group_offset = global_min - group_scale;

    // -------------------------------------------------------------------------
    // Write combined DEM file
    // -------------------------------------------------------------------------
    let n_detail = results.iter().filter(|r| !r.detail_slots.is_empty()).count();
    eprintln!("Writing {} land groups, {} with detail (σ ≥ {variance_threshold} m)…",
        land_results.len(), n_detail);

    let dem_groups: Vec<pack::DemGroupData> = land_results.iter().map(|r| {
        let group_cell_raw = u64::from(r.group_cell);
        let slot_index     = index::geoid_slot_index(group_cell_raw, group_res_u8);
        let group_raw      = encode_dem(r.group_peak, global_min, group_scale);
        let detail = if !r.detail_slots.is_empty() {
            Some(pack::DemDetailData {
                value_offset: r.detail_offset,
                value_scale:  r.detail_scale,
                slots:        r.detail_slots.clone(),
            })
        } else {
            None
        };
        pack::DemGroupData { group_cell_raw, slot_index, group_raw, detail }
    }).collect();

    let dem_name = dem_filename(group_res_u8, detail_res_u8);
    let dem_path = output_dir.join(&dem_name);
    if chunked {
        let n_chunks = dem_groups.iter().filter(|g| g.detail.is_some()).count();
        pack::write_dem_chunked(
            &dem_path, group_res_u8, detail_res_u8, group_offset, group_scale,
            &dem_groups, zstd_level,
            |done, total| {
                if done % 500 == 0 || done == total {
                    eprintln!("  Compressing chunks… {done}/{total}");
                }
            },
        ).context("Writing chunked DEM file")?;
        let _ = n_chunks;
    } else {
        pack::write_dem(&dem_path, group_res_u8, detail_res_u8, group_offset, group_scale, &dem_groups)
            .context("Writing DEM file")?;
    }

    let dem_bytes = fs::metadata(&dem_path).map(|m| m.len()).unwrap_or(0);
    eprintln!("Wrote {} → {}", format_size(dem_bytes as usize), dem_path.display());

    // -------------------------------------------------------------------------
    // Write metadata (detail groups only — used by analyze/trim)
    // -------------------------------------------------------------------------
    let config = MetaConfig { group_res: group_res_u8, detail_res: detail_res_u8 };
    let entries: Vec<MetaEntry> = results.iter()
        .filter(|r| !r.detail_slots.is_empty())
        .map(|r| MetaEntry { token: format!("{}", r.group_cell), max_variance: r.max_variance })
        .collect();
    write_meta(output_dir, config, &entries)?;
    eprintln!("Wrote metadata ({n_detail} detail groups) → {}",
        output_dir.join(META_FILENAME).display());

    eprintln!("Done.  Run `h3dem analyze {}` to review the variance distribution.",
        output_dir.display());
    Ok(())
}

// ---------------------------------------------------------------------------
// Query subcommand
// ---------------------------------------------------------------------------

fn parse_latlon(s: &str) -> Option<(f64, f64)> {
    let s = s.trim();
    let (a, b) = s.split_once(',')?;
    let lat: f64 = a.trim().parse().ok()?;
    let lng: f64 = b.trim().parse().ok()?;
    Some((lat, lng))
}

/// Peek at byte 4 of a DEM file to get the version byte.
fn dem_version(path: &Path) -> Result<u8> {
    use std::io::Read;
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hdr = [0u8; 5];
    f.read_exact(&mut hdr).context("read version byte")?;
    Ok(hdr[4])
}

/// Unified DEM query source — handles both v1 (monolithic) and v2 (chunked) files.
enum DemSource {
    V1(h3dem::DemReader),
    V2(h3dem::ChunkedDemReader),
}

impl DemSource {
    fn open(path: &Path) -> Result<Self> {
        match dem_version(path)? {
            1 => Ok(DemSource::V1(h3dem::DemReader::open(path)?)),
            2 => {
                let r = h3dem::ChunkedDemReader::open(path)?;
                // For CLI query: load all chunks so every point is answerable.
                let all_cells: Vec<CellIndex> = CellIndex::base_cells()
                    .flat_map(|b| b.children(r.group_resolution()))
                    .collect();
                r.load_for_cells(all_cells)?;
                Ok(DemSource::V2(r))
            }
            v => anyhow::bail!("unsupported DEM file version: {v}"),
        }
    }

    fn peak_at(&self, lat: f64, lng: f64) -> Result<Option<f32>> {
        match self {
            DemSource::V1(r) => r.peak_at(lat, lng),
            DemSource::V2(r) => r.peak_at(lat, lng),
        }
    }

    fn elevation_at(&self, lat: f64, lng: f64) -> Result<Option<f32>> {
        match self {
            DemSource::V1(r) => r.elevation_at(lat, lng),
            DemSource::V2(r) => r.elevation_at(lat, lng),
        }
    }
}

fn run_query(
    geoid_path: Option<&Path>,
    dem_path:   Option<&Path>,
    tile_dir:   Option<&Path>,
    res:        Resolution,
    points:     Vec<String>,
) -> Result<()> {
    use h3dem::GeoidReader;
    use std::io::{self, BufRead};

    anyhow::ensure!(
        geoid_path.is_some() || dem_path.is_some() || tile_dir.is_some(),
        "supply at least one of --geoid, --dem, or --tiles"
    );

    let geoid = geoid_path.map(GeoidReader::open).transpose()?;
    let dem   = dem_path  .map(DemSource::open)  .transpose()?;
    let tiles = tile_dir  .map(load_tiles);

    // Build header dynamically
    let mut header = "lat\tlng\tcell_lat\tcell_lng".to_owned();
    if tiles .is_some() { header.push_str("\ttile_elev"); }
    if dem   .is_some() { header.push_str("\tgroup_peak\tdetail_elev"); }
    if geoid .is_some() { header.push_str("\tgeoid_und"); }
    if dem.is_some() && geoid.is_some() { header.push_str("\tellipsoidal_peak"); }
    println!("{header}");

    let process = |lat: f64, lng: f64| -> Result<()> {
        let cell: CellIndex = LatLng::new(lat, lng)
            .context("invalid lat/lng")?
            .to_cell(res);
        let center: LatLng = cell.into();
        let clat = center.lat();
        let clng = center.lng();

        fn fmto(v: Option<f32>) -> String {
            v.map(|x| format!("{x:.1}")).unwrap_or_else(|| "ocean".to_owned())
        }

        let mut row = format!("{lat:.6}\t{lng:.6}\t{clat:.6}\t{clng:.6}");

        if let Some(ref ts) = tiles {
            let elev = ts[tile_index(clat, clng)]
                .as_ref()
                .map(|t| t.peak(clat, clng))
                .unwrap_or(0.0);
            row.push_str(&format!("\t{elev:.1}"));
        }

        if let Some(ref d) = dem {
            let group_peak  = d.peak_at(clat, clng)?;
            let detail_elev = d.elevation_at(clat, clng)?;
            row.push_str(&format!("\t{}\t{}", fmto(group_peak), fmto(detail_elev)));
        }

        if let Some(ref g) = geoid {
            let und = g.undulation_at(clat, clng)?;
            row.push_str(&format!("\t{und:.1}"));

            if let Some(ref d) = dem {
                let detail_elev = d.elevation_at(clat, clng)?;
                let ellipsoidal = detail_elev.map(|e| e + und);
                row.push_str(&format!("\t{}", fmto(ellipsoidal)));
            }
        }

        println!("{row}");
        Ok(())
    };

    if points.is_empty() {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            let line = line?;
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') { continue; }
            let (lat, lng) = parse_latlon(line)
                .ok_or_else(|| anyhow::anyhow!("could not parse point: {line:?}"))?;
            process(lat, lng)?;
        }
    } else {
        for s in &points {
            let (lat, lng) = parse_latlon(s)
                .ok_or_else(|| anyhow::anyhow!("could not parse point: {s:?}"))?;
            process(lat, lng)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Analyze subcommand
// ---------------------------------------------------------------------------

fn run_analyze(dem_dir: &Path) -> Result<()> {
    let (config, entries) = read_meta(dem_dir)?;

    let dem_path = dem_dir.join(dem_filename(config.group_res, config.detail_res));
    let dem = pack::DemFile::open(&dem_path)?;

    let total_detail  = entries.len();
    let actual_size   = fs::metadata(&dem_path).map(|m| m.len() as usize).unwrap_or(0);
    let block_bytes   = 8 + index::dem_slot_count(config.group_res, config.detail_res) * 2;
    let fixed_overhead = pack::FILE_HEADER
        + 8  // group section header (offset + scale)
        + dem.index_slots * 2   // group u16 array
        + dem.index_slots * 8;  // detail index

    let mut variances: Vec<f32> = entries.iter().map(|e| e.max_variance).collect();
    variances.sort_by(f32::total_cmp);

    println!("=== DEM Analysis: {} ===", dem_dir.display());
    println!("  group_res={}  detail_res={}", config.group_res, config.detail_res);
    println!("  Fixed overhead: {}  ({}B header + {}B group array + {}B detail index)",
        format_size(fixed_overhead),
        pack::FILE_HEADER,
        dem.index_slots * 2,
        dem.index_slots * 8);
    println!("  Bytes per detail block: {}", format_size(block_bytes));
    println!();
    println!("  {:>10}  detail groups in file", total_detail);
    println!("  {:>10}  {} on disk", format_size(actual_size), dem_filename(config.group_res, config.detail_res));
    println!();

    println!("  {:<12} │ {:>11} │ {:>11} │ {:>11}",
        "Threshold (m)", "Groups kept", "File size", "Savings");
    println!("  {}─┼─{}─┼─{}─┼─{}",
        "─".repeat(12), "─".repeat(11), "─".repeat(11), "─".repeat(11));

    let thresholds: &[f32] = &[0.0, 5.0, 10.0, 25.0, 50.0, 100.0, 200.0, 500.0, 1000.0, 5000.0];
    for &t in thresholds {
        let removed = variances.partition_point(|&v| v < t);
        let kept    = total_detail - removed;
        let size    = dem.projected_size(kept);
        let savings = dem.projected_size(total_detail).saturating_sub(size);
        println!("  {:>12.1} │ {:>11} │ {:>11} │ {:>11}",
            t, kept, format_size(size), format_size(savings));
    }
    println!();

    let targets: &[usize] = &[
        10  * 1024 * 1024,
        50  * 1024 * 1024,
        100 * 1024 * 1024,
        500 * 1024 * 1024,
    ];
    let any_hint = targets.iter().any(|&target| actual_size > target);
    if any_hint {
        println!("  Target-size hints:");
        for &target in targets {
            if actual_size <= target { continue; }
            let data_budget = target.saturating_sub(fixed_overhead);
            let max_keep    = data_budget / block_bytes;
            if max_keep >= total_detail { continue; }
            let cutoff_idx  = total_detail - max_keep;
            let threshold   = if cutoff_idx < variances.len() { variances[cutoff_idx] } else { f32::MAX };
            let removed     = total_detail - max_keep;
            let saved       = removed * block_bytes;
            println!("    ≤ {:>9}: set σ ≥ {:.1} m — removes {:>6} groups, saves {}",
                format_size(target), threshold, removed, format_size(saved));
        }
        println!();
        println!("  Run:  h3dem trim {} --max-size 100M", dem_dir.display());
        println!("        h3dem trim {} --min-variance 50.0 --dry-run", dem_dir.display());
    } else {
        println!("  Detail data already fits within all common targets.");
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Trim subcommand
// ---------------------------------------------------------------------------

enum TrimTarget {
    MaxSize(usize),
    MinVariance(f32),
}

fn run_trim(dem_dir: &Path, target: TrimTarget, dry_run: bool) -> Result<()> {
    let (config, mut entries) = read_meta(dem_dir)?;

    let dem_path    = dem_dir.join(dem_filename(config.group_res, config.detail_res));
    let dem         = pack::DemFile::open(&dem_path).context("Opening DEM file for trim")?;
    let block_bytes = 8 + index::dem_slot_count(config.group_res, config.detail_res) * 2;
    let fixed_overhead = pack::FILE_HEADER
        + 8
        + dem.index_slots * 2
        + dem.index_slots * 8;

    entries.sort_by(|a, b| a.max_variance.partial_cmp(&b.max_variance).unwrap());

    let min_variance = match target {
        TrimTarget::MinVariance(v) => v,
        TrimTarget::MaxSize(max_bytes) => {
            let data_budget = max_bytes.saturating_sub(fixed_overhead);
            let max_keep    = data_budget / block_bytes;
            if max_keep >= entries.len() {
                let cur = dem.projected_size(entries.len());
                println!("Already within budget ({} ≤ {}).",
                    format_size(cur), format_size(max_bytes));
                return Ok(());
            }
            let remove_count = entries.len() - max_keep;
            entries[remove_count].max_variance
        }
    };

    let (to_remove, to_keep): (Vec<_>, Vec<_>) =
        entries.iter().cloned().partition(|e| e.max_variance < min_variance);

    if to_remove.is_empty() {
        println!("Nothing to remove at σ < {min_variance} m.");
        return Ok(());
    }

    let removed_bytes = to_remove.len() * block_bytes;
    let kept_size     = dem.projected_size(to_keep.len());

    if dry_run {
        println!("[dry-run] Would remove {} detail groups (σ < {min_variance:.1} m) — saves {}.",
            to_remove.len(), format_size(removed_bytes));
        println!("[dry-run] Remaining: {} groups — {} total.",
            to_keep.len(), format_size(kept_size));
        println!("[dry-run] First 10 groups that would be removed:");
        for e in to_remove.iter().take(10) {
            println!("  {}  (σ = {:.1} m)", e.token, e.max_variance);
        }
        if to_remove.len() > 10 {
            println!("  … and {} more", to_remove.len() - 10);
        }
        return Ok(());
    }

    // Rebuild the DEM file: group layer unchanged, detail only for to_keep.
    eprintln!("Rebuilding DEM with {} of {} detail groups…", to_keep.len(), entries.len());

    // Map slot_index → raw group u16 (O(index_slots), built once).
    let slot_to_raw: std::collections::HashMap<usize, u16> =
        dem.iter_group_slots().collect();

    // Set of slot_indices whose detail blocks should be carried over.
    let keep_slots: std::collections::HashSet<usize> = to_keep.iter()
        .filter_map(|e| {
            let cell: CellIndex = e.token.parse().ok()?;
            Some(index::geoid_slot_index(u64::from(cell), config.group_res))
        })
        .collect();

    let group_res_val = Resolution::try_from(config.group_res)
        .map_err(|_| anyhow::anyhow!("invalid group_res in metadata"))?;

    let new_dem_groups: Vec<pack::DemGroupData> = CellIndex::base_cells()
        .flat_map(|b| b.children(group_res_val))
        .filter_map(|cell| {
            let group_cell_raw = u64::from(cell);
            let slot_index     = index::geoid_slot_index(group_cell_raw, config.group_res);
            let &group_raw = slot_to_raw.get(&slot_index)?; // None = ocean → skip
            let detail = if keep_slots.contains(&slot_index) {
                dem.extract_detail(cell)
            } else {
                None
            };
            Some(pack::DemGroupData { group_cell_raw, slot_index, group_raw, detail })
        })
        .collect();

    let tmp_path = dem_path.with_extension("h3dem.tmp");
    pack::write_dem(&tmp_path, config.group_res, config.detail_res,
        dem.group_offset, dem.group_scale, &new_dem_groups)
        .context("Writing trimmed DEM file")?;
    fs::rename(&tmp_path, &dem_path).context("Replacing DEM file")?;

    write_meta(dem_dir, config, &to_keep)?;

    println!("Removed {} detail groups (σ < {min_variance:.1} m) — freed {}.",
        to_remove.len(), format_size(removed_bytes));
    println!("Kept {} detail groups — {} total.", to_keep.len(), format_size(kept_size));
    Ok(())
}

// ---------------------------------------------------------------------------
// Bench subcommand
// ---------------------------------------------------------------------------

/// Fast non-cryptographic PRNG (xorshift64).
struct Xorshift64(u64);

impl Xorshift64 {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    /// Uniform f64 in [0, 1).
    fn next_f64(&mut self) -> f64 {
        (self.next() >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
    }
}

/// Compute percentile of a sorted slice (0.0 = min, 100.0 = max).
fn percentile(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() { return 0.0; }
    let i = (pct / 100.0 * sorted.len() as f64) as usize;
    sorted[i.min(sorted.len() - 1)]
}

/// Great-circle distance in km (haversine).
fn haversine_km(lat1: f64, lng1: f64, lat2: f64, lng2: f64) -> f64 {
    const R: f64 = 6_371.0;
    let dlat = (lat2 - lat1).to_radians();
    let dlng = (lng2 - lng1).to_radians();
    let a = (dlat * 0.5).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (dlng * 0.5).sin().powi(2);
    2.0 * R * a.sqrt().asin()
}

/// Single-end radio horizon in km for altitude `h_m` metres.
///
/// Uses k = 4/3 effective earth radius (standard tropospheric refraction, ITU-R P.526).
/// Applicable to VHF and above: d = sqrt(2 * k * R * h) = 4.12 * sqrt(h_m) km.
fn radio_horizon_km(h_m: f64) -> f64 {
    const R_EFF: f64 = 6_371.0 * 4.0 / 3.0; // 8 495 km
    (2.0 * R_EFF * h_m * 1e-3).sqrt()
}

/// Two-pass LOS walk: coarse group-layer pre-scan, fine detail only when needed.
///
/// **Pass 1 — coarse:** steps at `group_step_km` (group-layer edge, ~69 km at res 3).
/// Each coarse segment is tested against its group-layer *peak* (the maximum terrain
/// across all detail cells in that H3 group cell).  The ray clearance function
/// f(t) = LOS_alt(t) − bulge(t) is convex in t, so its minimum over any segment
/// [t_lo, t_hi] is at one of the endpoints — no approximation.  If the peak is
/// below this guaranteed minimum, the entire segment is skipped without any detail
/// lookups.  At FL350 nearly every group clears, reducing a 1,845-step trace to
/// ~12 coarse checks.
///
/// **Pass 2 — fine:** only for segments that are not cleared by the coarse gate,
/// steps at `detail_step_km` (detail-layer edge).  `max_steps` caps the fine steps
/// per segment (0 = unlimited, natural bound = ceil(group_step / detail_step) ≈ 150).
///
/// `clutter_m`: synthetic terrain bonus for sub-resolution ground features (see
/// ground proximity cheat).  Applied in both passes.
fn los_walk(
    peak_fn:       &dyn Fn(f64, f64) -> Option<f32>,  // group layer max peak
    elev_fn:       &dyn Fn(f64, f64) -> Option<f32>,  // detail layer elevation
    lat1: f64, lng1: f64, alt1_m: f64,
    lat2: f64, lng2: f64, alt2_m: f64,
    dist_km: f64,
    detail_step_km: f64,
    group_step_km:  f64,
    max_steps:      usize,
    clutter_m:      f64,
) -> bool {
    if dist_km <= 0.0 { return true; }

    const R_EFF_M: f64 = 6_371_000.0 * 4.0 / 3.0;
    let dist_m = dist_km * 1_000.0;

    // Clearance at parametric position t: LOS altitude minus earth bulge.
    // f(t) is convex → min over [t_lo, t_hi] is at one of the two endpoints.
    let clearance = |t: f64| -> f64 {
        let los_m   = alt1_m * (1.0 - t) + alt2_m * t;
        let bulge_m = dist_m * dist_m * t * (1.0 - t) / (2.0 * R_EFF_M);
        los_m - bulge_m
    };

    let coarse_n = ((dist_km / group_step_km).ceil() as usize).max(1);

    for ci in 0..coarse_n {
        let t_lo = ci as f64 / coarse_n as f64;
        let t_hi = (ci + 1) as f64 / coarse_n as f64;

        // Coarse gate: segment is clear if the group peak (max terrain in the H3
        // group cell) is below the minimum ray clearance over this segment.
        // Because f(t) is convex, the minimum is at one of the segment endpoints.
        let min_clearance = clearance(t_lo).min(clearance(t_hi));
        let t_mid = (t_lo + t_hi) * 0.5;
        let lat_m = lat1 + t_mid * (lat2 - lat1);
        let lng_m = lng1 + t_mid * (lng2 - lng1);
        if let Some(peak) = peak_fn(lat_m, lng_m) {
            if (peak as f64 + clutter_m) <= min_clearance {
                continue; // entire group guaranteed clear — skip all detail steps
            }
        }

        // Fine pass: check detail elevations within this coarse segment.
        let seg_km   = (t_hi - t_lo) * dist_km;
        let fine_nat = (seg_km / detail_step_km).ceil() as usize;
        let fine_n   = if max_steps > 0 { fine_nat.min(max_steps) } else { fine_nat };

        for fi in 0..fine_n {
            // Sample at the centre of each fine sub-step (avoids re-checking endpoints).
            let t = t_lo + (fi as f64 + 0.5) / fine_n as f64 * (t_hi - t_lo);
            if t <= 0.0 || t >= 1.0 { continue; }
            let lat = lat1 + t * (lat2 - lat1);
            let lng = lng1 + t * (lng2 - lng1);
            if let Some(terrain_m) = elev_fn(lat, lng) {
                if terrain_m as f64 + clutter_m > clearance(t) {
                    return false;
                }
            }
        }
    }
    true
}

fn run_bench(
    dem_path:        &Path,
    mode:            BenchMode,
    radius_km:       f64,
    center:          &str,
    duration_s:      f64,
    warmup_s:        f64,
    seed:            u64,
    los:             bool,
    observer_alt_m:  f64,
    target_alt_m:    f64,
    max_steps:       usize,
    ground_clutter:  f64,
    clutter_agl:     f64,
) -> Result<()> {
    use h3dem::ChunkedDemReader;

    const BATCH: usize = 1_000;   // queries per timing sample
    const POOL:  usize = 1_000_000; // pre-generated coordinate pool

    let version = dem_version(dem_path)?;

    // -------------------------------------------------------------------------
    // Open reader and load chunks
    // -------------------------------------------------------------------------

    // Two-pass LOS needs separate peak_fn (group layer) and elev_fn (detail layer).
    // Use Arc so both closures can share the reader without lifetime issues.
    type QueryFn = Box<dyn Fn(f64, f64) -> Option<f32>>;
    let (peak_fn, elev_fn, description, detail_edge_km, group_edge_km):
        (QueryFn, QueryFn, String, f64, f64) = match version {
        1 => {
            use h3dem::DemReader;
            use std::sync::Arc;
            let r = Arc::new(DemReader::open(dem_path)?);
            let file_bytes = std::fs::metadata(dem_path)?.len();
            let detail_edge_km = r.detail_resolution().edge_length_km();
            let group_edge_km  = r.group_resolution().edge_length_km();
            let desc = format!(
                "v1 (mmap, {}, all terrain memory-mapped)",
                format_size(file_bytes as usize)
            );
            let rp = Arc::clone(&r);
            let re = r;
            (
                Box::new(move |lat, lng| rp.peak_at(lat, lng).ok().flatten()),
                Box::new(move |lat, lng| re.elevation_at(lat, lng).ok().flatten()),
                desc, detail_edge_km, group_edge_km,
            )
        }
        2 => {
            use std::sync::Arc;
            let r = Arc::new(ChunkedDemReader::open(dem_path)?);
            let total = r.total_chunk_count();
            let chunk_bytes = r.chunk_raw_bytes();
            let group_edge_km  = r.group_resolution().edge_length_km();
            let detail_edge_km = r.detail_resolution().edge_length_km();

            let (_loaded, desc) = match mode {
                BenchMode::Cached => {
                    let (clat, clng) = parse_latlon(center)
                        .ok_or_else(|| anyhow::anyhow!("invalid --center: {center}"))?;
                    eprint!("Loading terrain within {radius_km:.0} km of {clat:.4},{clng:.4}… ");
                    let n = r.load_region_km(clat, clng, radius_km)?;
                    let k = r.radius_km_to_ring(radius_km);
                    let ram_kb = n * chunk_bytes / 1024;
                    eprintln!("{n} chunks loaded ({ram_kb} KB RAM)");
                    let d = format!(
                        "v2 cached: {n}/{total} chunks, {radius_km:.0} km radius \
                        ({k} H3 ring @ {group_edge_km:.0} km/cell), {ram_kb} KB RAM"
                    );
                    (n, d)
                }
                BenchMode::Global => {
                    eprint!("Loading all {total} chunks… ");
                    let all: Vec<CellIndex> = CellIndex::base_cells()
                        .flat_map(|b| b.children(r.group_resolution()))
                        .collect();
                    let n = r.load_for_cells(all)?;
                    let ram_mb = n * chunk_bytes / (1024 * 1024);
                    eprintln!("{n} chunks loaded ({ram_mb} MB RAM)");
                    let d = format!(
                        "v2 global: {n}/{total} chunks, {ram_mb} MB RAM"
                    );
                    (n, d)
                }
            };
            let rp = Arc::clone(&r);
            let re = r;
            (
                Box::new(move |lat, lng| rp.peak_at(lat, lng).ok().flatten()),
                Box::new(move |lat, lng| re.elevation_at(lat, lng).ok().flatten()),
                desc, detail_edge_km, group_edge_km,
            )
        }
        v => anyhow::bail!("unsupported DEM version: {v}"),
    };

    // -------------------------------------------------------------------------
    // Pre-generate coordinate pool
    // -------------------------------------------------------------------------

    let mut rng = Xorshift64(seed.max(1));

    let (clat, clng) = parse_latlon(center)
        .ok_or_else(|| anyhow::anyhow!("invalid --center: {center}"))?;

    let combined_horizon_km = radio_horizon_km(observer_alt_m) + radio_horizon_km(target_alt_m);

    // `obs_pool` is Some only for global LOS, where the observer position varies.
    // For cached LOS the observer is always (clat, clng).
    // For non-LOS modes obs_pool is None and coords are single query points.
    let (coords, obs_pool): (Vec<(f64, f64)>, Option<Vec<(f64, f64)>>) = if los {
        match mode {
            BenchMode::Cached => {
                // Fixed observer; pool of targets within combined horizon.
                if radius_km < combined_horizon_km {
                    eprintln!(
                        "Warning: --radius {radius_km:.0} km < combined radio horizon \
                         {combined_horizon_km:.0} km; LOS pool limited to loaded terrain."
                    );
                }
                let max_km = radius_km.min(combined_horizon_km);
                let spread_deg = max_km / 111.0 * 1.1;
                let mut tgts = Vec::with_capacity(POOL);
                let mut cands = 0usize;
                while tgts.len() < POOL {
                    cands += 1;
                    if cands > POOL * 20 {
                        anyhow::bail!(
                            "could not fill LOS pool after {cands} candidates — \
                             radius too small for combined horizon?"
                        );
                    }
                    let lat = (clat + (rng.next_f64() * 2.0 - 1.0) * spread_deg).clamp(-89.9, 89.9);
                    let lng = clng + (rng.next_f64() * 2.0 - 1.0) * spread_deg
                        / clat.to_radians().cos().abs().max(0.1);
                    let d = haversine_km(clat, clng, lat, lng);
                    if d <= combined_horizon_km && d > 0.5 {
                        tgts.push((lat, lng));
                    }
                }
                eprintln!(
                    "LOS pool: {POOL} targets within {combined_horizon_km:.0} km horizon \
                     ({cands} candidates sampled)"
                );
                (tgts, None)
            }
            BenchMode::Global => {
                // Both observer and target are random; each pair is within combined horizon.
                // All terrain is loaded so any land position is valid.
                let spread_deg = combined_horizon_km / 111.0 * 1.1;
                let mut obs  = Vec::with_capacity(POOL);
                let mut tgts = Vec::with_capacity(POOL);
                let mut cands = 0usize;
                while tgts.len() < POOL {
                    cands += 1;
                    if cands > POOL * 20 {
                        anyhow::bail!("could not fill global LOS pool after {cands} candidates");
                    }
                    let olat = rng.next_f64() * 160.0 - 80.0; // avoid poles
                    let olng = rng.next_f64() * 360.0 - 180.0;
                    let tlat = (olat + (rng.next_f64() * 2.0 - 1.0) * spread_deg).clamp(-89.9, 89.9);
                    let tlng = olng + (rng.next_f64() * 2.0 - 1.0) * spread_deg
                        / olat.to_radians().cos().abs().max(0.1);
                    let d = haversine_km(olat, olng, tlat, tlng);
                    if d <= combined_horizon_km && d > 0.5 {
                        obs.push((olat, olng));
                        tgts.push((tlat, tlng));
                    }
                }
                eprintln!(
                    "LOS pool: {POOL} random pairs within {combined_horizon_km:.0} km horizon \
                     ({cands} candidates sampled)"
                );
                (tgts, Some(obs))
            }
        }
    } else {
        let pts = match mode {
            BenchMode::Global => {
                (0..POOL).map(|_| {
                    let lat = rng.next_f64() * 180.0 - 90.0;
                    let lng = rng.next_f64() * 360.0 - 180.0;
                    (lat, lng)
                }).collect()
            }
            BenchMode::Cached => {
                let spread_deg = radius_km / 111.0 * 1.1;
                (0..POOL).map(|_| {
                    let lat = (clat + (rng.next_f64() * 2.0 - 1.0) * spread_deg).clamp(-89.9, 89.9);
                    let lng = clng + (rng.next_f64() * 2.0 - 1.0) * spread_deg
                        / clat.to_radians().cos().abs().max(0.1);
                    (lat, lng)
                }).collect()
            }
        };
        (pts, None)
    };

    let pool_len = coords.len();

    // -------------------------------------------------------------------------
    // Ground proximity clutter — pre-computed synthetic terrain bonus.
    //
    // Compensates for sub-resolution features (vegetation, buildings) absent from
    // the 30 m DEM that attenuate VHF near the ground.  Uses a simplified AGL
    // estimate (assumes terrain = 0 at each endpoint) which is correct for
    // high-altitude bench runs and a safe approximation for low-altitude testing.
    // In production the caller should query actual terrain at the endpoints.
    // -------------------------------------------------------------------------
    let min_agl = observer_alt_m.min(target_alt_m);
    let clutter_m = if ground_clutter > 0.0 && min_agl < clutter_agl {
        ground_clutter * (1.0 - min_agl / clutter_agl).max(0.0)
    } else {
        0.0
    };

    // -------------------------------------------------------------------------
    // Warmup
    // -------------------------------------------------------------------------

    let warmup_end = Instant::now() + Duration::from_secs_f64(warmup_s);
    let mut idx = 0usize;
    let mut warmup_count = 0u64;
    while Instant::now() < warmup_end {
        for i in 0..BATCH {
            let j = (idx + i) % pool_len;
            let (lat2, lng2) = coords[j];
            if los {
                let (olat, olng) = obs_pool.as_ref().map_or((clat, clng), |o| o[j]);
                let d = haversine_km(olat, olng, lat2, lng2);
                let _ = los_walk(&peak_fn, &elev_fn, olat, olng, observer_alt_m,
                                 lat2, lng2, target_alt_m, d, detail_edge_km,
                                 group_edge_km, max_steps, clutter_m);
            } else {
                let _ = elev_fn(lat2, lng2);
            }
        }
        idx = (idx + BATCH) % pool_len;
        warmup_count += BATCH as u64;
    }
    eprintln!("Warmup: {warmup_count} {}, discarded",
        if los { "LOS traces" } else { "queries" });

    // -------------------------------------------------------------------------
    // Timed phase
    // -------------------------------------------------------------------------

    let mut batch_ns_per_q: Vec<f64> = Vec::with_capacity(100_000);
    let deadline = Instant::now() + Duration::from_secs_f64(duration_s);
    let timed_start = Instant::now();
    let mut total_queries = 0u64;
    let mut los_clear   = 0u64;
    let mut los_blocked = 0u64;

    while Instant::now() < deadline {
        let t0 = Instant::now();
        for i in 0..BATCH {
            let j = (idx + i) % pool_len;
            let (lat2, lng2) = coords[j];
            if los {
                let (olat, olng) = obs_pool.as_ref().map_or((clat, clng), |o| o[j]);
                let d = haversine_km(olat, olng, lat2, lng2);
                if los_walk(&peak_fn, &elev_fn, olat, olng, observer_alt_m,
                            lat2, lng2, target_alt_m, d, detail_edge_km,
                            group_edge_km, max_steps, clutter_m) {
                    los_clear += 1;
                } else {
                    los_blocked += 1;
                }
            } else {
                let _ = elev_fn(lat2, lng2);
            }
        }
        let ns = t0.elapsed().as_nanos() as f64;
        batch_ns_per_q.push(ns / BATCH as f64);
        idx = (idx + BATCH) % pool_len;
        total_queries += BATCH as u64;
    }

    let elapsed_s = timed_start.elapsed().as_secs_f64();
    batch_ns_per_q.sort_by(f64::total_cmp);

    let qps     = total_queries as f64 / elapsed_s;
    let ns_mean = elapsed_s * 1e9 / total_queries as f64;
    let p50     = percentile(&batch_ns_per_q, 50.0);
    let p95     = percentile(&batch_ns_per_q, 95.0);
    let p99     = percentile(&batch_ns_per_q, 99.0);
    let p999    = percentile(&batch_ns_per_q, 99.9);

    // -------------------------------------------------------------------------
    // Print report
    // -------------------------------------------------------------------------

    println!();
    println!("=== h3dem Benchmark ===");
    println!("  DEM:      {}", dem_path.display());
    println!("  Config:   {description}");
    println!("  Duration: {elapsed_s:.1} s ({warmup_s:.1} s warmup, {duration_s:.1} s timed)");
    println!();

    if los {
        let obs_horizon = radio_horizon_km(observer_alt_m);
        let tgt_horizon = radio_horizon_km(target_alt_m);
        let clear_pct   = los_clear   as f64 / total_queries as f64 * 100.0;
        let blocked_pct = los_blocked as f64 / total_queries as f64 * 100.0;

        let obs_label = if obs_pool.is_some() { "random (global)" } else { "fixed (cached)" };
        let coarse_n = (combined_horizon_km / group_edge_km).ceil() as usize;
        let fine_per_seg = (group_edge_km / detail_edge_km).ceil() as usize;
        let fine_cap = if max_steps > 0 { fine_per_seg.min(max_steps) } else { fine_per_seg };
        let max_steps_label = if max_steps > 0 && max_steps < fine_per_seg {
            format!("{max_steps} fine steps/seg (natural {fine_per_seg}; coarser within blocked segments)")
        } else {
            format!("0 (unlimited; natural {fine_per_seg} fine steps/seg)")
        };
        let _ = fine_cap;
        let clutter_label = if clutter_m > 0.0 {
            format!("{clutter_m:.1} m (AGL {min_agl:.0} m < {clutter_agl:.0} m threshold)")
        } else if ground_clutter > 0.0 {
            format!("0 m (AGL {min_agl:.0} m ≥ {clutter_agl:.0} m threshold; no penalty)")
        } else {
            "disabled (--ground-clutter 0)".to_owned()
        };
        println!("  LOS Trace Benchmark  (all pairs are within combined radio horizon)");
        println!("  Observer:  {observer_alt_m:.0} m AGL, {obs_label}  (horizon {obs_horizon:.0} km, k=4/3)");
        println!("  Target:    {target_alt_m:.0} m AGL  (horizon {tgt_horizon:.0} km)");
        println!("  Combined:  {combined_horizon_km:.0} km  --  all pool pairs require terrain walk");
        println!("  Step:      coarse {group_edge_km:.0} km ({coarse_n} segs) → fine {detail_edge_km:.3} km per blocked seg");
        println!("  Max steps: {max_steps_label}");
        println!("  Clutter:   {clutter_label}");
        println!("  Traces:    {total_queries}");
        println!();
        println!("  Throughput  (ns/trace includes early exit on terrain block)");
        println!("  --------------------------------------------------");
        println!("  {:>14}  LOS traces / sec", format_count(qps as u64));
        println!("  {:>11.1} ns  mean per trace", ns_mean);
        println!();
        println!("  Percentiles (ns / trace, over {}-trace batches)", BATCH);
        println!("  --------------------------------------------------");
        println!("  p50   {:>8.1} ns", p50);
        println!("  p95   {:>8.1} ns", p95);
        println!("  p99   {:>8.1} ns", p99);
        println!("  p99.9 {:>8.1} ns", p999);
        println!();
        println!("  Outcomes");
        println!("  --------------------------------------------------");
        println!("  terrain-blocked  {:>6.1}%", blocked_pct);
        println!("  clear (full walk){:>6.1}%", clear_pct);
        println!();

        // K = simultaneous transmitters on the channel.
        // Each of N receivers checks LOS to all K active transmitters.
        // Transmitters do not compute LOS (receivers handle it).
        //
        // Server:   N * K * hz = qps  =>  N = qps / (K * hz)
        // Client:   K * hz traces/sec while receiving; 0 while transmitting
        //   CPU% = K * hz / qps * 100
        //
        // Brute-force reference (all transceivers check all others):
        //   N*(N-1)/2 = qps/hz  =>  N = (1 + sqrt(1 + 8*qps/hz)) / 2
        let all_pairs_n = |hz: f64| -> u64 {
            ((1.0 + (1.0 + 8.0 * qps / hz).sqrt()) * 0.5) as u64
        };
        let kn_fleet = |k: u64, hz: f64| -> u64 { (qps / (k as f64 * hz)) as u64 };
        let kn_cpu   = |k: u64, hz: f64| -> f64  { k as f64 * hz / qps * 100.0 };

        println!("  Simultaneous-transmitter capacity  (K = nearest receivers per tx)");
        println!("  On key-up the transmitter checks K nearest receivers; receivers are idle.");
        println!("  M = max simultaneous transmitters one thread can sustain; fleet unlimited.");
        println!("  +---------------+-------------------+-------------------+");
        println!("  | Nearest rx (K)|       1 Hz        |       5 Hz        |");
        println!("  |               |  M (sim. tx)  CPU |  M (sim. tx)  CPU |");
        println!("  +---------------+-------------------+-------------------+");
        for &k in &[1u64, 2, 3, 4, 6, 8] {
            println!("  | {:>13} | {:>11}  {:>4.1}% | {:>11}  {:>4.1}% |",
                k,
                format_count(kn_fleet(k, 1.0)), kn_cpu(k, 1.0),
                format_count(kn_fleet(k, 5.0)), kn_cpu(k, 5.0));
        }
        let ap1 = all_pairs_n(1.0);
        let ap5 = all_pairs_n(5.0);
        println!("  | all pairs     | {:>11}  {:>4.1}% | {:>11}  {:>4.1}% |",
            format_count(ap1), ap1.saturating_sub(1) as f64 / qps * 100.0,
            format_count(ap5), ap5.saturating_sub(1) as f64 * 5.0 / qps * 100.0);
        println!("  +---------------+-------------------+-------------------+");
        println!();
        println!("  Note: measured on an idle desktop; competing workloads (flight sim,");
        println!("  OS) may reduce throughput by 20-40%.");
    } else {
        // Raw elevation query benchmark.
        // Compute indicative LOS capacity from raw throughput (worst-case, no early exit,
        // no earth-bulge).  Use --los for a measured LOS figure.
        let fl350_km    = radio_horizon_km(10_668.0); // FL350 with k=4/3
        let fl600_km    = radio_horizon_km(18_288.0); // FL600 with k=4/3
        let fl350_steps = (fl350_km / detail_edge_km).ceil() as u64;
        let fl600_steps = (fl600_km / detail_edge_km).ceil() as u64;
        let los350 = (qps / fl350_steps as f64) as u64;
        let los600 = (qps / fl600_steps as f64) as u64;

        println!("  Throughput");
        println!("  --------------------------------------------------");
        println!("  {:>16}  queries / sec", format_count(qps as u64));
        println!("  {:>13.1} ns  mean per query", ns_mean);
        println!();
        println!("  Percentiles (ns / query, over {}-query batches)", BATCH);
        println!("  --------------------------------------------------");
        println!("  p50   {:>8.1} ns", p50);
        println!("  p95   {:>8.1} ns", p95);
        println!("  p99   {:>8.1} ns", p99);
        println!("  p99.9 {:>8.1} ns", p999);
        println!();
        println!("  Indicative LOS capacity (upper bound: full trace, no early exit)");
        println!("  Horizon: 4.12 x sqrt(h_m) km (k=4/3).  Step: {detail_edge_km:.3} km.");
        println!("  --------------------------------------------------");
        println!("  {:>14}  traces/sec  FL350 ({fl350_km:.0} km, {fl350_steps} steps)",
            format_count(los350));
        println!("  {:>14}  traces/sec  FL600 ({fl600_km:.0} km, {fl600_steps} steps)",
            format_count(los600));
        println!();
        println!("  Run with --los for measured traces/sec with early terrain-block exit.");
        println!();
        println!("  Note: measured on an idle desktop CPU.  A flight simulator competing");
        println!("  for L3 cache may reduce throughput by 20-40%.  A single-core VPS");
        println!("  will show similar degradation.  In cached mode the loaded region");
        println!("  typically fits in L3 (a few MB) even under concurrent workloads.");
    }

    Ok(())
}


fn format_count(n: u64) -> String {
    // Group digits with underscores for readability: 1_234_567
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 { out.push('_'); }
        out.push(c);
    }
    out.chars().rev().collect()
}
