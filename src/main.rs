use h3dem::{geoid, index, tile};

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
        #[arg(long, default_value = "3")]
        geoid_resolution: u8,
    },

    /// Generate a coarse DEM (global) and fine DEM group files from GeoTIFF tiles.
    ///
    /// Expects tiles named 15-A.tif through 15-X.tif in TILE_DIR.
    ///
    /// Output in OUTPUT_DIR:
    ///   dem-coarse-h3r{C}.h3dem  — peak elevation at coarse_res (one global file)
    ///   {token}.h3dem            — fine sub-blocks per group_res cell (bumpy cells only)
    ///   dem-meta.tsv             — per-group variance + file metadata for analyse/trim
    ///
    /// Tip: run with --variance-threshold 0 to keep all land cells, then use
    /// `h3dem analyze` to find a suitable threshold, then `h3dem trim`.
    Dem {
        /// Directory containing 15-A.tif through 15-X.tif
        tile_dir: PathBuf,
        /// Output directory (created if absent)
        output_dir: PathBuf,
        /// H3 resolution of the coarse (peak-culling) layer
        #[arg(long, default_value = "6")]
        coarse_resolution: u8,
        /// H3 resolution of the fine (terrain-detail) layer
        #[arg(long, default_value = "9")]
        fine_resolution: u8,
        /// H3 resolution used to group fine DEM files (≤ coarse_resolution)
        #[arg(long, default_value = "3")]
        group_resolution: u8,
        /// Elevation standard deviation threshold (metres) above which a coarse
        /// cell gets fine detail. Use 0 to keep all non-ocean cells.
        #[arg(long, default_value = "50.0")]
        variance_threshold: f32,
    },

    /// Print a variance-vs-size analysis report for the fine DEM group files.
    ///
    /// Shows how total file size changes at each variance threshold, and
    /// suggests trim thresholds to hit common size targets.
    Analyze {
        /// Directory containing dem-meta.tsv and .h3dem files
        dem_dir: PathBuf,
    },

    /// Remove fine DEM group files to meet a target total size.
    ///
    /// Files with the lowest maximum variance are removed first (they contribute
    /// the least unique terrain detail).  Updates dem-meta.tsv to reflect what
    /// remains on disk.
    Trim {
        /// Directory containing dem-meta.tsv and .h3dem files
        dem_dir: PathBuf,
        /// Target total fine DEM size (e.g. 500M, 1.5G, 800000000).
        /// Conflicts with --min-variance.
        #[arg(long, conflicts_with = "min_variance")]
        max_size: Option<String>,
        /// Remove all fine files whose max variance is below this threshold (metres).
        /// Conflicts with --max-size.
        #[arg(long)]
        min_variance: Option<f32>,
        /// Show what would be removed without actually deleting files.
        #[arg(long)]
        dry_run: bool,
    },
}

// ---------------------------------------------------------------------------
// Binary format (12-byte little-endian header + u16 slot array)
//
//  [0..4]   f32  value_offset   metres; value = offset + scale × raw_u16
//                               DEM: raw=0 is ocean / no-fine-data sentinel
//  [4..8]   f32  value_scale    metres per u16 step
//  [8]      u8   parent_res     0 for global files; group_res for fine files
//  [9]      u8   child_res      H3 resolution of stored cells
//  [10..12] u16  padding (zero)
//  [12..]   u16  slot array
//
// DEM encoding (raw=0 reserved as sentinel):
//   ocean / no-data → raw = 0
//   land   → raw = 1 + round((elev − min_land) / scale)
//   header offset = min_land − scale  (so raw=1 decodes to min_land)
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
const META_HEADER: &str = "h3dem-dem-meta v1";

#[derive(Clone, Copy)]
struct MetaConfig {
    coarse_res: u8,
    fine_res:   u8,
    group_res:  u8,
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

    // Line 1: magic
    let magic = lines.next().context("empty metadata file")??;
    anyhow::ensure!(magic == META_HEADER, "unrecognised metadata format: {magic}");

    // Line 2: config key=value pairs
    let config_line = lines.next().context("metadata file truncated")??;
    let mut coarse_res = 0u8;
    let mut fine_res   = 0u8;
    let mut group_res  = 0u8;
    for kv in config_line.split_whitespace() {
        let (k, v) = kv.split_once('=').context("malformed config line")?;
        match k {
            "coarse_res" => coarse_res = v.parse()?,
            "fine_res"   => fine_res   = v.parse()?,
            "group_res"  => group_res  = v.parse()?,
            _            => {}
        }
    }
    let config = MetaConfig { coarse_res, fine_res, group_res };

    // Remaining lines: entries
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
    writeln!(w, "coarse_res={} fine_res={} group_res={}",
        config.coarse_res, config.fine_res, config.group_res)?;
    for e in entries {
        writeln!(w, "{}\t{:.4}", e.token, e.max_variance)?;
    }
    w.flush()?;
    Ok(())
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
    // strip trailing B (MB, GB, KB → M, G, K)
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
        Commands::Dem {
            tile_dir, output_dir,
            coarse_resolution, fine_resolution, group_resolution,
            variance_threshold,
        } => {
            if fine_resolution <= coarse_resolution {
                bail!("--fine-resolution must be greater than --coarse-resolution");
            }
            if group_resolution > coarse_resolution {
                bail!("--group-resolution must be ≤ --coarse-resolution");
            }
            let coarse_res = Resolution::try_from(coarse_resolution)
                .map_err(|_| anyhow::anyhow!("invalid --coarse-resolution"))?;
            let fine_res = Resolution::try_from(fine_resolution)
                .map_err(|_| anyhow::anyhow!("invalid --fine-resolution"))?;
            let group_res = Resolution::try_from(group_resolution)
                .map_err(|_| anyhow::anyhow!("invalid --group-resolution"))?;
            run_dem(&tile_dir, &output_dir, coarse_res, fine_res, group_res, variance_threshold)
        }
        Commands::Analyze { dem_dir } => run_analyze(&dem_dir),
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

    let out_path = output_dir.join(format!("egm96-h3r{res_u8}.h3g"));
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
    coarse_peaks: Vec<(CellIndex, f32)>,
    /// Maximum σ across all bumpy coarse cells within this group.
    /// 0.0 when no coarse cell met the variance threshold.
    max_variance: f32,
    /// Fine DEM slot array (len = dem_slot_count(group_res, fine_res)).
    /// Empty when no coarse cell was bumpy.
    fine_slots:   Vec<u16>,
    fine_offset:  f32,
    fine_scale:   f32,
}

fn run_dem(
    tile_dir: &Path,
    output_dir: &Path,
    coarse_res: Resolution,
    fine_res: Resolution,
    group_res: Resolution,
    variance_threshold: f32,
) -> Result<()> {
    fs::create_dir_all(output_dir).context("Creating output directory")?;

    eprintln!("Loading GeoTIFF tiles…");
    let tiles: Vec<Option<Arc<tile::Tile>>> = (b'A'..=b'X').collect::<Vec<u8>>()
        .par_iter()
        .map(|&c| {
            let letter = c as char;
            let path = tile_dir.join(format!("15-{letter}.tif"));
            match tile::Tile::load(&path) {
                Ok(t)  => { eprintln!("  Loaded 15-{letter}.tif"); Some(Arc::new(t)) }
                Err(e) => { eprintln!("  Warning: 15-{letter}.tif – {e}"); None }
            }
        })
        .collect();

    let coarse_res_u8 = u8::from(coarse_res);
    let fine_res_u8   = u8::from(fine_res);
    let group_res_u8  = u8::from(group_res);
    let fine_slots_per_group = index::dem_slot_count(group_res_u8, fine_res_u8);

    eprintln!("Enumerating group cells at resolution {group_res_u8}…");
    let group_cells: Vec<CellIndex> = CellIndex::base_cells()
        .flat_map(|b| b.children(group_res))
        .collect();

    eprintln!("Processing {} group cells…", group_cells.len());

    let results: Vec<GroupResult> = group_cells.par_iter().map(|&group_cell| {
        let coarse_cells: Vec<CellIndex> = group_cell.children(coarse_res).collect();

        let mut coarse_peaks = Vec::new();
        let mut fine_slots   = vec![0u16; fine_slots_per_group];
        let mut fine_min     = f32::INFINITY;
        let mut fine_max     = f32::NEG_INFINITY;
        let mut bumpy_fines: Vec<(CellIndex, f32)> = Vec::new();
        let mut max_variance = 0.0f32;

        for coarse_cell in coarse_cells {
            let fine_cells: Vec<CellIndex> = coarse_cell.children(fine_res).collect();
            let elevs: Vec<f32> = fine_cells.iter().map(|&fc| {
                let ll: LatLng = fc.into();
                tiles[tile_index(ll.lat(), ll.lng())]
                    .as_ref().map(|t| t.peak(ll.lat(), ll.lng())).unwrap_or(0.0)
            }).collect();

            let land: Vec<f32> = elevs.iter().cloned().filter(|&e| e > 0.0).collect();
            if land.is_empty() { continue; }

            let peak = land.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
            coarse_peaks.push((coarse_cell, peak));

            let n    = land.len() as f32;
            let mean = land.iter().sum::<f32>() / n;
            let sigma = (land.iter().map(|&e| (e - mean).powi(2)).sum::<f32>() / n).sqrt();

            if sigma >= variance_threshold {
                max_variance = max_variance.max(sigma);
                for (&fc, &e) in fine_cells.iter().zip(elevs.iter()) {
                    if e > 0.0 {
                        fine_min = fine_min.min(e);
                        fine_max = fine_max.max(e);
                        bumpy_fines.push((fc, e));
                    }
                }
            }
        }

        if !bumpy_fines.is_empty() {
            let scale  = if fine_max > fine_min { (fine_max - fine_min).ceil() / 65534.0 } else { 1.0 };
            let offset = fine_min - scale;
            for (fc, e) in &bumpy_fines {
                let slot = index::child_slot_index(u64::from(*fc), group_res_u8, fine_res_u8);
                fine_slots[slot] = encode_dem(*e, fine_min, scale);
            }
            GroupResult { group_cell, coarse_peaks, max_variance,
                fine_slots, fine_offset: offset, fine_scale: scale }
        } else {
            GroupResult { group_cell, coarse_peaks, max_variance: 0.0,
                fine_slots: Vec::new(), fine_offset: 0.0, fine_scale: 1.0 }
        }
    }).collect();

    // -------------------------------------------------------------------------
    // Write coarse DEM file
    // -------------------------------------------------------------------------
    let land_peaks: Vec<f32> = results.iter()
        .flat_map(|r| r.coarse_peaks.iter().map(|&(_, p)| p))
        .collect();
    if land_peaks.is_empty() { bail!("No land cells found — is the tile directory correct?"); }

    let global_min    = land_peaks.iter().cloned().fold(f32::INFINITY, f32::min);
    let global_max    = land_peaks.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
    let coarse_scale  = if global_max > global_min { (global_max - global_min).ceil() / 65534.0 } else { 1.0 };
    let coarse_offset = global_min - coarse_scale;

    let coarse_slot_count = index::geoid_slot_count(coarse_res_u8);
    let mut coarse_slots  = vec![0u16; coarse_slot_count];
    for r in &results {
        for &(cc, peak) in &r.coarse_peaks {
            let s = index::geoid_slot_index(u64::from(cc), coarse_res_u8);
            coarse_slots[s] = encode_dem(peak, global_min, coarse_scale);
        }
    }

    let coarse_path = output_dir.join(format!("dem-coarse-h3r{coarse_res_u8}.h3dem"));
    {
        let mut w = BufWriter::new(File::create(&coarse_path).context("Creating coarse DEM")?);
        write_header(&mut w, coarse_offset, coarse_scale, 0, coarse_res_u8)?;
        for &q in &coarse_slots { w.write_all(&q.to_le_bytes())?; }
        w.flush()?;
    }
    eprintln!("Wrote coarse DEM ({} land cells) → {}", land_peaks.len(), coarse_path.display());

    // -------------------------------------------------------------------------
    // Write fine DEM group files
    // -------------------------------------------------------------------------
    let n_fine = results.iter().filter(|r| !r.fine_slots.is_empty()).count();
    eprintln!("Writing {n_fine} fine group files (σ ≥ {variance_threshold} m)…");

    results.par_iter().for_each(|r| {
        if r.fine_slots.is_empty() { return; }
        let token = format!("{}", r.group_cell);
        let path  = output_dir.join(format!("{token}.h3dem"));
        let file  = match File::create(&path) {
            Ok(f) => f, Err(e) => { eprintln!("Error {token}.h3dem: {e}"); return; }
        };
        let mut w = BufWriter::new(file);
        let _ = write_header(&mut w, r.fine_offset, r.fine_scale, group_res_u8, fine_res_u8);
        for &q in &r.fine_slots { let _ = w.write_all(&q.to_le_bytes()); }
    });

    // -------------------------------------------------------------------------
    // Write metadata
    // -------------------------------------------------------------------------
    let config = MetaConfig { coarse_res: coarse_res_u8, fine_res: fine_res_u8, group_res: group_res_u8 };
    let entries: Vec<MetaEntry> = results.iter()
        .filter(|r| !r.fine_slots.is_empty())
        .map(|r| MetaEntry { token: format!("{}", r.group_cell), max_variance: r.max_variance })
        .collect();
    write_meta(output_dir, config, &entries)?;
    eprintln!("Wrote metadata ({n_fine} fine groups) → {}", output_dir.join(META_FILENAME).display());

    eprintln!("Done.  Run `h3dem analyze {}` to review the variance distribution.",
        output_dir.display());
    Ok(())
}

// ---------------------------------------------------------------------------
// Analyze subcommand
// ---------------------------------------------------------------------------

fn run_analyze(dem_dir: &Path) -> Result<()> {
    let (config, entries) = read_meta(dem_dir)?;

    let file_bytes   = 12 + index::dem_slot_count(config.group_res, config.fine_res) * 2;
    let total_groups = entries.len();
    let total_fine   = total_groups * file_bytes;

    // Coarse file size (from disk).
    let coarse_name = format!("dem-coarse-h3r{}.h3dem", config.coarse_res);
    let coarse_size = fs::metadata(dem_dir.join(&coarse_name))
        .map(|m| m.len() as usize)
        .unwrap_or_else(|_| {
            // fallback: compute from slot count
            12 + index::geoid_slot_count(config.coarse_res) * 2
        });

    // Sort variances ascending — used to compute cumulative kept-files counts.
    let mut variances: Vec<f32> = entries.iter().map(|e| e.max_variance).collect();
    variances.sort_by(f32::total_cmp);

    println!("=== DEM Analysis: {} ===", dem_dir.display());
    println!("  coarse_res={}  fine_res={}  group_res={}",
        config.coarse_res, config.fine_res, config.group_res);
    println!("  Bytes per fine group file: {}", format_size(file_bytes));
    println!();
    println!("  {:>10}  fine group files on disk", total_groups);
    println!("  {:>10}  total fine data", format_size(total_fine));
    println!("  {:>10}  coarse DEM file ({})", format_size(coarse_size), coarse_name);
    println!("  {:>10}  total DEM", format_size(total_fine + coarse_size));
    println!();

    // Table header
    println!("  {:<12} │ {:>11} │ {:>11} │ {:>11} │ {:>11}",
        "Threshold (m)", "Groups kept", "Fine size", "Total DEM", "Savings");
    println!("  {}─┼─{}─┼─{}─┼─{}─┼─{}",
        "─".repeat(12), "─".repeat(11), "─".repeat(11), "─".repeat(11), "─".repeat(11));

    let thresholds: &[f32] = &[0.0, 5.0, 10.0, 25.0, 50.0, 100.0, 200.0, 500.0, 1000.0, 5000.0];
    for &t in thresholds {
        // Number of groups with max_variance >= t (binary search on sorted asc list).
        let removed = variances.partition_point(|&v| v < t);
        let kept    = total_groups - removed;
        let fine    = kept * file_bytes;
        let total   = fine + coarse_size;
        let savings = total_fine.saturating_sub(fine);
        println!("  {:>12.1} │ {:>11} │ {:>11} │ {:>11} │ {:>11}",
            t, kept, format_size(fine), format_size(total), format_size(savings));
    }
    println!();

    // Target-size hints
    let targets: &[usize] = &[
        50 * 1024 * 1024,
        100 * 1024 * 1024,
        200 * 1024 * 1024,
        500 * 1024 * 1024,
        1024 * 1024 * 1024,
    ];
    let any_hint = targets.iter().any(|&target| total_fine > target);
    if any_hint {
        println!("  Target-size hints (fine data only):");
        for &target in targets {
            if total_fine <= target { continue; }
            let max_keep  = target / file_bytes;
            if max_keep >= total_groups { continue; }
            // Threshold = variance of the (total_groups - max_keep)'th smallest file.
            let cutoff_idx = total_groups - max_keep;
            let threshold  = if cutoff_idx < variances.len() { variances[cutoff_idx] } else { f32::MAX };
            let removed    = total_groups - max_keep;
            let saved      = removed * file_bytes;
            println!("    ≤ {:>9}: set σ ≥ {:.1} m — removes {:>5} files, saves {}",
                format_size(target), threshold, removed, format_size(saved));
        }
        println!();
        println!("  Run:  h3dem trim {} --max-size 500M", dem_dir.display());
        println!("        h3dem trim {} --min-variance 50.0 --dry-run", dem_dir.display());
    } else {
        println!("  Fine data already fits within all common targets.");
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
    let file_bytes = 12 + index::dem_slot_count(config.group_res, config.fine_res) * 2;

    // Sort ascending by variance — we remove the lowest-variance files first.
    entries.sort_by(|a, b| a.max_variance.partial_cmp(&b.max_variance).unwrap());

    // Determine the minimum variance threshold to apply.
    let min_variance = match target {
        TrimTarget::MinVariance(v) => v,
        TrimTarget::MaxSize(max_bytes) => {
            let max_keep = max_bytes / file_bytes;
            if max_keep >= entries.len() {
                println!("Already within budget ({} ≤ {}).",
                    format_size(entries.len() * file_bytes),
                    format_size(max_bytes));
                return Ok(());
            }
            // Remove the (len - max_keep) lowest-variance entries.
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

    let removed_bytes = to_remove.len() * file_bytes;
    let kept_bytes    = to_keep.len() * file_bytes;

    if dry_run {
        println!("[dry-run] Would remove {} files (σ < {min_variance:.1} m) — saves {}.",
            to_remove.len(), format_size(removed_bytes));
        println!("[dry-run] Would keep {} files — {} remaining.",
            to_keep.len(), format_size(kept_bytes));
        println!("[dry-run] First 10 files that would be removed:");
        for e in to_remove.iter().take(10) {
            println!("  {}.h3dem  (σ = {:.1} m)", e.token, e.max_variance);
        }
        if to_remove.len() > 10 {
            println!("  … and {} more", to_remove.len() - 10);
        }
        return Ok(());
    }

    // Actually delete files.
    let mut deleted = 0usize;
    let mut errors  = 0usize;
    for e in &to_remove {
        let path = dem_dir.join(format!("{}.h3dem", e.token));
        match fs::remove_file(&path) {
            Ok(()) => deleted += 1,
            Err(err) => {
                eprintln!("Warning: could not delete {}: {err}", path.display());
                errors += 1;
            }
        }
    }

    // Update metadata.
    write_meta(dem_dir, config, &to_keep)?;

    println!("Removed {deleted} files (σ < {min_variance:.1} m) — freed {}.",
        format_size(removed_bytes));
    println!("Kept {} files — {} fine data remaining.", to_keep.len(), format_size(kept_bytes));
    if errors > 0 {
        println!("Warning: {errors} files could not be deleted (already missing?).");
    }
    Ok(())
}
