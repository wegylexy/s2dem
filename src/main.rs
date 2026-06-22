use h3dem::{geoid, tile};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use h3o::{CellIndex, LatLng, Resolution};
use rayon::prelude::*;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Parser)]
#[command(
    name = "h3dem",
    about = "Generate H3-indexed elevation data from GeoTIFF DEM tiles and EGM96 geoid"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Sample the EGM96 geoid undulation at every H3 cell centre and write a
    /// compact binary file.
    ///
    /// Requires egm96-5.pgm from GeographicLib in GEOID_DIR.
    Geoid {
        /// Directory that contains egm96-5.pgm
        geoid_dir: PathBuf,
        /// Output directory (created if absent)
        output_dir: PathBuf,
        /// H3 resolution of the output cells (0–15)
        #[arg(short, long, default_value = "4")]
        resolution: u8,
    },

    /// Sample peak DEM elevation at every H3 cell centre and write one compact
    /// binary file per group (parent) cell.
    ///
    /// Expects tiles named 15-A.tif … 15-X.tif in TILE_DIR.  These are the
    /// 24 combined 45°×60° tiles from viewfinderpanoramas.org.
    Dem {
        /// Directory containing 15-A.tif … 15-X.tif
        tile_dir: PathBuf,
        /// Output directory (created if absent)
        output_dir: PathBuf,
        /// H3 resolution for grouping – each group produces one output file
        #[arg(short = 'g', long, default_value = "3")]
        group_resolution: u8,
        /// H3 resolution of the sampled cells (must be > group_resolution)
        #[arg(short = 'r', long, default_value = "7")]
        resolution: u8,
    },
}

// ---------------------------------------------------------------------------
// Binary format
//
// Header – 24 bytes, little-endian:
//   f32  value_offset       – add to scaled pixel to get metres
//   f32  value_scale        – metres per u16 step
//   u64  parent_h3_cell_id  – H3 cell ID of the group; 0 for global geoid file
//   u8   child_resolution   – H3 resolution of the stored cells
//   u8   [3] padding
//   u32  value_count        – number of u16 values that follow
//
// Body – value_count × 2 bytes:
//   u16[] values            – quantised elevation in h3o children() order
//
// Reconstruct elevation: metres = offset + scale * value
// ---------------------------------------------------------------------------

fn write_header(
    w: &mut impl Write,
    offset: f32,
    scale: f32,
    parent_id: u64,
    child_res: u8,
    count: u32,
) -> Result<()> {
    w.write_all(&offset.to_le_bytes())?;
    w.write_all(&scale.to_le_bytes())?;
    w.write_all(&parent_id.to_le_bytes())?;
    w.write_all(&[child_res, 0u8, 0u8, 0u8])?;
    w.write_all(&count.to_le_bytes())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Geoid {
            geoid_dir,
            output_dir,
            resolution,
        } => {
            let res = Resolution::try_from(resolution)
                .map_err(|_| anyhow::anyhow!("Invalid resolution: {resolution}"))?;
            run_geoid(&geoid_dir, &output_dir, res)
        }
        Commands::Dem {
            tile_dir,
            output_dir,
            group_resolution,
            resolution,
        } => {
            let group_res = Resolution::try_from(group_resolution)
                .map_err(|_| anyhow::anyhow!("Invalid group resolution: {group_resolution}"))?;
            let res = Resolution::try_from(resolution)
                .map_err(|_| anyhow::anyhow!("Invalid resolution: {resolution}"))?;
            if resolution <= group_resolution {
                bail!("--resolution must be finer (higher) than --group-resolution");
            }
            run_dem(&tile_dir, &output_dir, group_res, res)
        }
    }
}

// ---------------------------------------------------------------------------
// Geoid subcommand
// ---------------------------------------------------------------------------

fn run_geoid(geoid_dir: &Path, output_dir: &Path, resolution: Resolution) -> Result<()> {
    fs::create_dir_all(output_dir).context("Creating output directory")?;

    eprintln!("Loading EGM96 geoid data…");
    let geoid = geoid::Geoid::load(geoid_dir).context("Loading EGM96 geoid")?;

    eprintln!("Enumerating H3 cells at resolution {}…", u8::from(resolution));
    let cells: Vec<CellIndex> = CellIndex::base_cells()
        .flat_map(|base| base.children(resolution))
        .collect();

    eprintln!("Sampling {} cells…", cells.len());
    let undulations: Vec<f32> = cells
        .par_iter()
        .map(|&cell| {
            let ll: LatLng = cell.into();
            geoid.undulation(ll.lat(), ll.lng()) as f32
        })
        .collect();

    let offset = undulations
        .iter()
        .cloned()
        .fold(f32::INFINITY, f32::min);
    let max = undulations
        .iter()
        .cloned()
        .fold(f32::NEG_INFINITY, f32::max);
    let range = max - offset;
    let scale = if range > 0.0 { range / 65535.0 } else { 1.0 };

    let res_u8 = u8::from(resolution);
    let out_path = output_dir.join(format!("egm96-h3r{res_u8}.h3g"));
    let mut w = BufWriter::new(File::create(&out_path).context("Creating output file")?);

    write_header(&mut w, offset, scale, 0, res_u8, cells.len() as u32)?;

    for u in &undulations {
        let q = ((*u - offset) / scale).round() as u16;
        w.write_all(&q.to_le_bytes())?;
    }
    w.flush()?;

    eprintln!(
        "Wrote {} cells → {}",
        cells.len(),
        out_path.display()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// DEM subcommand
// ---------------------------------------------------------------------------

/// Select the grid tile (index 0–23) that covers (lat, lon).
/// Layout: 4 latitude bands × 6 longitude bands, each 45°×60°.
fn tile_index(lat: f64, lon: f64) -> usize {
    let row = ((90.0 - lat) as i32 / 45).clamp(0, 3) as usize;
    let col = ((lon + 180.0) as i32 / 60).clamp(0, 5) as usize;
    row * 6 + col
}

fn run_dem(
    tile_dir: &Path,
    output_dir: &Path,
    group_res: Resolution,
    child_res: Resolution,
) -> Result<()> {
    fs::create_dir_all(output_dir).context("Creating output directory")?;

    // Load all 24 tiles (A–X) in parallel.  Missing tiles produce None.
    eprintln!("Loading GeoTIFF tiles…");
    let tiles: Vec<Option<Arc<tile::Tile>>> = (b'A'..=b'X')
        .collect::<Vec<u8>>()
        .par_iter()
        .map(|&c| {
            let letter = c as char;
            let path = tile_dir.join(format!("15-{letter}.tif"));
            match tile::Tile::load(&path) {
                Ok(t) => {
                    eprintln!("  Loaded 15-{letter}.tif");
                    Some(Arc::new(t))
                }
                Err(e) => {
                    eprintln!("  Warning: 15-{letter}.tif – {e}");
                    None
                }
            }
        })
        .collect();

    eprintln!("Enumerating group cells at resolution {}…", u8::from(group_res));
    let groups: Vec<CellIndex> = CellIndex::base_cells()
        .flat_map(|base| base.children(group_res))
        .collect();

    let child_res_u8 = u8::from(child_res);
    let output_dir = output_dir.to_path_buf();

    eprintln!("Processing {} group cells…", groups.len());
    groups.par_iter().for_each(|&parent| {
        let children: Vec<CellIndex> = parent.children(child_res).collect();
        let count = children.len();

        let mut elevations = Vec::with_capacity(count);
        let mut min_elev = f32::INFINITY;
        let mut max_elev = f32::NEG_INFINITY;
        let mut non_zero = 0usize;

        for &child in &children {
            let ll: LatLng = child.into();
            let lat = ll.lat();
            let lon = ll.lng();
            let idx = tile_index(lat, lon);

            let elev = tiles[idx]
                .as_ref()
                .map(|t| t.peak(lat, lon))
                .unwrap_or(0.0);

            if elev != 0.0 {
                non_zero += 1;
            }
            if elev < min_elev {
                min_elev = elev;
            }
            if elev > max_elev {
                max_elev = elev;
            }
            elevations.push(elev);
        }

        // Skip groups that are entirely ocean / no-data.
        if non_zero == 0 {
            return;
        }

        let offset = min_elev;
        let range = max_elev - min_elev;
        let scale = if range > 0.0 {
            range.ceil() / 65535.0
        } else {
            1.0
        };

        let parent_id: u64 = parent.into();
        let token = format!("{parent}");
        let out_path = output_dir.join(format!("{token}.h3dem"));

        let file = match File::create(&out_path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("Error creating {token}.h3dem: {e}");
                return;
            }
        };
        let mut w = BufWriter::new(file);

        let _ = write_header(&mut w, offset, scale, parent_id, child_res_u8, count as u32);

        for &elev in &elevations {
            let q = ((elev - offset) / scale).round() as u16;
            let _ = w.write_all(&q.to_le_bytes());
        }
    });

    eprintln!("Done.");
    Ok(())
}
