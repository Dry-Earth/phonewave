//! What the kernel does not say about a camera, from two kinds of file.
//!
//! A sensor profile holds the facts of a sensor model on any phone: its
//! black and white level and how its analogue gain codes map to gain. They
//! come with braun, one file per driver name, in `/usr/share/braun/sensors`.
//!
//! A calibration file holds what one phone's module adds: its role among
//! the phone's cameras, how wide it sees, the focus travel worth sweeping, the colour of its
//! light under known illuminants, its colour matrices and its lens shading.
//! It comes with the device, one file per camera, in the boot image's tail
//! (`braun/` in the running kernel's modules folder); one in `/etc/braun`
//! overrides it. Without one the camera still works, untuned.

use std::path::Path;

use serde::Deserialize;

use crate::camera::{Ccm, Colour, Distortion, Finish, GammaCurve, HueSat, HueSat3d, HUESAT3D_CELLS, HUESAT_HUES, LocusPoint, Look, Role, SHADING_NODES, Shading, WbGain};

pub const SENSORS: &str = "/usr/share/braun/sensors";
pub const CALIBRATION: &str = "/etc/braun";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SensorProfile {
    /// The black level, in 10-bit codes.
    pub black: Option<f32>,
    /// A raw sample at or over this is clipped.
    pub white: Option<f32>,
    pub analogue_gain: Option<GainModel>,
    /// The most analogue gain auto exposure uses.
    pub max_gain: Option<f32>,
    /// Overrides the line time (microseconds) the kernel's pixel rate and
    /// blanking imply, where the driver's timing does not match the sensor.
    pub line_us: Option<f32>,
}

/// gain = (m0 x code + c0) / (m1 x code + c1), as SMIA sensors describe it:
/// a linear code has m1 = 0, a Sony one m0 = 0.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GainModel {
    pub m0: f32,
    pub c0: f32,
    pub m1: f32,
    pub c1: f32,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Calibration {
    pub role: Option<Role>,
    /// The zoom at which the main camera shows what this one does: 0.6 for
    /// an ultrawide that sees as far around as the main camera at 0.6x.
    pub zoom: Option<f32>,
    /// Overrides the kernel's `camera_sensor_rotation` (counter-clockwise
    /// correction, as the kernel states it) where the device tree is wrong.
    pub rotation: Option<u32>,
    /// Overrides the sensor's Bayer order where the driver's format code does
    /// not describe the pixels the module actually outputs: "rggb", "grbg",
    /// "gbrg" or "bggr".
    pub bayer: Option<String>,
    /// The sensor is a Quad Bayer sensor: every 2x2 Bayer site is a 2x2 block
    /// of same-colour pixels, so a 4x4 unit holds R, G, G and B blocks. The
    /// sensor's full-resolution output needs remosaicing instead of the usual
    /// 2x2 demosaic.
    pub quad_bayer: Option<bool>,
    pub focus: Option<Focus>,
    pub distortion: Option<Distortion>,
    #[serde(default)]
    pub locus: Vec<LocusPoint>,
    #[serde(default)]
    pub ccm: Vec<Ccm>,
    #[serde(default)]
    pub shading: Vec<ShadingMap>,
    #[serde(default)]
    pub finish: Vec<Finish>,
    #[serde(default)]
    pub look: Vec<Look>,
    #[serde(default)]
    pub huesat: Vec<HueSatMap>,
    /// Full DNG ProfileHueSatMap tables (90 hue x 80 sat x 2 value nodes,
    /// each three floats hue shift/sat scale/val scale, val -> sat -> hue).
    #[serde(default)]
    pub huesat3d: Vec<HueSat3dMap>,
    #[serde(default)]
    pub wb: Vec<WbGain>,
    #[serde(default)]
    pub gamma: Vec<GammaCurve>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Focus {
    /// The lens positions the focus sweep covers.
    pub travel: [u32; 2],
    /// Where the lens starts, before the first sweep ends.
    pub start: Option<u32>,
}

/// Lens shading gains under a light of `ct` kelvin, row by row over the
/// grid, corner to corner over the sensor.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShadingMap {
    pub ct: f32,
    pub red: Vec<f32>,
    pub green: Vec<f32>,
    pub blue: Vec<f32>,
    #[serde(default)]
    pub lux: Option<[f32; 2]>,
}

/// Per-hue summary of the stock DNG ProfileHueSatMap at one illuminant.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HueSatMap {
    pub ct: f32,
    pub hue: Vec<f32>,
    pub sat: Vec<f32>,
    pub val: Vec<f32>,
}

/// Full DNG ProfileHueSatMap at one illuminant.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HueSat3dMap {
    pub ct: f32,
    pub values: Vec<f32>,
}

fn load<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    toml::from_str(&text)
        .map(Some)
        .map_err(|error| format!("{}: {error}", path.display()))
}

/// The profile of sensor model `model` (its driver's name), if braun has one.
pub fn sensor(model: &str) -> Result<Option<SensorProfile>, String> {
    load(&Path::new(SENSORS).join(model).with_extension("toml"))
}

/// The device's calibration of camera `id`, if it has one: /etc's, which
/// overrides, else the copy built into the kernel image, else the one the
/// boot image's tail carries.
pub fn calibration(id: &str) -> Result<Option<Calibration>, String> {
    let file = Path::new(id).with_extension("toml");
    let etc = Path::new(CALIBRATION).join(&file);
    if etc.exists() {
        return load(&etc);
    }
    let builtin = Path::new("/sys/class/hummer_cal/braun").join(&file);
    if builtin.exists() {
        return load(&builtin);
    }
    let Ok(release) = std::fs::read_to_string("/proc/sys/kernel/osrelease") else {
        return Ok(None);
    };
    load(
        &Path::new("/usr/lib/modules")
            .join(release.trim())
            .join("braun")
            .join(file),
    )
}

impl Calibration {
    /// Its colour, checked: every list warm to cool, every map the grid's size.
    pub fn colour(&self) -> Result<Colour, String> {
        let warm_to_cool = |cts: &mut dyn Iterator<Item = f32>| {
            let cts: Vec<f32> = cts.collect();
            cts.windows(2).all(|pair| pair[0] < pair[1])
        };
        if !warm_to_cool(&mut self.locus.iter().map(|point| point.ct)) {
            return Err("locus goes warm to cool".into());
        }
        // CCM and shading may have stock lux-index bands, so entries of
        // different bands repeat CT values. Each band must still run warm to
        // cool, which is checked when selecting it; here only sanity-check.
        if self
            .ccm
            .iter()
            .any(|ccm| !ccm.ct.is_finite() || ccm.ct <= 0.0 || ccm.m.iter().any(|v| !v.is_finite()))
            || self
                .shading
                .iter()
                .any(|map| !map.ct.is_finite() || map.ct <= 0.0)
        {
            return Err("ccm/shading have invalid values".into());
        }
        if self.locus.len() == 1 {
            return Err("a locus needs two points or none".into());
        }
        let mut shading = Vec::with_capacity(self.shading.len());
        for map in &self.shading {
            let channel = |values: &[f32]| -> Result<[f32; SHADING_NODES], String> {
                values.try_into().map_err(|_| {
                    format!(
                        "shading at {} K: {} gains, not {SHADING_NODES}",
                        map.ct,
                        values.len()
                    )
                })
            };
            shading.push(Shading {
                ct: map.ct,
                gains: [
                    channel(&map.red)?,
                    channel(&map.green)?,
                    channel(&map.blue)?,
                ],
                lux: map.lux,
            });
        }
        if self.finish.iter().any(|f| {
            !f.gain[0].is_finite()
                || !f.gain[1].is_finite()
                || f.gain[0] > f.gain[1]
                || !f.sharpen.is_finite()
                || !f.denoise.is_finite()
        }) {
            return Err("finish has invalid values".into());
        }
        let mut finish = self.finish.clone();
        finish.sort_by(|a, b| a.gain[0].total_cmp(&b.gain[0]));
        if self
            .look
            .iter()
            .any(|l| !l.ct.is_finite() || l.ct <= 0.0 || !l.sat.is_finite() || !l.hue.is_finite())
        {
            return Err("look has invalid values".into());
        }
        if self.look.windows(2).any(|w| w[0].ct >= w[1].ct) {
            return Err("look temperatures must go warm to cool".into());
        }
        if self.huesat.iter().any(|h| {
            !h.ct.is_finite()
                || h.ct <= 0.0
                || h.hue.len() != HUESAT_HUES
                || h.sat.len() != HUESAT_HUES
                || h.val.len() != HUESAT_HUES
                || h.hue.iter().chain(&h.sat).chain(&h.val).any(|v| !v.is_finite())
                || h.sat.iter().any(|v| *v <= 0.0)
                || h.val.iter().any(|v| *v <= 0.0)
        }) {
            return Err("huesat must have 90 finite hue/sat/val entries".into());
        }
        if self.huesat.windows(2).any(|w| w[0].ct >= w[1].ct) {
            return Err("huesat temperatures must go warm to cool".into());
        }
        let huesats: Vec<HueSat> = self
            .huesat
            .iter()
            .map(|h| HueSat {
                ct: h.ct,
                hue: h.hue.as_slice().try_into().unwrap(),
                sat: h.sat.as_slice().try_into().unwrap(),
                val: h.val.as_slice().try_into().unwrap(),
            })
            .collect();
        if self.huesat3d.iter().any(|h| {
            !h.ct.is_finite()
                || h.ct <= 0.0
                || h.values.len() != HUESAT3D_CELLS * 3
                || h.values.iter().any(|v| !v.is_finite())
        }) {
            return Err("huesat3d must have finite 90x80x2 hue/sat/val cells".into());
        }
        if self.huesat3d.windows(2).any(|w| w[0].ct >= w[1].ct) {
            return Err("huesat3d temperatures must go warm to cool".into());
        }
        let huesat3d: Vec<HueSat3d> = self
            .huesat3d
            .iter()
            .map(|h| HueSat3d {
                ct: h.ct,
                cells: h
                    .values
                    .chunks_exact(3)
                    .map(|c| [c[0], c[1], c[2]])
                    .collect(),
            })
            .collect();
        if self
            .wb
            .iter()
            .any(|w| !w.ct.is_finite() || w.ct <= 0.0 || !w.r.is_finite() || w.r <= 0.0 || !w.b.is_finite() || w.b <= 0.0)
        {
            return Err("wb has invalid values".into());
        }
        if self.wb.windows(2).any(|w| w[0].ct >= w[1].ct) {
            return Err("wb temperatures must go warm to cool".into());
        }
        if self.gamma.iter().any(|g| {
            g.values.len() != 257
                || g.values.iter().any(|v| !v.is_finite())
                || g.values.windows(2).any(|w| w[1] < w[0])
        }) {
            return Err("gamma curve must be 257 monotonic finite samples".into());
        }
        let untuned = Colour::untuned();
        Ok(Colour {
            locus: self.locus.clone(),
            ccms: if self.ccm.is_empty() {
                untuned.ccms
            } else {
                self.ccm.clone()
            },
            shading,
            finish,
            looks: self.look.clone(),
            huesats,
            huesat3d,
            wb: self.wb.clone(),
            gamma: self.gamma.first().map(|g| g.values.clone()),
        })
    }

    pub fn has_colour(&self) -> bool {
        !self.locus.is_empty() || !self.ccm.is_empty() || !self.shading.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::{Calibration, SensorProfile};

    #[test]
    fn sensor_profiles_parse() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/sensors");
        let mut seen = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            let profile: SensorProfile =
                toml::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            assert!(profile.analogue_gain.is_some(), "{}", path.display());
            seen += 1;
        }
        assert!(seen > 0);
    }

    #[test]
    fn device_calibrations_parse() {
        let devices = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../devices");
        let mut seen = 0;
        for device in std::fs::read_dir(devices).unwrap() {
            let Ok(entries) = std::fs::read_dir(device.unwrap().path().join("boot/tail/braun"))
            else {
                continue;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                let text = std::fs::read_to_string(&path).unwrap();
                let calibration: Calibration = toml::from_str(&text)
                    .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
                calibration
                    .colour()
                    .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
                seen += 1;
            }
        }
        assert!(seen > 0);
    }

    #[test]
    fn short_shading_is_refused() {
        let calibration: Calibration =
            toml::from_str("[[shading]]\nct = 5000\nred = [1.0]\ngreen = [1.0]\nblue = [1.0]\n")
                .unwrap();
        assert!(calibration.colour().is_err());
    }
}
