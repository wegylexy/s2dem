use h3dem::{geoid, index, pack, tile};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use h3o::{CellIndex, LatLng, Resolution};
use rayon::prelude::*;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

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
                         variance_resolution, variance_threshold } => {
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
            run_dem(&tile_dir, &output_dir, group_res, detail_res, variance_res, variance_threshold)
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
        let slot_index = index::geoid_slot_index(u64::from(r.group_cell), group_res_u8);
        let group_raw  = encode_dem(r.group_peak, global_min, group_scale);
        let detail = if !r.detail_slots.is_empty() {
            Some(pack::DemDetailData {
                value_offset: r.detail_offset,
                value_scale:  r.detail_scale,
                slots:        r.detail_slots.clone(),
            })
        } else {
            None
        };
        pack::DemGroupData { slot_index, group_raw, detail }
    }).collect();

    let dem_name = dem_filename(group_res_u8, detail_res_u8);
    let dem_path = output_dir.join(&dem_name);
    pack::write_dem(&dem_path, group_res_u8, detail_res_u8, group_offset, group_scale, &dem_groups)
        .context("Writing DEM file")?;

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

fn run_query(
    geoid_path: Option<&Path>,
    dem_path:   Option<&Path>,
    tile_dir:   Option<&Path>,
    res:        Resolution,
    points:     Vec<String>,
) -> Result<()> {
    use h3dem::{DemReader, GeoidReader};
    use std::io::{self, BufRead};

    anyhow::ensure!(
        geoid_path.is_some() || dem_path.is_some() || tile_dir.is_some(),
        "supply at least one of --geoid, --dem, or --tiles"
    );

    let geoid = geoid_path.map(GeoidReader::open).transpose()?;
    let dem   = dem_path  .map(DemReader::open)  .transpose()?;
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
            let slot_index = index::geoid_slot_index(u64::from(cell), config.group_res);
            let &group_raw = slot_to_raw.get(&slot_index)?; // None = ocean → skip
            let detail = if keep_slots.contains(&slot_index) {
                dem.extract_detail(cell)
            } else {
                None
            };
            Some(pack::DemGroupData { slot_index, group_raw, detail })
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
