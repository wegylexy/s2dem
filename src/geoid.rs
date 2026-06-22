use anyhow::{Context, Result};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

/// EGM96 geoid — reads the GeographicLib binary PGM format (e.g. egm96-5.pgm).
///
/// Grid convention: rows from 90°N to 90°S, columns from 0° to 360°E.
/// Pixel value → undulation (m): `undulation = offset + scale * pixel`.
pub struct Geoid {
    width: usize,
    height: usize,
    offset: f64,
    scale: f64,
    data: Vec<u16>, // big-endian uint16 as stored in the PGM
}

impl Geoid {
    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join("egm96-5.pgm");
        let file =
            std::fs::File::open(&path).with_context(|| format!("Opening {}", path.display()))?;
        let mut reader = BufReader::new(file);

        // First line must be "P5" (binary PGM)
        let mut magic = String::new();
        reader.read_line(&mut magic)?;
        anyhow::ensure!(magic.trim() == "P5", "Not a binary PGM (expected P5)");

        let mut offset = 0.0f64;
        let mut scale = 1.0f64;

        let (width, height): (usize, usize) = loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                anyhow::bail!("Unexpected end of file before PGM dimension line");
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix('#') {
                // Parse GeographicLib metadata comments
                let rest = rest.trim();
                if let Some(v) = rest.strip_prefix("Offset") {
                    offset = v.trim().parse().context("Parsing Offset")?;
                } else if let Some(v) = rest.strip_prefix("Scale") {
                    scale = v.trim().parse().context("Parsing Scale")?;
                }
            } else {
                // Dimension line: "width height"
                let mut parts = trimmed.split_whitespace();
                let w = parts
                    .next()
                    .and_then(|s| s.parse().ok())
                    .context("Parsing PGM width")?;
                let h = parts
                    .next()
                    .and_then(|s| s.parse().ok())
                    .context("Parsing PGM height")?;
                break (w, h);
            }
        };

        // Maxval line (ignored; we assume 65535)
        let mut _maxval = String::new();
        reader.read_line(&mut _maxval)?;

        // Binary pixel data: big-endian u16
        let mut raw = vec![0u8; width * height * 2];
        reader
            .read_exact(&mut raw)
            .context("Reading PGM pixel data")?;

        let data: Vec<u16> = raw
            .chunks_exact(2)
            .map(|b| u16::from_be_bytes([b[0], b[1]]))
            .collect();

        Ok(Geoid {
            width,
            height,
            offset,
            scale,
            data,
        })
    }

    /// Geoid undulation N at (lat °, lon °): ellipsoid height = orthometric height + N.
    pub fn undulation(&self, lat: f64, lon: f64) -> f64 {
        // Grid step in degrees
        let lat_step = 180.0 / (self.height - 1) as f64;
        let lon_step = 360.0 / (self.width - 1) as f64;

        let lon_adj = ((lon % 360.0) + 360.0) % 360.0;

        let row = (90.0 - lat) / lat_step;
        let col = lon_adj / lon_step;

        let r0 = (row as usize).min(self.height - 2);
        let c0 = (col as usize).min(self.width - 2);
        let r1 = r0 + 1;
        let c1 = c0 + 1;

        let dr = row - r0 as f64;
        let dc = col - c0 as f64;

        let v00 = self.pixel(r0, c0);
        let v01 = self.pixel(r0, c1);
        let v10 = self.pixel(r1, c0);
        let v11 = self.pixel(r1, c1);

        v00 * (1.0 - dr) * (1.0 - dc)
            + v01 * (1.0 - dr) * dc
            + v10 * dr * (1.0 - dc)
            + v11 * dr * dc
    }

    fn pixel(&self, row: usize, col: usize) -> f64 {
        self.offset + self.scale * self.data[row * self.width + col] as f64
    }
}
