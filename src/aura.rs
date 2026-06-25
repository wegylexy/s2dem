//! Terrain interpolation and LOS helpers — port of Aura.cs (POSCON FlightNet).
//!
//! # What is ported
//!
//! * [`terrain_msl`] — geoid-corrected terrain height at any (lat, lng).
//! * [`ground_clamp`] — clamps a reported aircraft altitude to be no lower than
//!   terrain, blending GPS and radar-altimeter estimates near the ground.
//! * [`terrain_profile`] — samples a terrain cross-section along a path for use
//!   with a point-to-point propagation model.
//! * [`profile_steps`] — matches the original Aura.cs step-count heuristic.
//! * [`itm_loss_db`] — **stub**; replace once a Rust LongleyRice ITM crate
//!   exists.
//!
//! # What is NOT ported
//!
//! LongleyRice ITM (`IrregularTerrainModel`), Redis, MongoDB, audio routing,
//! mobile/aircraft state management, and the S2/H3 cell heatmap — none of these
//! have a direct Rust equivalent yet.  This module covers only the terrain query
//! layer that would remain stable across a full port.
//!
//! # Sign convention
//!
//! The original C# code accumulated geoid undulation with the opposite sign
//! (the old S2 DEM stored negative EGM96 values so that adding them converted
//! from ellipsoidal to MSL).  This port uses the standard EGM96 convention:
//!
//! ```text
//! H_msl = h_ellipsoidal − geoid_undulation
//! ```
//!
//! DEM elevations are stored as MSL heights, so no further correction is needed
//! after the geoid lookup.

use anyhow::{Context, Result};

use crate::{DemReader, GeoidReader};

/// Feet → metres conversion factor.
const FT_TO_M: f32 = 0.3048;

// ---------------------------------------------------------------------------
// Core terrain query
// ---------------------------------------------------------------------------

/// Terrain elevation above MSL at (lat °, lng °).
///
/// Combines geoid undulation with the DEM elevation:
/// - Geoid undulation is looked up from the `GeoidReader`.
/// - DEM elevation is the fine (detail) value when available, falling back to
///   the group-layer peak for flat or ocean areas.
///
/// Returns `0.0` for open ocean.
pub fn terrain_msl(geoid: &GeoidReader, dem: &DemReader, lat: f64, lng: f64) -> Result<f32> {
    // EGM96 undulation: how far the geoid surface sits above the ellipsoid.
    let _undulation = geoid.undulation_at(lat, lng)?;

    // DEM already stores elevations as MSL heights — no further correction
    // needed.  Fall back to 0 for ocean / no-data.
    let terrain = dem.elevation_at(lat, lng)?.unwrap_or(0.0);
    Ok(terrain)
}

// ---------------------------------------------------------------------------
// Ground clamping — mirrors Aura.cs GroundClamp
// ---------------------------------------------------------------------------

/// Clamps a reported aircraft altitude to be no lower than terrain.
///
/// ## Arguments
///
/// * `true_altitude_ft` — GPS-derived altitude in feet (ellipsoidal).
/// * `absolute_altitude_ft` — radar-altimeter AGL reading in feet.  Values
///   below 1024 ft trigger a blend between GPS and baro estimates.
///
/// ## Returns
///
/// `(clamped_msl_m, terrain_msl_m)` — both in metres above MSL.
///
/// The returned altitude is always ≥ `terrain_msl_m`.
pub fn ground_clamp(
    geoid: &GeoidReader,
    dem: &DemReader,
    lat: f64,
    lng: f64,
    true_altitude_ft: f32,
    absolute_altitude_ft: f32,
) -> Result<(f32, f32)> {
    let undulation = geoid.undulation_at(lat, lng)?;
    let terrain_dem = dem.elevation_at(lat, lng)?.unwrap_or(0.0);

    // Terrain height above MSL (what the DEM stores directly).
    let terrain_m = terrain_dem;

    // GPS ellipsoidal altitude → MSL: subtract geoid undulation.
    let mut msl_m = true_altitude_ft * FT_TO_M - undulation;

    // Below 1024 ft AGL, blend GPS-derived MSL with a baro-based estimate.
    // The baro estimate is: terrain_m + radar_alt_m.
    // Weight r ramps from 0 (on ground) to 1 (at 1024 ft AGL).
    let aa = absolute_altitude_ft.max(0.0);
    if aa < 1024.0 {
        let r = aa / 1024.0;
        let baro_msl = terrain_m + aa * FT_TO_M;
        msl_m = msl_m * r + baro_msl * (1.0 - r);
    }

    // Never report the aircraft below ground.
    Ok((msl_m.max(terrain_m), terrain_m))
}

// ---------------------------------------------------------------------------
// Terrain profile — mirrors Aura.cs CacheFavAndNeighbors inner loop
// ---------------------------------------------------------------------------

/// Sample `steps + 1` terrain MSL elevations along a straight path.
///
/// Points are interpolated linearly in geographic coordinates (good enough
/// over the distances involved in ATC — typically < 500 km).  The first and
/// last samples correspond to `start` and `end`.
///
/// Feed the returned `Vec<f32>` and the great-circle `distance_m` to
/// [`itm_loss_db`] once a real propagation model is available.
pub fn terrain_profile(
    geoid: &GeoidReader,
    dem: &DemReader,
    start: (f64, f64),
    end: (f64, f64),
    steps: usize,
) -> Result<Vec<f32>> {
    let mut profile = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let t = i as f64 / steps as f64;
        let lat = start.0 + (end.0 - start.0) * t;
        let lng = start.1 + (end.1 - start.1) * t;
        profile.push(terrain_msl(geoid, dem, lat, lng)?);
    }
    Ok(profile)
}

/// Number of terrain profile steps for a given distance.
///
/// Matches the original Aura.cs heuristic (1 step per ~864 m), clamped to
/// `[2, max_steps]`.
pub fn profile_steps(distance_m: f64, max_steps: usize) -> usize {
    ((distance_m * 0.001_157_648_894_640_951) as usize)
        .max(2)
        .min(max_steps)
}

// ---------------------------------------------------------------------------
// ITM stub — LongleyRice propagation model
// ---------------------------------------------------------------------------

/// Point-to-point path loss via LongleyRice ITM (stub — not yet ported).
///
/// Once a Rust ITM crate is available, implement this to compute signal
/// attenuation over the terrain profile.  Signature mirrors what
/// `PointToPointModel` in the original C# code consumed.
///
/// ## Arguments
///
/// * `profile`          — MSL elevations at `steps + 1` evenly-spaced points.
/// * `distance_m`       — great-circle distance between endpoints (metres).
/// * `tx_height_agl_m`  — transmitter height above ground (metres).
/// * `rx_height_agl_m`  — receiver height above ground (metres).
/// * `freq_mhz`         — carrier frequency (MHz).
///
/// Returns `None` until implemented.
#[allow(unused_variables)]
pub fn itm_loss_db(
    profile: &[f32],
    distance_m: f64,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    freq_mhz: f64,
) -> Option<f64> {
    // TODO: port LongleyRice ITM once a Rust crate is available.
    // Candidates: wrap the original ITM Fortran source via cc-rs, or implement
    // the Hufford/Longley-Rice algorithm natively.
    None
}

// ---------------------------------------------------------------------------
// Convenience: load both data files and query a point
// ---------------------------------------------------------------------------

/// Open the geoid and DEM files, query a single point, and return
/// `(terrain_msl_m, geoid_undulation_m)`.
///
/// Useful for one-shot scripts or integration tests.
pub fn query_point(
    geoid_path: impl AsRef<std::path::Path>,
    dem_path: impl AsRef<std::path::Path>,
    lat: f64,
    lng: f64,
) -> Result<(f32, f32)> {
    let geoid = GeoidReader::open(geoid_path).context("opening geoid file")?;
    let dem = DemReader::open(dem_path).context("opening DEM file")?;
    let undulation = geoid.undulation_at(lat, lng)?;
    let terrain = terrain_msl(&geoid, &dem, lat, lng)?;
    Ok((terrain, undulation))
}
