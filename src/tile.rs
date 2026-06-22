use anyhow::{bail, Context, Result};
use std::io::{Read, Seek};
use std::path::Path;
use tiff::decoder::{Decoder, DecodingResult};
use tiff::tags::Tag;

const GEOTIFF_PIXEL_SCALE: u16 = 33550; // ModelPixelScaleTag
const GEOTIFF_TIEPOINTS: u16 = 33922; // ModelTiepointTag

/// Raster DEM tile loaded from a GeoTIFF file.
///
/// Spatial convention matches GeoTIFF: pixel (0,0) is top-left (northwest),
/// x grows east, y grows south. `x0`/`y0` are the coordinates of pixel (0,0).
pub struct Tile {
    pub width: usize,
    pub height: usize,
    /// Longitude of the western edge of pixel column 0 (degrees)
    pub x0: f64,
    /// Latitude of the northern edge of pixel row 0 (degrees)
    pub y0: f64,
    /// Degrees per pixel in the east direction (positive)
    pub dx: f64,
    /// Degrees per pixel in the south direction (positive)
    pub dy: f64,
    data: Vec<i16>,
}

impl Tile {
    pub fn load(path: &Path) -> Result<Self> {
        let file =
            std::fs::File::open(path).with_context(|| format!("Opening {}", path.display()))?;
        Self::from_reader(file)
    }

    pub fn from_reader<R: Read + Seek>(reader: R) -> Result<Self> {
        let mut dec = Decoder::new(reader).context("Creating TIFF decoder")?;

        let (w, h) = dec.dimensions().context("Reading TIFF dimensions")?;

        // ModelPixelScaleTag: [scale_x, scale_y, scale_z]
        let pss = get_f64_list(&mut dec, GEOTIFF_PIXEL_SCALE)
            .context("Reading ModelPixelScaleTag (33550)")?;
        anyhow::ensure!(pss.len() >= 2, "ModelPixelScaleTag needs at least 2 values");
        let dx = pss[0]; // degrees/pixel east
        let dy = pss[1]; // degrees/pixel south (positive)

        // ModelTiepointTag: [px, py, pz, wx, wy, wz] for each tiepoint
        let tps = get_f64_list(&mut dec, GEOTIFF_TIEPOINTS)
            .context("Reading ModelTiepointTag (33922)")?;
        anyhow::ensure!(tps.len() >= 6, "ModelTiepointTag needs at least 6 values");

        // tps[0,1] = pixel location of the tiepoint, tps[3,4] = world (lon, lat)
        let x0 = tps[3] - tps[0] * dx; // longitude at column 0
        let y0 = tps[4] + tps[1] * dy; // latitude at row 0

        let image = dec.read_image().context("Reading TIFF image data")?;
        let data: Vec<i16> = match image {
            DecodingResult::I8(v) => v.into_iter().map(|x| x as i16).collect(),
            DecodingResult::U8(v) => v.into_iter().map(|x| x as i16).collect(),
            DecodingResult::I16(v) => v,
            DecodingResult::U16(v) => v.into_iter().map(|x| x as i16).collect(),
            DecodingResult::I32(v) => v.into_iter().map(|x| x.clamp(-32768, 32767) as i16).collect(),
            DecodingResult::U32(v) => v.into_iter().map(|x| x.min(32767) as i16).collect(),
            DecodingResult::F32(v) => v.into_iter().map(|x| x.clamp(-32768.0, 32767.0) as i16).collect(),
            DecodingResult::F64(v) => v.into_iter().map(|x| x.clamp(-32768.0, 32767.0) as i16).collect(),
            _ => bail!("Unsupported TIFF sample format"),
        };

        Ok(Tile {
            width: w as usize,
            height: h as usize,
            x0,
            y0,
            dx,
            dy,
            data,
        })
    }

    /// Maximum elevation (m) among the 2×2 pixel neighbourhood nearest (lat, lon).
    ///
    /// Values ≤ −9000 are treated as no-data (ocean / void) and contribute 0.
    pub fn peak(&self, lat: f64, lon: f64) -> f32 {
        let x = (lon - self.x0) / self.dx;
        let y = (self.y0 - lat) / self.dy;

        // Clamp so the 2×2 window stays inside the tile.
        let x0 = (x as usize).min(self.width.saturating_sub(2));
        let y0 = (y as usize).min(self.height.saturating_sub(2));
        let x1 = x0 + 1;
        let y1 = y0 + 1;

        let get = |r: usize, c: usize| -> f32 {
            let v = self.data[r * self.width + c] as i32;
            if v <= -9000 { 0.0 } else { v as f32 }
        };

        get(y0, x0)
            .max(get(y0, x1))
            .max(get(y1, x0))
            .max(get(y1, x1))
    }
}

fn get_f64_list<R: Read + Seek>(dec: &mut Decoder<R>, tag_id: u16) -> Result<Vec<f64>> {
    use tiff::decoder::ifd::Value;

    let val = dec
        .get_tag(Tag::Unknown(tag_id))
        .with_context(|| format!("Tag {tag_id}"))?;

    let to_f64 = |v: &Value| -> Result<f64> {
        match v {
            Value::Double(d) => Ok(*d),
            Value::Float(f) => Ok(*f as f64),
            Value::Unsigned(u) => Ok(*u as f64),
            Value::UnsignedBig(u) => Ok(*u as f64),
            Value::Short(u) => Ok(*u as f64),
            Value::Byte(u) => Ok(*u as f64),
            Value::Signed(i) => Ok(*i as f64),
            Value::SignedBig(i) => Ok(*i as f64),
            other => bail!("Expected numeric value, got {other:?}"),
        }
    };

    match &val {
        Value::List(items) => items.iter().map(to_f64).collect(),
        single => to_f64(single).map(|d| vec![d]),
    }
}
