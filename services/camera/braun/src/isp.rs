//! The live part of the pipeline, on every frame: a small upright preview
//! straight from the raw samples, and the statistics auto exposure, white
//! balance and focus run on. Methods as in Phonewave's libcamera patches for
//! the main camera: exposure meters the mean at 18% grey and lets at most 4%
//! of the frame near clipping; white balance is the grey of the zones near
//! the illuminant locus, projected onto it, which also gives the colour
//! temperature the matrix is chosen by. Lens shading is undone first, by
//! the stock tuning's gain maps.

use crate::camera::{
    Camera, Colour, HUESAT3D_CELLS, HUESAT_HUES, HUESAT_SATS, HueSatLut, Pipeline,
    SHADING_COLUMNS, SHADING_NODES, SHADING_ROWS, place, turned,
};

/// Linear luminance auto exposure aims the mean at.
const TARGET_MEAN: f32 = 0.18;
/// At most this share of the frame may sit over `HIGHLIGHT`.
const HIGHLIGHT_SHARE: f32 = 0.04;
const HIGHLIGHT: f32 = 0.9;
/// Exposure changes by the square root of what the meter asks, at most
/// this factor a step, and not at all within the dead band.
const AE_STEP: f32 = 1.8;
const AE_DEAD_BAND: f32 = 1.08;
/// White balance zones.
pub const ZONES_X: usize = 16;
pub const ZONES_Y: usize = 12;
/// A zone is grey when its colour is this close to the locus.
const LOCUS_BAND: f32 = 0.06;
/// A zone this dark (0 to 1, after black) says nothing about colour.
const ZONE_FLOOR: f32 = 4.0 / 1023.0;
/// A light cooler than this is shown neutral, as the RedMagic shows a cool
/// monitor scene; a warmer one is moved this much of the way toward it,
/// and keeps some warmth (a first guess).
const SHOWN_CT: f32 = 5500.0;
const KEEP_WARM: f32 = 0.4;
/// White balance follows its estimate this much each frame, in log space.
const AWB_SPEED: f32 = 0.25;
/// Raw codes below clipping over which a cell goes to white.
pub const CLIP_RAMP: f32 = 120.0;
/// A clipping cell is a light source, and goes to white, as its colour
/// nears grey: its weakest channel over its strongest, from the first to
/// the second. A saturated colour that clips (a lit blue wall) keeps it.
const NEUTRAL_FROM: f32 = 0.2;
const NEUTRAL_TO: f32 = 0.4;
/// Lens shading is undone fully, as the RedMagic does in a dim room, until
/// the scene is too dark for the sensor and digital gain takes over; then
/// less, to `SHADING_DIM` of its strength (as a power of the gains) at the
/// most digital gain, so the corners do not show the noise the gains lift:
/// the stock tuning dims it in low light to 0.6 and then 0.2.
const SHADING_DIM: f32 = 0.4;
/// The preview is at most about this wide, in source cells.
pub const PREVIEW_CELLS: usize = 4096;

/// Preview width cap for a camera. Full-resolution 50MP/8K sensor modes have
/// four times the cells of the binned preview; capping them keeps the
/// full-screen viewfinder fluid while photos still develop at full size.
pub fn preview_cells(camera: &Camera) -> usize {
    let cells = (camera.width as usize / 2) * (camera.height as usize / 2);
    if cells > 8_000_000 { 2048 } else { PREVIEW_CELLS }
}
/// The most digital gain auto exposure adds once time and analogue gain
/// are spent: a dark scene is brightened as the RedMagic brightens it.
const MAX_DIGITAL: f32 = 8.0;

/// How a frame is exposed: microseconds times analogue gain on the sensor,
/// and digital gain after it.
#[derive(Clone, Copy, Debug)]
pub struct Exposure {
    pub lines: u32,
    pub gain: f32,
    pub digital: f32,
}

impl Exposure {
    /// Microseconds x analogue gain x digital gain.
    pub fn total(&self, camera: &Camera) -> f32 {
        self.on_sensor(camera) * self.digital
    }

    /// Microseconds x analogue gain: what the sensor collects.
    pub fn on_sensor(&self, camera: &Camera) -> f32 {
        self.lines as f32 * camera.line_us * self.gain
    }

    /// The longest time first, then analogue gain, then digital gain, for
    /// `total` microseconds x gain.
    pub fn of(total: f32, camera: &Camera) -> Self {
        Self::of_with_max(total, camera, camera.max_lines_preview)
    }

    /// Manual exposure: fixed exposure time (microseconds) and analogue gain.
    pub fn manual(exposure_us: f32, gain: f32, camera: &Camera) -> Self {
        let min_time = camera.min_lines as f32 * camera.line_us;
        let max_lines = camera.max_lines_preview;
        let max_time = max_lines as f32 * camera.line_us;
        let time = exposure_us.clamp(min_time, max_time);
        let step = camera.line_step.max(1);
        let lines = ((time / camera.line_us) as u32 / step * step)
            .clamp(camera.min_lines, max_lines);
        let gain = camera.applied_gain(gain.clamp(1.0, camera.max_gain));
        Self {
            lines,
            gain,
            digital: 1.0,
        }
    }

    /// Like `of`, but allowing up to `max_lines` exposure lines (a photo's
    /// long frames raise the sensor's vertical blanking to collect more light).
    pub fn of_with_max(total: f32, camera: &Camera, max_lines: u32) -> Self {
        let max_lines = max_lines.max(camera.min_lines);
        let longest = max_lines as f32 * camera.line_us;
        let time = total.clamp(camera.min_lines as f32 * camera.line_us, longest);
        let step = camera.line_step;
        let lines = ((time / camera.line_us) as u32 / step * step)
            .clamp(camera.min_lines, max_lines);
        let gain = (total / (lines as f32 * camera.line_us)).clamp(1.0, camera.max_gain);
        // The gain the sensor will really apply.
        let gain = camera.applied_gain(gain);
        let digital = (total / (lines as f32 * camera.line_us * gain)).clamp(1.0, MAX_DIGITAL);
        Self {
            lines,
            gain,
            digital,
        }
    }
}

/// Digital gain `digital` on scene light `light` (1 at clipping): shadows
/// and mid tones rise by it, and the light the sensor clipped stays where
/// it was, so lights keep their colour.
pub fn lift(light: f32, digital: f32) -> f32 {
    light * digital / (1.0 + (digital - 1.0) * light.max(0.0))
}

/// White balance and colour: gains on raw R and B (G is 1) and the matrix
/// after them, for a light of `light` kelvin shown as `ct` kelvin.
#[derive(Clone, Debug)]
pub struct Rendering {
    pub wb: [f32; 3],
    pub ccm: [f32; 9],
    /// The light white balance measured.
    pub light: f32,
    /// The light the gains and matrix are for: `light`, or for a warm
    /// light, `light` moved toward `SHOWN_CT`, so it stays a little warm.
    pub ct: f32,
    /// Lens shading gains for `light` at the exposure's digital gain, red,
    /// green and blue, on the grid of `Shading`.
    pub shading: [[f32; 3]; SHADING_NODES],
    /// Per-hue DNG look for `ct`, when the camera has huesat tables.
    pub huesat: Option<HueSatLut>,
    /// Full DNG ProfileHueSatMap for `ct`, when the camera has 3D tables.
    pub huesat3d: Option<Vec<[f32; 3]>>,
}

impl Rendering {
    pub fn neutral(colour: &Colour) -> Self {
        let ct = SHOWN_CT;
        let huesat = huesat_at(colour, ct);
        let huesat3d = huesat3d_at(colour, ct);
        let has_look = huesat.is_some() || huesat3d.is_some();
        Self {
            wb: wb_gain_at(colour, ct).unwrap_or([2.0, 1.0, 1.6]),
            ccm: if has_look {
                ccm_at(colour, ct, 500.0)
            } else {
                let (sat, hue) = look_at(colour, ct);
                look(ccm_at(colour, ct, 500.0), sat, hue)
            },
            light: ct,
            ct,
            shading: shading_at(colour, ct, 1.0, 500.0),
            huesat,
            huesat3d,
        }
    }
}

/// Which stock lux-index band a light is in, from the camera's total
/// exposure (microseconds x analogue gain x digital gain). The stock tables
/// are keyed in lux-index bands such as 1..180, 230..340, 485..900.
pub fn lux_index(total: f32) -> f32 {
    if total >= 2_000_000.0 {
        100.0
    } else if total >= 1_200_000.0 {
        200.0
    } else if total >= 700_000.0 {
        290.0
    } else if total >= 300_000.0 {
        390.0
    } else if total >= 100_000.0 {
        460.0
    } else {
        650.0
    }
}

fn pick_band<T>(items: &[T], lux: f32, index: impl Fn(&T) -> Option<[f32; 2]>) -> Vec<usize> {
    let containing: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| index(*item).is_none_or(|[lo, hi]| lux >= lo && lux <= hi))
        .map(|(i, _)| i)
        .collect();
    if !containing.is_empty() {
        return containing;
    }
    // On a gap between stock bands choose the nearest band instead of
    // mixing every band together.
    let mut best = f32::MAX;
    let mut picked = Vec::new();
    for (i, item) in items.iter().enumerate() {
        if let Some([lo, hi]) = index(item) {
            let distance = if lux < lo { lo - lux } else if lux > hi { lux - hi } else { 0.0 };
            if distance < best - 1e-6 {
                best = distance;
                picked.clear();
                picked.push(i);
            } else if (distance - best).abs() <= 1e-6 {
                picked.push(i);
            }
        }
    }
    if picked.is_empty() { (0..items.len()).collect() } else { picked }
}

/// The lens shading gains of `colour` under a light of `light` kelvin at
/// total sensitivity `sensitivity` (analogue times digital gain): the tuned
/// maps for `lux` interpolated in mired, dimmed as the sensor is pushed into
/// low light.
fn shading_at(colour: &Colour, light: f32, sensitivity: f32, lux: f32) -> [[f32; 3]; SHADING_NODES] {
    let all = &colour.shading;
    if all.is_empty() {
        return [[1.0; 3]; SHADING_NODES];
    }
    let indices = pick_band(all, lux, |map| map.lux);
    let mut maps: Vec<&crate::camera::Shading> = indices.into_iter().map(|i| &all[i]).collect();
    maps.sort_by(|a, b| a.ct.total_cmp(&b.ct));
    let upper = if maps.len() == 1 {
        0
    } else {
        maps.iter()
            .position(|map| map.ct >= light)
            .unwrap_or(maps.len() - 1)
            .clamp(1, maps.len() - 1)
    };
    let lower = upper.saturating_sub(1);
    let (a, b) = (maps[lower], maps[upper]);
    let t = if lower == upper || (b.ct - a.ct).abs() < 1e-6 {
        0.0
    } else {
        ((1e6 / light - 1e6 / a.ct) / (1e6 / b.ct - 1e6 / a.ct)).clamp(0.0, 1.0)
    };
    // Dim from 1x to about 16 x MAX_DIGITAL: high analogue gain lifts the
    // corners' noise just as digital gain does, especially on the macro.
    let full_sensitivity = 16.0 * MAX_DIGITAL;
    let dim = (sensitivity.max(1.0).ln() / full_sensitivity.ln()).clamp(0.0, 1.0);
    let strength = 1.0 - (1.0 - SHADING_DIM) * dim;
    std::array::from_fn(|node| {
        std::array::from_fn(|channel| {
            let gain =
                a.gains[channel][node] + (b.gains[channel][node] - a.gains[channel][node]) * t;
            gain.powf(strength)
        })
    })
}

/// Lens shading gains at any cell of a frame `cells_x` cells wide, by
/// bilinear interpolation of the grid: one row at a time.
pub struct Shader {
    /// Per cell across: the grid column on its left, and how far past it.
    columns: Vec<(usize, f32)>,
    row: [[f32; 3]; SHADING_COLUMNS],
}

impl Shader {
    pub fn new(cells_x: usize) -> Self {
        let columns = (0..cells_x)
            .map(|x| {
                let u = (x as f32 + 0.5) / cells_x as f32 * (SHADING_COLUMNS - 1) as f32;
                let left = (u as usize).min(SHADING_COLUMNS - 2);
                (left, u - left as f32)
            })
            .collect();
        Self {
            columns,
            row: [[1.0; 3]; SHADING_COLUMNS],
        }
    }

    /// Moves to cell row `y` of `cells_y`.
    pub fn row(&mut self, grid: &[[f32; 3]; SHADING_NODES], y: usize, cells_y: usize) {
        let v = (y as f32 + 0.5) / cells_y as f32 * (SHADING_ROWS - 1) as f32;
        let top = (v as usize).min(SHADING_ROWS - 2);
        let t = v - top as f32;
        for column in 0..SHADING_COLUMNS {
            let (a, b) = (
                grid[top * SHADING_COLUMNS + column],
                grid[(top + 1) * SHADING_COLUMNS + column],
            );
            self.row[column] =
                std::array::from_fn(|channel| a[channel] + (b[channel] - a[channel]) * t);
        }
    }

    /// The gains at cell `x` of the current row.
    pub fn at(&self, x: usize) -> [f32; 3] {
        let (left, t) = self.columns[x];
        let (a, b) = (self.row[left], self.row[left + 1]);
        std::array::from_fn(|channel| a[channel] + (b[channel] - a[channel]) * t)
    }
}

/// What one frame says about the scene.
pub struct Stats {
    /// Mean linear luminance, white balanced, after digital gain, 0 to 1.
    pub mean: f32,
    /// The 96th percentile of each cell's brightest channel, 0 to 1.
    pub high: f32,
    /// Colour sums per zone over unclipped cells, and the cells.
    zones: Vec<[f64; 3]>,
    counts: Vec<u32>,
}

/// An upright preview, BGRA.
pub struct Preview {
    pub width: usize,
    pub height: usize,
    pub bgra: Vec<u8>,
}

/// Scene light to display, by a curve learned from the RedMagic 11 Pro+
/// on a normally exposed scene (a video on a monitor, 2026-10-22): each
/// channel goes through it, as a camera's gamma does, so a saturated
/// colour stays saturated and a bright one turns toward white as its
/// strongest channel tops out. A filmic S: the shadows go deep, the mid
/// tones keep their contrast and the highlights roll off; light past the
/// sensor's clipping (from a photo's short exposures, or a light source)
/// reaches white. Then sRGB encoding.
pub struct Tone {
    /// sRGB code by IEEE-754 float bits above `TONE_BIT_BASE` (128 steps per
    /// octave from 2^-13 to `TONE_RANGE`, 0 below 2^-13).
    lut: Vec<u8>,
}

/// The hummerMain stock DNG ToneCurve (128 points, linear light to linear
/// display), scaled so the metered 18% scene light lands where the stock
/// curve expects it and sensor clipping still rolls off near white.
const DNG_TONE_Y: [f32; 128] = [
    0.000000, 0.003710, 0.009590, 0.017120, 0.026060, 0.036030, 0.046930, 0.058690,
    0.071290, 0.084600, 0.098350, 0.112470, 0.126810, 0.141330, 0.155960, 0.170630,
    0.185280, 0.199900, 0.214480, 0.229100, 0.243790, 0.258520, 0.273280, 0.288050,
    0.302850, 0.317650, 0.332420, 0.347140, 0.361670, 0.376040, 0.390250, 0.404280,
    0.418150, 0.431770, 0.445150, 0.458310, 0.471210, 0.483870, 0.496310, 0.508510,
    0.520480, 0.532230, 0.543770, 0.555070, 0.566180, 0.577070, 0.587750, 0.598230,
    0.608520, 0.618600, 0.628500, 0.638200, 0.647740, 0.657080, 0.666240, 0.675230,
    0.684050, 0.692680, 0.701150, 0.709480, 0.717610, 0.725610, 0.733460, 0.741140,
    0.748650, 0.756050, 0.763260, 0.770340, 0.777290, 0.784100, 0.790780, 0.797290,
    0.803710, 0.809970, 0.816110, 0.822130, 0.828000, 0.833770, 0.839400, 0.844910,
    0.850310, 0.855600, 0.860750, 0.865820, 0.870760, 0.875600, 0.880350, 0.884970,
    0.889470, 0.893890, 0.898210, 0.902420, 0.906560, 0.910550, 0.914490, 0.918320,
    0.922070, 0.925710, 0.929270, 0.932760, 0.936160, 0.939470, 0.942680, 0.945800,
    0.948860, 0.951860, 0.954760, 0.957600, 0.960340, 0.963000, 0.965630, 0.968160,
    0.970610, 0.973020, 0.975370, 0.977620, 0.979810, 0.981930, 0.984010, 0.986030,
    0.987960, 0.989870, 0.991690, 0.993490, 0.995170, 0.996860, 0.998450, 1.000000,
];
const TONE_INPUT_SCALE: f32 = 2.0 / 3.0;
/// Input scale for the stock gamma152 LUT. Its 10-bit input expects stock
/// ISP tone mapping before it; 0.90 puts 18% scene light at the same display
/// code as the DNG curve did while clipping near raw sensor clipping.
const GAMMA_INPUT_SCALE: f32 = 0.90;
/// Scene light shown as white.
pub const TONE_RANGE: f32 = 4.0;
/// 2^-13 in IEEE-754 f32 bits: below this, `srgb(tone_curve(v)) * 255 < 0.02`.
const TONE_BIT_BASE: u32 = 0x3900_0000;
const TONE_BIT_SHIFT: u32 = 16;
const TONE_LUT_LEN: usize = ((0x4080_0000u32 - TONE_BIT_BASE) >> TONE_BIT_SHIFT) as usize + 1;

impl Default for Tone {
    fn default() -> Self {
        Self::new()
    }
}

impl Tone {
    pub fn new() -> Self {
        Self::with_gamma(None)
    }

    /// The camera's tone: the stock 10-bit gamma152 LUT when calibrated,
    /// otherwise the DNG tone curve + sRGB encoding.
    pub fn for_camera(camera: &Camera) -> Self {
        Self::with_gamma(camera.colour.gamma.as_deref())
    }

    /// `gamma` is the stock 257-sample 10-bit LUT: linear light 0..1 (sample
    /// step 1/256) to display-encoded 0..1023. Scene light is scaled by
    /// `GAMMA_INPUT_SCALE` so metered midtones match the previous DNG curve.
    pub fn with_gamma(gamma: Option<&[f32]>) -> Self {
        let mut lut = Vec::with_capacity(TONE_LUT_LEN);
        lut.push(0);
        let gamma = gamma.filter(|g| g.len() == 257);
        for index in 1..TONE_LUT_LEN {
            let bits = TONE_BIT_BASE + ((index as u32) << TONE_BIT_SHIFT);
            let light = f32::from_bits(bits).min(TONE_RANGE);
            let code = if let Some(g) = gamma {
                let position = (light * GAMMA_INPUT_SCALE).clamp(0.0, 1.0) * 256.0;
                let i = (position.floor() as usize).min(255);
                let t = position - i as f32;
                let value = g[i] + (g[i + 1] - g[i]) * t;
                (value / 1023.0 * 255.0 + 0.5).clamp(0.0, 255.0) as u8
            } else {
                (srgb(tone_curve(light)) * 255.0 + 0.5) as u8
            };
            lut.push(code);
        }
        Self { lut }
    }

    /// The display colour of scene-linear `rgb`, sRGB encoded.
    #[inline]
    pub fn display(&self, rgb: [f32; 3]) -> [u8; 3] {
        let last = self.lut.len() - 1;
        rgb.map(|value| {
            if value.is_nan() || value <= 0.0 {
                return 0;
            }
            let clamped = value.min(TONE_RANGE);
            let bits = clamped.to_bits();
            let index = (bits.saturating_sub(TONE_BIT_BASE) >> TONE_BIT_SHIFT) as usize;
            self.lut[index.min(last)]
        })
    }

    /// Raw sRGB tone LUT entries for GPU upload.
    pub fn lut(&self) -> &[u8] {
        &self.lut
    }
}

/// The stock DNG ToneCurve, linearly interpolated over its 128 points.
fn tone_curve(light: f32) -> f32 {
    let x = (light * TONE_INPUT_SCALE).clamp(0.0, 1.0) * 127.0;
    let index = x.floor() as usize;
    let fraction = x - index as f32;
    let y0 = DNG_TONE_Y[index.min(127)];
    let y1 = DNG_TONE_Y[(index + 1).min(127)];
    y0 + (y1 - y0) * fraction
}

/// Generic look when a camera has no stock DNG hue/sat look: saturation
/// 1.06 and hue turned -2 degrees about the grey axis. Per-camera `[[look]]`
/// entries from the stock DNG ProfileHueSatMap statistics replace it.
const LOOK_SATURATION: f32 = 1.06;
const LOOK_HUE_DEGREES: f32 = -2.0;

fn look_at(colour: &Colour, ct: f32) -> (f32, f32) {
    let looks = &colour.looks;
    if looks.is_empty() {
        return (LOOK_SATURATION, LOOK_HUE_DEGREES);
    }
    let upper = looks
        .iter()
        .position(|l| l.ct >= ct)
        .unwrap_or(looks.len() - 1)
        .max(1)
        .min(looks.len() - 1);
    let lower = upper.saturating_sub(1);
    let (a, b) = (&looks[lower], &looks[upper]);
    let t = if lower == upper || (b.ct - a.ct).abs() < 1e-6 {
        0.0
    } else {
        ((1e6 / ct - 1e6 / a.ct) / (1e6 / b.ct - 1e6 / a.ct)).clamp(0.0, 1.0)
    };
    (
        a.sat + (b.sat - a.sat) * t,
        a.hue + (b.hue - a.hue) * t,
    )
}

fn huesat_at(colour: &Colour, ct: f32) -> Option<HueSatLut> {
    let tables = &colour.huesats;
    let first = tables.first()?;
    if tables.len() == 1 {
        let mut lut = [[0.0f32; 3]; HUESAT_HUES];
        for i in 0..HUESAT_HUES {
            lut[i] = [first.hue[i], first.sat[i], first.val[i]];
        }
        return Some(lut);
    }
    let upper = tables
        .iter()
        .position(|t| t.ct >= ct)
        .unwrap_or(tables.len() - 1)
        .max(1)
        .min(tables.len() - 1);
    let lower = upper - 1;
    let (a, b) = (&tables[lower], &tables[upper]);
    let t = if (b.ct - a.ct).abs() < 1e-6 {
        0.0
    } else {
        ((1e6 / ct - 1e6 / a.ct) / (1e6 / b.ct - 1e6 / a.ct)).clamp(0.0, 1.0)
    };
    let mut lut = [[0.0f32; 3]; HUESAT_HUES];
    for i in 0..HUESAT_HUES {
        lut[i] = [
            a.hue[i] + (b.hue[i] - a.hue[i]) * t,
            a.sat[i] + (b.sat[i] - a.sat[i]) * t,
            a.val[i] + (b.val[i] - a.val[i]) * t,
        ];
    }
    Some(lut)
}

fn huesat3d_at(colour: &Colour, ct: f32) -> Option<Vec<[f32; 3]>> {
    let tables = &colour.huesat3d;
    let first = tables.first()?;
    if tables.len() == 1 {
        return Some(first.cells.clone());
    }
    let upper = tables
        .iter()
        .position(|t| t.ct >= ct)
        .unwrap_or(tables.len() - 1)
        .max(1)
        .min(tables.len() - 1);
    let lower = upper - 1;
    let (a, b) = (&tables[lower], &tables[upper]);
    let t = if (b.ct - a.ct).abs() < 1e-6 {
        0.0
    } else {
        ((1e6 / ct - 1e6 / a.ct) / (1e6 / b.ct - 1e6 / a.ct)).clamp(0.0, 1.0)
    };
    let mut out = Vec::with_capacity(HUESAT3D_CELLS);
    for (ca, cb) in a.cells.iter().zip(&b.cells) {
        out.push([
            ca[0] + (cb[0] - ca[0]) * t,
            ca[1] + (cb[1] - ca[1]) * t,
            ca[2] + (cb[2] - ca[2]) * t,
        ]);
    }
    Some(out)
}

/// Hue in turns [0, 1), saturation [0, max], value.
fn rgb_to_hsv(rgb: [f32; 3]) -> (f32, f32, f32) {
    let [r, g, b] = rgb;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let mut h = if d <= 1e-9 {
        0.0
    } else if max == r {
        ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    h = if h < 0.0 { h / 6.0 + 1.0 } else { h / 6.0 };
    let s = if max > 1e-9 { d / max } else { 0.0 };
    (h, s, max)
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> [f32; 3] {
    let h6 = h.rem_euclid(1.0) * 6.0;
    let c = v * s;
    let x = c * (1.0 - (h6.rem_euclid(2.0) - 1.0).abs());
    let (r1, g1, b1) = match h6 as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    [r1 + m, g1 + m, b1 + m]
}

/// Apply the per-hue DNG ProfileHueSatMap summary to linear RGB.
pub fn apply_huesat(rgb: [f32; 3], lut: &HueSatLut) -> [f32; 3] {
    let (h, s, v) = rgb_to_hsv(rgb);
    if s <= 1e-6 || v <= 1e-9 {
        return rgb;
    }
    let pos = h * HUESAT_HUES as f32;
    let i0 = (pos.floor() as usize) % HUESAT_HUES;
    let i1 = (i0 + 1) % HUESAT_HUES;
    let f = pos - pos.floor();
    let a = lut[i0];
    let b = lut[i1];
    let dh = a[0] + (b[0] - a[0]) * f;
    let ss = a[1] + (b[1] - a[1]) * f;
    let vv = a[2] + (b[2] - a[2]) * f;
    hsv_to_rgb(h + dh / 360.0, (s * ss).max(0.0), (v * vv).max(0.0))
}

/// Apply a full DNG ProfileHueSatMap (90 hue x 80 sat x 2 value nodes,
/// trilinear, value -> saturation -> hue order) to linear RGB.
pub fn apply_huesat3d(rgb: [f32; 3], table: &[[f32; 3]]) -> [f32; 3] {
    let (h, s, v) = rgb_to_hsv(rgb);
    if s <= 1e-6 || v <= 1e-9 || table.len() < HUESAT3D_CELLS {
        return rgb;
    }
    let hpos = h * HUESAT_HUES as f32;
    let h0 = (hpos.floor() as usize) % HUESAT_HUES;
    let h1 = (h0 + 1) % HUESAT_HUES;
    let fh = hpos - hpos.floor();
    let spos = s.clamp(0.0, 1.0) * (HUESAT_SATS - 1) as f32;
    let s0 = (spos.floor() as usize).min(HUESAT_SATS - 1);
    let s1 = (s0 + 1).min(HUESAT_SATS - 1);
    let fs = if s0 == s1 { 0.0 } else { spos - s0 as f32 };
    let fv = v.clamp(0.0, 1.0);
    let at = |hi: usize, si: usize, vi: usize| -> [f32; 3] {
        table[(vi * HUESAT_SATS + si) * HUESAT_HUES + hi]
    };
    let mix = |a: [f32; 3], b: [f32; 3], t: f32| -> [f32; 3] {
        [
            a[0] + (b[0] - a[0]) * t,
            a[1] + (b[1] - a[1]) * t,
            a[2] + (b[2] - a[2]) * t,
        ]
    };
    let v0s0 = mix(at(h0, s0, 0), at(h1, s0, 0), fh);
    let v0s1 = mix(at(h0, s1, 0), at(h1, s1, 0), fh);
    let v1s0 = mix(at(h0, s0, 1), at(h1, s0, 1), fh);
    let v1s1 = mix(at(h0, s1, 1), at(h1, s1, 1), fh);
    let v0 = mix(v0s0, v0s1, fs);
    let v1 = mix(v1s0, v1s1, fs);
    let d = mix(v0, v1, fv);
    hsv_to_rgb(
        h + d[0] / 360.0,
        (s * d[1]).max(0.0),
        (v * d[2]).max(0.0),
    )
}

pub fn look(ccm: [f32; 9], saturation: f32, hue_degrees: f32) -> [f32; 9] {
    let luma = [0.2126f32, 0.7152, 0.0722];
    let (sin, cos) = hue_degrees.to_radians().sin_cos();
    let k = 1.0 / 3f32.sqrt();
    // Rodrigues: rotation about (1, 1, 1).
    let rotation = [
        cos + k * k * (1.0 - cos),
        k * k * (1.0 - cos) - k * sin,
        k * k * (1.0 - cos) + k * sin,
        k * k * (1.0 - cos) + k * sin,
        cos + k * k * (1.0 - cos),
        k * k * (1.0 - cos) - k * sin,
        k * k * (1.0 - cos) - k * sin,
        k * k * (1.0 - cos) + k * sin,
        cos + k * k * (1.0 - cos),
    ];
    // look = grey + saturation x rotation x (colour - grey), grey = luma . colour.
    let mut matrix = [0f32; 9];
    for row in 0..3 {
        for column in 0..3 {
            let chroma: f32 = (0..3)
                .map(|inner| {
                    rotation[row * 3 + inner]
                        * (if inner == column { 1.0 } else { 0.0 } - luma[column])
                })
                .sum();
            matrix[row * 3 + column] = luma[column] + saturation * chroma;
        }
    }
    let mut out = [0f32; 9];
    for row in 0..3 {
        for column in 0..3 {
            out[row * 3 + column] = (0..3)
                .map(|inner| matrix[row * 3 + inner] * ccm[inner * 3 + column])
                .sum();
        }
    }
    out
}

pub fn srgb(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

/// A 2D affine map of continuous pixel coordinates.
#[derive(Clone, Copy, Debug)]
struct Affine {
    a: f32,
    b: f32,
    tx: f32,
    c: f32,
    d: f32,
    ty: f32,
}

impl Affine {
    const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        tx: 0.0,
        c: 0.0,
        d: 1.0,
        ty: 0.0,
    };

    fn apply(self, x: f32, y: f32) -> (f32, f32) {
        (
            self.a * x + self.b * y + self.tx,
            self.c * x + self.d * y + self.ty,
        )
    }

    fn inverse(self) -> Option<Self> {
        let det = self.a * self.d - self.b * self.c;
        if !det.is_finite() || det.abs() < 1e-12 {
            return None;
        }
        let a = self.d / det;
        let b = -self.b / det;
        let c = -self.c / det;
        let d = self.a / det;
        Some(Self {
            a,
            b,
            tx: -(a * self.tx + b * self.ty),
            c,
            d,
            ty: -(c * self.tx + d * self.ty),
        })
    }
}

/// Undoes the wide lens's barrel distortion on an upright BGRA preview using
/// the module's calibration mesh. The preview may be cropped and subsampled
/// by `zoom` and the preview step.
pub fn undistort_preview(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    camera: &Camera,
    zoom: f32,
) {
    if camera.distortion.is_none() {
        return;
    }
    let cells_x = camera.width as usize / 2;
    let cells_y = camera.height as usize / 2;
    let (seen_x, seen_y) = cropped(cells_x, cells_y, zoom);
    let (first_x, first_y) = ((cells_x - seen_x) / 2, (cells_y - seen_y) / 2);
    let step = seen_x.div_ceil(preview_cells(camera)).max(1);
    let cells_w = seen_x / step;
    let cells_h = seen_y / step;
    let (out_w, out_h) = turned(cells_w, cells_h, camera.rotation);
    if out_w != width || out_h != height {
        return;
    }
    let out_wf = width as f32;
    let cells_wf = cells_w as f32;
    let cells_hf = cells_h as f32;
    let first_x = first_x as f32;
    let first_y = first_y as f32;
    let step = step as f32;
    let mirror = camera.mirror;
    let rotation = camera.rotation;
    let to_full = |ox: f32, oy: f32| -> (f32, f32) {
        let ux = if mirror { out_wf - ox } else { ox };
        let uy = oy;
        let (xc, yc) = match rotation {
            90 => (uy, cells_hf - ux),
            180 => (cells_wf - ux, cells_hf - uy),
            270 => (cells_wf - uy, ux),
            _ => (ux, uy),
        };
        (
            2.0 * step * xc + (2.0 * first_x - step + 1.0),
            2.0 * step * yc + (2.0 * first_y - step + 1.0),
        )
    };
    let origin = to_full(0.0, 0.0);
    let along_x = to_full(1.0, 0.0);
    let along_y = to_full(0.0, 1.0);
    let forward = Affine {
        a: along_x.0 - origin.0,
        b: along_y.0 - origin.0,
        tx: origin.0,
        c: along_x.1 - origin.1,
        d: along_y.1 - origin.1,
        ty: origin.1,
    };
    let Some(backward) = forward.inverse() else {
        return;
    };
    undistort_pixels(pixels, width, height, 4, camera, forward, backward);
}

/// Lens distortion correction for a full upright RGB photo, before cropping
/// or scaling for zoom and output size. The calibration mesh is in the raw
/// sensor frame, so upright photo coordinates are mapped to it and back.
pub fn undistort_rgb(pixels: &mut [u8], width: usize, height: usize, camera: &Camera) {
    if camera.distortion.is_none() {
        return;
    }
    let (out_w, out_h) = turned(camera.width as usize, camera.height as usize, camera.rotation);
    if out_w != width || out_h != height {
        return;
    }
    let raw_w = camera.width as f32;
    let raw_h = camera.height as f32;
    let rotation = camera.rotation;
    let to_upright = |rx: f32, ry: f32| -> (f32, f32) {
        match rotation {
            90 => (raw_h - ry, rx),
            180 => (raw_w - rx, raw_h - ry),
            270 => (ry, raw_w - rx),
            _ => (rx, ry),
        }
    };
    let origin = to_upright(0.0, 0.0);
    let along_x = to_upright(1.0, 0.0);
    let along_y = to_upright(0.0, 1.0);
    let upright = Affine {
        a: along_x.0 - origin.0,
        b: along_y.0 - origin.0,
        tx: origin.0,
        c: along_x.1 - origin.1,
        d: along_y.1 - origin.1,
        ty: origin.1,
    };
    let Some(to_raw) = upright.inverse() else {
        return;
    };
    undistort_pixels(pixels, width, height, 3, camera, to_raw, upright);
}

fn undistort_pixels(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    channels: usize,
    camera: &Camera,
    to_full: Affine,
    from_full: Affine,
) {
    let Some(d) = &camera.distortion else {
        return;
    };
    if width < 2
        || height < 2
        || pixels.len() < width * height * channels
        || d.cols < 2
        || d.rows < 2
        || d.x.len() != d.cols * d.rows
        || d.y.len() != d.cols * d.rows
        || !d.fx.is_finite()
        || !d.fy.is_finite()
        || d.fx == 0.0
        || d.fy == 0.0
        || !d.dx.is_finite()
        || !d.dy.is_finite()
        || d.dx == 0.0
        || d.dy == 0.0
    {
        return;
    }
    let source = pixels.to_vec();
    let source_bytes: &[u8] = &source;
    let max_x = width - 1;
    let max_y = height - 1;
    let grid_x = (d.cols - 1) as f32;
    let grid_y = (d.rows - 1) as f32;
    let row_bytes = width * channels;
    let threads = worker_threads(height);
    let band = height.div_ceil(threads);
    let pixels = &mut pixels[..height * row_bytes];
    std::thread::scope(|scope| {
        for (band_index, out) in pixels.chunks_mut(band * row_bytes).enumerate() {
            let y_start = band_index * band;
            let y_end = y_start + out.len() / row_bytes;
            scope.spawn(move || {
                for oy in y_start..y_end {
                    let out_row = &mut out[(oy - y_start) * row_bytes..][..row_bytes];
                    for ox in 0..width {
                        let (full_x, full_y) =
                            to_full.apply(ox as f32 + 0.5, oy as f32 + 0.5);
                        let u = (full_x - d.cx) / d.fx;
                        let v = (full_y - d.cy) / d.fy;
                        let gx = ((u - d.x0) / d.dx).clamp(0.0, grid_x);
                        let gy = ((v - d.y0) / d.dy).clamp(0.0, grid_y);
                        let ix = gx.floor() as usize;
                        let iy = gy.floor() as usize;
                        let ix1 = (ix + 1).min(d.cols - 1);
                        let iy1 = (iy + 1).min(d.rows - 1);
                        let tx = gx - ix as f32;
                        let ty = gy - iy as f32;
                        let grid = |values: &[f32]| {
                            let a = values[iy * d.cols + ix];
                            let b = values[iy * d.cols + ix1];
                            let c = values[iy1 * d.cols + ix];
                            let e = values[iy1 * d.cols + ix1];
                            (a * (1.0 - tx) + b * tx) * (1.0 - ty)
                                + (c * (1.0 - tx) + e * tx) * ty
                        };
                        let xs = grid(&d.x);
                        let ys = grid(&d.y);
                        let source_x = d.cx + xs * d.fx;
                        let source_y = d.cy + ys * d.fy;
                        let (pixel_x, pixel_y) = from_full.apply(source_x, source_y);
                        let x = (pixel_x - 0.5).clamp(0.0, max_x as f32);
                        let y = (pixel_y - 0.5).clamp(0.0, max_y as f32);
                        let x0 = x.floor() as usize;
                        let y0 = y.floor() as usize;
                        let x1 = (x0 + 1).min(max_x);
                        let y1 = (y0 + 1).min(max_y);
                        let fx = x - x0 as f32;
                        let fy = y - y0 as f32;
                        let i00 = (y0 * width + x0) * channels;
                        let i10 = (y0 * width + x1) * channels;
                        let i01 = (y1 * width + x0) * channels;
                        let i11 = (y1 * width + x1) * channels;
                        let dest = &mut out_row[ox * channels..][..channels];
                        for channel in 0..channels {
                            let top = f32::from(source_bytes[i00 + channel]) * (1.0 - fx)
                                + f32::from(source_bytes[i10 + channel]) * fx;
                            let bottom = f32::from(source_bytes[i01 + channel]) * (1.0 - fx)
                                + f32::from(source_bytes[i11 + channel]) * fx;
                            dest[channel] = (top * (1.0 - fy) + bottom * fy)
                                .round()
                                .clamp(0.0, 255.0)
                                as u8;
                        }
                    }
                }
            });
        }
    });
}

/// Applies an EIS crop and sub-pixel shift/roll to an upright BGRA frame:
/// samples from the centre `1 / crop` of the source, shifted by `(dx, dy)`
/// output pixels and rotated by `roll` radians.
pub fn stabilize_bgra(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    dx: f32,
    dy: f32,
    roll: f32,
    crop: f32,
) {
    const CHANNELS: usize = 4;
    if width < 3
        || height < 3
        || pixels.len() < width * height * CHANNELS
        || !crop.is_finite()
        || crop <= 1.0
        || !dx.is_finite()
        || !dy.is_finite()
        || !roll.is_finite()
    {
        return;
    }
    let source = pixels[..width * height * CHANNELS].to_vec();
    let source_bytes: &[u8] = &source;
    let max_x = width - 1;
    let max_y = height - 1;
    let cx = (width as f32 - 1.0) * 0.5;
    let cy = (height as f32 - 1.0) * 0.5;
    let (sin, cos) = (-roll).sin_cos();
    let inv_crop = 1.0 / crop;
    let row_bytes = width * CHANNELS;
    let threads = worker_threads(height);
    let band = height.div_ceil(threads);
    let pixels = &mut pixels[..height * row_bytes];
    std::thread::scope(|scope| {
        for (band_index, out) in pixels.chunks_mut(band * row_bytes).enumerate() {
            let y_start = band_index * band;
            let y_end = y_start + out.len() / row_bytes;
            scope.spawn(move || {
                for oy in y_start..y_end {
                    let out_row = &mut out[(oy - y_start) * row_bytes..][..row_bytes];
                    let y = oy as f32 - cy;
                    for ox in 0..width {
                        let x = ox as f32 - cx;
                        let rx = cos * x - sin * y;
                        let ry = sin * x + cos * y;
                        let sx = (cx + (rx - dx) * inv_crop).clamp(0.0, max_x as f32);
                        let sy = (cy + (ry - dy) * inv_crop).clamp(0.0, max_y as f32);
                        let x0 = sx.floor() as usize;
                        let y0 = sy.floor() as usize;
                        let x1 = (x0 + 1).min(max_x);
                        let y1 = (y0 + 1).min(max_y);
                        let fx = sx - x0 as f32;
                        let fy = sy - y0 as f32;
                        let i00 = (y0 * width + x0) * CHANNELS;
                        let i10 = (y0 * width + x1) * CHANNELS;
                        let i01 = (y1 * width + x0) * CHANNELS;
                        let i11 = (y1 * width + x1) * CHANNELS;
                        let dest = &mut out_row[ox * CHANNELS..][..CHANNELS];
                        for channel in 0..CHANNELS {
                            let top = f32::from(source_bytes[i00 + channel]) * (1.0 - fx)
                                + f32::from(source_bytes[i10 + channel]) * fx;
                            let bottom = f32::from(source_bytes[i01 + channel]) * (1.0 - fx)
                                + f32::from(source_bytes[i11 + channel]) * fx;
                            dest[channel] = (top * (1.0 - fy) + bottom * fy)
                                .round()
                                .clamp(0.0, 255.0)
                                as u8;
                        }
                    }
                }
            });
        }
    });
}

/// How many worker threads to split a preview frame's pixel work across.
fn worker_threads(rows: usize) -> usize {
    std::thread::available_parallelism()
        .map(|threads| threads.get())
        .unwrap_or(1)
        .clamp(1, 8)
        .min(rows.max(1))
}

/// Denoise, sharpen and normalized noise level for a sensitivity (analogue
/// times digital gain). Dark, high-gain frames trade sharpening for stronger
/// noise reduction; the tiny macro sensor gets a little more still.
/// When the calibration carries stock ASF/ANR hints, its gain band sets the
/// sharpening target and denoise floor instead of the generic curve.
pub fn finish_strengths(
    camera: &Camera,
    sensitivity: f32,
    gain: f32,
) -> (f32, f32, f32) {
    let macro_camera = camera.role == Some(crate::camera::Role::Macro);
    let noise = (sensitivity.max(1.0).log2() / 7.0).clamp(0.0, 1.0);
    let mut denoise = 0.30 + 0.60 * noise;
    let mut sharpen = 0.72 - 0.58 * noise;
    if macro_camera {
        denoise = (denoise + 0.08).min(0.96);
        sharpen = (sharpen - 0.06).max(0.08);
    }
    // Full-resolution 50MP frames carry more per-pixel noise than the
    // 16-frame binned burst, but the burst now takes extra full-res frames in
    // dim light. Apply the extra 50MP denoise only in proportion to noise so
    // well-lit 50MP photos keep stock-level detail/sharpness instead of
    // being smoothed as heavily as night frames.
    if camera.width >= 7000 || camera.height >= 5000 {
        denoise = (denoise + 0.10 * noise).min(0.97);
        sharpen = (sharpen * (1.0 - 0.12 * noise)).max(0.08);
    }
    if !camera.colour.finish.is_empty() {
        let chosen = camera
            .colour
            .finish
            .iter()
            .find(|f| gain >= f.gain[0] && gain <= f.gain[1])
            .or_else(|| {
                camera.colour.finish.iter().min_by(|a, b| {
                    let da = if gain < a.gain[0] { a.gain[0] - gain } else if gain > a.gain[1] { gain - a.gain[1] } else { 0.0 };
                    let db = if gain < b.gain[0] { b.gain[0] - gain } else if gain > b.gain[1] { gain - b.gain[1] } else { 0.0 };
                    da.total_cmp(&db)
                })
            });
        if let Some(f) = chosen {
            // Stock ASF still sharpens at high gain, paired with stock ANR.
            let target = f.sharpen * (1.0 - 0.35 * noise);
            sharpen = target.max(0.08);
            denoise = denoise.max(f.denoise);
            if macro_camera {
                denoise = (denoise + 0.04).min(0.96);
            }
        }
    }
    (sharpen, denoise, noise)
}

/// Finishes a display-encoded RGB image: gentle edge-preserving noise
/// reduction in flat areas and an unsharp mask on luma where there is detail.
pub fn finish_rgb(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    sharpen: f32,
    denoise: f32,
    noise: f32,
) {
    finish_pixels(pixels, width, height, 3, 0, 2, sharpen, denoise, noise);
}

/// The same finish for a BGRA preview buffer.
pub fn finish_bgra(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    sharpen: f32,
    denoise: f32,
    noise: f32,
) {
    finish_pixels(pixels, width, height, 4, 2, 0, sharpen, denoise, noise);
}

#[allow(clippy::too_many_arguments)]
fn finish_pixels(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    channels: usize,
    red: usize,
    blue: usize,
    sharpen: f32,
    denoise: f32,
    noise: f32,
) {
    if width < 3 || height < 3 || pixels.len() < width * height * channels {
        return;
    }
    let row_bytes = width * channels;
    let original = pixels[..height * row_bytes].to_vec();
    let luma: Vec<i16> = original
        .chunks_exact(channels)
        .map(|p| {
            ((i32::from(p[red]) * 77 + i32::from(p[1]) * 150 + i32::from(p[blue]) * 29) >> 8)
                as i16
        })
        .collect();
    let flat_limit = 4.0 + denoise * 24.0 + noise * 14.0;
    let chroma_mix = (noise * 0.78).clamp(0.0, 0.88);
    let threads = worker_threads(height);
    let band = height.div_ceil(threads);
    let pixels = &mut pixels[..height * row_bytes];
    let original_bytes: &[u8] = &original;
    let luma_values: &[i16] = &luma;
    std::thread::scope(|scope| {
        for (band_index, out) in pixels.chunks_mut(band * row_bytes).enumerate() {
            let y_start = band_index * band;
            let y_end = y_start + out.len() / row_bytes;
            scope.spawn(move || {
                let first = y_start.max(1);
                let last = y_end.min(height - 1);
                for y in first..last {
                    let out_row = &mut out[(y - y_start) * row_bytes..][..row_bytes];
                    for x in 1..width - 1 {
                        let at = y * width + x;
                        let center = i32::from(luma_values[at]);
                        let left = i32::from(luma_values[at - 1]);
                        let right = i32::from(luma_values[at + 1]);
                        let up = i32::from(luma_values[at - width]);
                        let down = i32::from(luma_values[at + width]);
                        let variation = ((left - center).abs()
                            + (right - center).abs()
                            + (up - center).abs()
                            + (down - center).abs()) as f32
                            / 4.0;
                        let pixel = at * channels;
                        if variation <= flat_limit {
                            // Flat area: blend each colour channel with its 3x3
                            // mean, taking out both luminance and chroma noise.
                            for channel in [red, 1, blue] {
                                let mut sum = 0i32;
                                for dy in [0usize, 1, 2] {
                                    for dx in [0usize, 1, 2] {
                                        let neighbor = ((y + dy - 1) * width + (x + dx - 1))
                                            * channels
                                            + channel;
                                        sum += i32::from(original_bytes[neighbor]);
                                    }
                                }
                                let old = f32::from(original_bytes[pixel + channel]);
                                let average = sum as f32 / 9.0;
                                let value = (old + (average - old) * denoise).round();
                                out_row[x * channels + channel] =
                                    value.clamp(0.0, 255.0) as u8;
                            }
                            continue;
                        }
                        let sum = left
                            + right
                            + up
                            + down
                            + i32::from(luma_values[at - width - 1])
                            + i32::from(luma_values[at - width + 1])
                            + i32::from(luma_values[at + width - 1])
                            + i32::from(luma_values[at + width + 1])
                            + center;
                        let average = sum as f32 / 9.0;
                        let base = center as f32;
                        let detail = base - average;
                        let delta = if detail.abs() > 1.5 {
                            (detail * sharpen).round() as i32
                        } else {
                            0
                        };
                        if delta == 0 && chroma_mix <= 0.0 {
                            continue;
                        }
                        let mut sums = [0i32; 3];
                        for (index, channel) in [red, 1, blue].into_iter().enumerate() {
                            let mut total = 0i32;
                            for dy in [0usize, 1, 2] {
                                for dx in [0usize, 1, 2] {
                                    let neighbor = ((y + dy - 1) * width + (x + dx - 1))
                                        * channels
                                        + channel;
                                    total += i32::from(original_bytes[neighbor]);
                                }
                            }
                            sums[index] = total;
                        }
                        let averages = [
                            sums[0] as f32 / 9.0,
                            sums[1] as f32 / 9.0,
                            sums[2] as f32 / 9.0,
                        ];
                        let average_luma =
                            (77.0 * averages[0] + 150.0 * averages[1] + 29.0 * averages[2])
                                / 256.0;
                        for (index, channel) in [red, 1, blue].into_iter().enumerate() {
                            let old = f32::from(original_bytes[pixel + channel]);
                            // Keep the original luma detail, but replace the
                            // chroma with the neighbourhood's so bright gain
                            // does not leave coloured speckle at edges.
                            let kept = averages[index] + (base - average_luma);
                            let mixed = old + (kept - old) * chroma_mix;
                            let value = (mixed + delta as f32).round().clamp(0.0, 255.0) as u8;
                            out_row[x * channels + channel] = value;
                        }
                    }
                }
            });
        }
    });
}

/// CPU fallback for a Quad Bayer sensor: the block grid (one value per 2x2
/// same-colour block) is a normal Bayer mosaic, demosaiced here with
/// bilinear neighbours. Every full-resolution pixel is then uploaded from its
/// own colour block as brightness detail.
#[allow(clippy::too_many_arguments)]
fn preview_quad(
    data: &[u8],
    stride: usize,
    camera: &Camera,
    rendering: &Rendering,
    digital: f32,
    zoom: f32,
    tone: &Tone,
) -> (Preview, Stats) {
    let cells_x = camera.width as usize / 2;
    let cells_y = camera.height as usize / 2;
    let (seen_x, seen_y) = cropped(cells_x, cells_y, zoom);
    let (first_x, first_y) = ((cells_x - seen_x) / 2, (cells_y - seen_y) / 2);
    let step = seen_x.div_ceil(preview_cells(camera)).max(1);
    let width = seen_x / step;
    let height = seen_y / step;
    let (out_width, out_height) = turned(width, height, camera.rotation);
    let mut bgra = vec![255u8; out_width * out_height * 4];

    let mut means = vec![0f32; cells_x * cells_y];
    let mut maxs = vec![0u16; cells_x * cells_y];
    for by in 0..cells_y {
        let rows = [
            &data[(2 * by) * stride..][..stride],
            &data[(2 * by + 1) * stride..][..stride],
        ];
        for bx in 0..cells_x {
            let values = [
                camera.sample(rows[0], 2 * bx),
                camera.sample(rows[0], 2 * bx + 1),
                camera.sample(rows[1], 2 * bx),
                camera.sample(rows[1], 2 * bx + 1),
            ];
            let at = by * cells_x + bx;
            means[at] = (values[0] + values[1] + values[2] + values[3]) * 0.25;
            let brightest = values.into_iter().fold(0.0f32, f32::max);
            maxs[at] = brightest.round().clamp(0.0, 65535.0) as u16;
        }
    }
    let cell = camera.bayer.cell();
    let mut channel_of = [[1usize; 2]; 2];
    channel_of[cell[0].1][cell[0].0] = 0;
    channel_of[cell[3].1][cell[3].0] = 2;
    let mean_at = |bx: isize, by: isize| -> f32 {
        let x = bx.clamp(0, cells_x as isize - 1) as usize;
        let y = by.clamp(0, cells_y as isize - 1) as usize;
        means[y * cells_x + x]
    };

    let black = camera.black;
    let scale = 1.0 / (1023.0 - black);
    let clip = camera.clip;
    let knee = clip - CLIP_RAMP;
    let inv_clip_ramp = 1.0 / CLIP_RAMP;
    let [wr, wg, wb] = rendering.wb;
    let m = rendering.ccm;
    let has_shading = !camera.colour.shading.is_empty();
    let mut shader = Shader::new(cells_x);
    let mut zones = vec![[0f64; 3]; ZONES_X * ZONES_Y];
    let mut counts = vec![0u32; ZONES_X * ZONES_Y];
    let mut histogram = [0u32; 256];
    let mut luminance = 0f64;

    for y in 0..height {
        let cell_y = first_y + y * step;
        let by = cell_y;
        if has_shading {
            shader.row(&rendering.shading, by, cells_y);
        }
        let zy = y * ZONES_Y / height;
        for x in 0..width {
            let cell_x = first_x + x * step;
            let bx = cell_x;
            let own = channel_of[by % 2][bx % 2];
            let centre = mean_at(bx as isize, by as isize);
            let left = mean_at(bx as isize - 1, by as isize);
            let right = mean_at(bx as isize + 1, by as isize);
            let up = mean_at(bx as isize, by as isize - 1);
            let down = mean_at(bx as isize, by as isize + 1);
            let ul = mean_at(bx as isize - 1, by as isize - 1);
            let ur = mean_at(bx as isize + 1, by as isize - 1);
            let dl = mean_at(bx as isize - 1, by as isize + 1);
            let dr = mean_at(bx as isize + 1, by as isize + 1);
            let (mut rd, mut gd, mut bd) = (centre, centre, centre);
            if own == 0 {
                gd = (left + right + up + down) * 0.25;
                bd = (ul + ur + dl + dr) * 0.25;
            } else if own == 2 {
                gd = (left + right + up + down) * 0.25;
                rd = (ul + ur + dl + dr) * 0.25;
            } else if channel_of[by % 2][(bx + 1) % 2] == 0 {
                rd = (left + right) * 0.5;
                bd = (up + down) * 0.5;
            } else {
                bd = (left + right) * 0.5;
                rd = (up + down) * 0.5;
            }
            let shade = if has_shading {
                shader.at(cell_x)
            } else {
                [1.0; 3]
            };
            let r = (rd - black).max(0.0) * scale * shade[0];
            let g = (gd - black).max(0.0) * scale * shade[1];
            let b = (bd - black).max(0.0) * scale * shade[2];
            let brightest = maxs[by * cells_x + bx] as f32;
            let clipped = [
                own == 0 && brightest >= knee,
                own == 1 && brightest >= knee,
                own == 2 && brightest >= knee,
            ];
            let mut rgb = [
                lift(r * wr, digital),
                lift(g * wg, digital),
                lift(b * wb, digital),
            ];
            luminance += (0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]) as f64;
            if brightest < clip {
                let zone = zy * ZONES_X + x * ZONES_X / width;
                zones[zone][0] += r as f64;
                zones[zone][1] += g as f64;
                zones[zone][2] += b as f64;
                counts[zone] += 1;
            }
            let hbin = (((brightest - black).max(0.0) * scale * 255.0) as usize).min(255);
            histogram[hbin] += 1;
            if brightest > knee {
                let clipping = ((brightest - knee) * inv_clip_ramp).min(1.0);
                rgb = clipped_light(rgb, clipped, clipping);
            }
            let [red, green, blue] = tone.display([
                m[0] * rgb[0] + m[1] * rgb[1] + m[2] * rgb[2],
                m[3] * rgb[0] + m[4] * rgb[1] + m[5] * rgb[2],
                m[6] * rgb[0] + m[7] * rgb[1] + m[8] * rgb[2],
            ]);
            let (ox, oy) = place(x, y, width, height, camera.rotation, camera.mirror);
            let at = (oy * out_width + ox) * 4;
            bgra[at] = blue;
            bgra[at + 1] = green;
            bgra[at + 2] = red;
        }
    }
    let cells = (width * height) as u32;
    let stats = stats_from_raw(&histogram, zones, counts, luminance, cells);
    (
        Preview {
            width: out_width,
            height: out_height,
            bgra,
        },
        stats,
    )
}

/// Renders frame `data` (`stride` bytes a row) of `camera` to an
/// upright preview with `rendering` and `digital` gain, and gathers its
/// statistics. `zoom` crops the middle of the frame: the preview and the
/// statistics see only what the photo will.
#[allow(clippy::too_many_arguments)]
pub fn preview(
    data: &[u8],
    stride: usize,
    camera: &Camera,
    rendering: &Rendering,
    digital: f32,
    zoom: f32,
    tone: &Tone,
) -> (Preview, Stats) {
    if camera.quad_bayer {
        return preview_quad(data, stride, camera, rendering, digital, zoom, tone);
    }
    let cells_x = camera.width as usize / 2;
    let cells_y = camera.height as usize / 2;
    let (seen_x, seen_y) = cropped(cells_x, cells_y, zoom);
    let (first_x, first_y) = ((cells_x - seen_x) / 2, (cells_y - seen_y) / 2);
    let step = seen_x.div_ceil(preview_cells(camera)).max(1);
    let width = seen_x / step;
    let height = seen_y / step;
    let (out_width, out_height) = turned(width, height, camera.rotation);
    let cell = camera.bayer.cell();
    let black = camera.black;
    let scale = 1.0 / (1023.0 - black);
    let hist_scale = scale * 255.0;
    let clip = camera.clip;
    let knee = clip - CLIP_RAMP;
    let inv_clip_ramp = 1.0 / CLIP_RAMP;
    let [wr, wg, wb] = rendering.wb;
    let m = rendering.ccm;
    let has_shading = !camera.colour.shading.is_empty();
    let is_mtk = matches!(camera.pipeline, Pipeline::MtkSeninf { .. });
    let zone_of_x: Vec<usize> = (0..width).map(|x| x * ZONES_X / width).collect();

    // When lens shading is flat (untuned), precompute black subtraction,
    // scaling, white balance, and digital-gain lift for every 10-bit code so
    // the inner pixel loop does zero float divisions.
    let mut lut_r = [0f32; 1024];
    let mut lut_g = [0f32; 2047];
    let mut lut_b = [0f32; 1024];
    let mut hist_bin = [0u8; 1024];
    for code in 0..1024usize {
        let norm = ((code as f32 - black).max(0.0)) * scale;
        lut_r[code] = lift(norm * wr, digital);
        lut_b[code] = lift(norm * wb, digital);
        hist_bin[code] = ((code as f32 - black).max(0.0) * hist_scale).min(255.0) as u8;
    }
    for (sum, slot) in lut_g.iter_mut().enumerate() {
        let norm = ((sum as f32 * 0.5 - black).max(0.0)) * scale;
        *slot = lift(norm * wg, digital);
    }

    // Dynamic work-stealing over output-row strips so big.LITTLE CPUs never
    // stall waiting on a slow core holding a large static slice.
    let workers = std::thread::available_parallelism()
        .map_or(1, |count| count.get())
        .clamp(1, 4)
        .min(out_height.max(1));
    let strip_rows = (out_height / 12).clamp(32, 96);
    let mut bgra = vec![255u8; out_width * out_height * 4];
    let queue = std::sync::Mutex::new(bgra.chunks_mut(strip_rows * out_width * 4).enumerate());
    let black_u16 = black.round().clamp(0.0, 1023.0) as u16;
    let partials: Vec<_> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let queue = &queue;
            let zone_of_x = &zone_of_x;
            let lut_r = &lut_r;
            let lut_g = &lut_g;
            let lut_b = &lut_b;
            let hist_bin = &hist_bin;
            handles.push(scope.spawn(move || {
                const TILE: usize = 8;
                let mut zones = vec![[0f64; 3]; ZONES_X * ZONES_Y];
                let mut counts = vec![0u32; ZONES_X * ZONES_Y];
                let mut histogram = [0u32; 256];
                let mut luminance = 0f64;
                let mut shader = has_shading.then(|| Shader::new(cells_x));
                let rotated_90_270 = camera.rotation % 180 == 90;
                let mut tile: Vec<[u8; 4]> = Vec::new();
                let clip_u16 = clip as u16;
                let knee_u16 = knee as u16;

                loop {
                    let Some((strip, out_chunk)) = queue.lock().unwrap().next() else {
                        break;
                    };
                    let oy_start = strip * strip_rows;
                    let oy_end = (oy_start + strip_rows).min(out_height);
                    let (x_start, x_end, y_start, y_end) = match camera.rotation {
                        90 => (oy_start, oy_end, 0, height),
                        180 => (0, width, height - oy_end, height - oy_start),
                        270 => (width - oy_end, width - oy_start, 0, height),
                        _ => (0, width, oy_start, oy_end),
                    };
                    let band_w = x_end - x_start;
                    if rotated_90_270 {
                        tile.resize(TILE * band_w, [0; 4]);
                    }
                    let mut y0 = y_start;
                    while y0 < y_end {
                        let y1 = (y0 + TILE).min(y_end);
                        let tile_h = y1 - y0;
                        for y in y0..y1 {
                            let cell_y = first_y + y * step;
                            if let Some(shader) = &mut shader {
                                shader.row(&rendering.shading, cell_y, cells_y);
                            }
                            let top = cell_y * 2;
                            let rows = [
                                &data[top * stride..][..stride],
                                &data[(top + 1) * stride..][..stride],
                            ];
                            let zone_row = y * ZONES_Y / height * ZONES_X;
                            let mut row_zones = [[0f32; 3]; ZONES_X];
                            let mut row_zones_u32 = [[0u32; 3]; ZONES_X];
                            let mut row_counts = [0u32; ZONES_X];
                            let tile_row = if rotated_90_270 {
                                &mut tile[(y - y0) * band_w..][..band_w]
                            } else {
                                &mut [][..]
                            };
                            for x in x_start..x_end {
                                let cell_x = first_x + x * step;
                                let left = cell_x * 2;
                                let raw: [u16; 4] = if is_mtk {
                                    let s = |(dx, dy): (usize, usize)| {
                                        let off = (left + dx) * 2;
                                        let row = rows[dy];
                                        (u16::from_le_bytes([row[off], row[off + 1]]) >> 4)
                                            .min(1023)
                                    };
                                    [s(cell[0]), s(cell[1]), s(cell[2]), s(cell[3])]
                                } else {
                                    let s = |(dx, dy): (usize, usize)| {
                                        let px = left + dx;
                                        let row = rows[dy];
                                        let group = (px >> 2) * 5;
                                        let sub = px & 3;
                                        let low = (row[group + 4] >> (sub * 2)) & 3;
                                        ((row[group + sub] as u16) << 2) | low as u16
                                    };
                                    [s(cell[0]), s(cell[1]), s(cell[2]), s(cell[3])]
                                };
                                let brightest = raw[0].max(raw[1]).max(raw[2]).max(raw[3]);
                                let mut rgb = if let Some(shader) = &shader {
                                    let [sr, sg, sb] = shader.at(cell_x);
                                    let r = (raw[0] as f32 - black).max(0.0) * scale * sr;
                                    let g = (((raw[1] + raw[2]) as f32) * 0.5 - black).max(0.0)
                                        * scale
                                        * sg;
                                    let b = (raw[3] as f32 - black).max(0.0) * scale * sb;
                                    if brightest < clip_u16 {
                                        let zone = zone_of_x[x];
                                        row_zones[zone][0] += r;
                                        row_zones[zone][1] += g;
                                        row_zones[zone][2] += b;
                                        row_counts[zone] += 1;
                                    }
                                    [
                                        lift(r * wr, digital),
                                        lift(g * wg, digital),
                                        lift(b * wb, digital),
                                    ]
                                } else {
                                    let g_sum = raw[1] + raw[2];
                                    if brightest < clip_u16 {
                                        let zone = zone_of_x[x];
                                        row_zones_u32[zone][0] +=
                                            raw[0].saturating_sub(black_u16) as u32;
                                        row_zones_u32[zone][1] +=
                                            g_sum.saturating_sub(black_u16 * 2) as u32;
                                        row_zones_u32[zone][2] +=
                                            raw[3].saturating_sub(black_u16) as u32;
                                        row_counts[zone] += 1;
                                    }
                                    [
                                        lut_r[raw[0] as usize],
                                        lut_g[g_sum as usize],
                                        lut_b[raw[3] as usize],
                                    ]
                                };
                                luminance +=
                                    (0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]) as f64;
                                if brightest > knee_u16 {
                                    let clipping =
                                        ((brightest as f32 - knee) * inv_clip_ramp).min(1.0);
                                    let clipped = [
                                        raw[0] >= knee_u16,
                                        raw[1] >= knee_u16 || raw[2] >= knee_u16,
                                        raw[3] >= knee_u16,
                                    ];
                                    rgb = clipped_light(rgb, clipped, clipping);
                                }
                                let [r, g, b] = rgb;
                                histogram[hist_bin[brightest as usize] as usize] += 1;
                                let [red, green, blue] = tone.display([
                                    m[0] * r + m[1] * g + m[2] * b,
                                    m[3] * r + m[4] * g + m[5] * b,
                                    m[6] * r + m[7] * g + m[8] * b,
                                ]);
                                if rotated_90_270 {
                                    tile_row[x - x_start] = [blue, green, red, 255];
                                } else {
                                    let (ox, oy) =
                                        place(x, y, width, height, camera.rotation, camera.mirror);
                                    let at = ((oy - oy_start) * out_width + ox) * 4;
                                    out_chunk[at] = blue;
                                    out_chunk[at + 1] = green;
                                    out_chunk[at + 2] = red;
                                }
                            }
                            if has_shading {
                                for zone in 0..ZONES_X {
                                    for channel in 0..3 {
                                        zones[zone_row + zone][channel] +=
                                            row_zones[zone][channel] as f64;
                                    }
                                    counts[zone_row + zone] += row_counts[zone];
                                }
                            } else {
                                let s = scale as f64;
                                for zone in 0..ZONES_X {
                                    if row_counts[zone] != 0 {
                                        zones[zone_row + zone][0] +=
                                            row_zones_u32[zone][0] as f64 * s;
                                        zones[zone_row + zone][1] +=
                                            row_zones_u32[zone][1] as f64 * (0.5 * s);
                                        zones[zone_row + zone][2] +=
                                            row_zones_u32[zone][2] as f64 * s;
                                        counts[zone_row + zone] += row_counts[zone];
                                    }
                                }
                            }
                        }
                        if rotated_90_270 {
                            let reverse_ox = (camera.rotation == 90) ^ camera.mirror;
                            for lx in 0..band_w {
                                let x = x_start + lx;
                                let oy = if camera.rotation == 90 {
                                    x
                                } else {
                                    width - 1 - x
                                };
                                let row_base = (oy - oy_start) * out_width * 4;
                                if reverse_ox {
                                    let ox_start = height - y1;
                                    let dst_base = row_base + ox_start * 4;
                                    for ty in 0..tile_h {
                                        let px = tile[(tile_h - 1 - ty) * band_w + lx];
                                        out_chunk[dst_base + ty * 4..dst_base + ty * 4 + 4]
                                            .copy_from_slice(&px);
                                    }
                                } else {
                                    let dst_base = row_base + y0 * 4;
                                    for ty in 0..tile_h {
                                        let px = tile[ty * band_w + lx];
                                        out_chunk[dst_base + ty * 4..dst_base + ty * 4 + 4]
                                            .copy_from_slice(&px);
                                    }
                                }
                            }
                        }
                        y0 = y1;
                    }
                }
                (zones, counts, histogram, luminance)
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("preview worker panicked"))
            .collect()
    });

    let mut zones = vec![[0f64; 3]; ZONES_X * ZONES_Y];
    let mut counts = vec![0u32; ZONES_X * ZONES_Y];
    let mut histogram = [0u32; 256];
    let mut luminance = 0f64;
    for (p_zones, p_counts, p_hist, p_luma) in partials {
        for (dst, src) in zones.iter_mut().zip(p_zones) {
            for channel in 0..3 {
                dst[channel] += src[channel];
            }
        }
        for (dst, src) in counts.iter_mut().zip(p_counts) {
            *dst += src;
        }
        for (dst, src) in histogram.iter_mut().zip(p_hist) {
            *dst += src;
        }
        luminance += p_luma;
    }

    let cells = (width * height) as u32;
    let stats = stats_from_raw(&histogram, zones, counts, luminance, cells);
    (
        Preview {
            width: out_width,
            height: out_height,
            bgra,
        },
        stats,
    )
}

/// Builds `Stats` from gathered highlight histogram, zone colour sums/counts,
/// and total linear luminance over `cells` sampled Bayer cells.
pub fn stats_from_raw(
    histogram: &[u32; 256],
    zones: Vec<[f64; 3]>,
    counts: Vec<u32>,
    luminance: f64,
    cells: u32,
) -> Stats {
    let mut seen = 0;
    let mut high = 1.0;
    for (bin, count) in histogram.iter().enumerate() {
        seen += count;
        if seen as f32 >= cells as f32 * (1.0 - HIGHLIGHT_SHARE) {
            high = (bin as f32 + 1.0) / 256.0;
            break;
        }
    }
    Stats {
        mean: (luminance / cells.max(1) as f64) as f32,
        high,
        zones,
        counts,
    }
}

/// The upright size of the preview `preview` renders for `camera` at
/// `zoom`: what a recording receives as its input frames.
pub fn preview_size(camera: &Camera, zoom: f32) -> (usize, usize) {
    let cells_x = camera.width as usize / 2;
    let cells_y = camera.height as usize / 2;
    let (seen_x, seen_y) = cropped(cells_x, cells_y, zoom);
    let step = seen_x.div_ceil(preview_cells(camera)).max(1);
    turned(seen_x / step, seen_y / step, camera.rotation)
}

/// The most bytes a preview of `camera` takes, at any zoom: it is at most
/// `preview_cells(camera)` wide, in the frame's aspect.
pub fn largest_preview(camera: &Camera) -> usize {
    let cells_x = camera.width as usize / 2;
    let cells_y = camera.height as usize / 2;
    let width = cells_x.min(preview_cells(camera));
    let height = width * cells_y / cells_x.max(1) + 2;
    width * height * 4
}

/// The middle `1 / zoom` of `width` x `height`, in whole units.
pub fn cropped(width: usize, height: usize, zoom: f32) -> (usize, usize) {
    let zoom = zoom.max(1.0);
    (
        (width as f32 / zoom) as usize,
        (height as f32 / zoom) as usize,
    )
}

/// A cell some of whose channels (`clipped`) are near clipping, `clipping`
/// of the way: such a channel saw at least as much light as the channels
/// that held, and the light past it is shown. A near grey cell is a light
/// source and goes toward white; a saturated colour keeps its colour.
fn clipped_light(mut rgb: [f32; 3], clipped: [bool; 3], clipping: f32) -> [f32; 3] {
    let held = (0..3)
        .filter(|&channel| !clipped[channel])
        .fold(0f32, |a, channel| a.max(rgb[channel]));
    for channel in 0..3 {
        if clipped[channel] {
            rgb[channel] = rgb[channel].max(held);
        }
    }
    let strongest = rgb[0].max(rgb[1]).max(rgb[2]);
    let weakest = rgb[0].min(rgb[1]).min(rgb[2]);
    let grey = ((weakest / strongest.max(1e-6) - NEUTRAL_FROM) / (NEUTRAL_TO - NEUTRAL_FROM))
        .clamp(0.0, 1.0);
    let white = clipping * grey * grey * (3.0 - 2.0 * grey);
    rgb.map(|value| value + (TONE_RANGE - value) * white)
}

/// The exposure the meter asks for after `stats` were taken at `current`.
pub fn meter(stats: &Stats, current: Exposure, camera: &Camera) -> Option<Exposure> {
    let by_mean = TARGET_MEAN / stats.mean.max(1e-4);
    let by_highlights = HIGHLIGHT / stats.high.max(1e-4);
    let wanted = by_mean.min(by_highlights);
    if wanted < AE_DEAD_BAND && wanted > 1.0 / AE_DEAD_BAND {
        return None;
    }
    let factor = wanted.sqrt().clamp(1.0 / AE_STEP, AE_STEP);
    let next = Exposure::of(current.total(camera) * factor, camera);
    let changed = next.lines != current.lines
        || (next.gain - current.gain).abs() > 0.01
        || (next.digital - current.digital).abs() > 0.01;
    changed.then_some(next)
}

/// Moves `rendering` toward the white balance `stats` show.
/// Also sets the lens shading for that light at digital gain `digital`.
pub fn balance(stats: &Stats, rendering: &mut Rendering, colour: &Colour, sensitivity: f32, lux: f32) {
    rendering.shading = shading_at(colour, rendering.light, sensitivity, lux);
    let brightest = stats
        .zones
        .iter()
        .zip(&stats.counts)
        .filter(|(_, count)| **count > 0)
        .map(|(zone, &count)| zone[1] / count as f64)
        .fold(0.0f64, f64::max);
    if brightest <= 0.0 {
        return;
    }
    let brightness_weight = |g: f64| {
        let relative = (g / brightest).clamp(0.0, 1.0);
        relative * relative
    };
    let mut sum = [0f64; 3];
    for (zone, &count) in stats.zones.iter().zip(&stats.counts) {
        if count == 0 {
            continue;
        }
        let g = zone[1] / count as f64;
        if (g as f32) < ZONE_FLOOR {
            continue;
        }
        let (mut rg, mut bg) = ((zone[0] / zone[1]) as f32, (zone[2] / zone[1]) as f32);
        if colour.locus.is_empty() || project(colour, &mut rg, &mut bg).1 <= LOCUS_BAND {
            let weight = brightness_weight(g);
            for channel in 0..3 {
                sum[channel] += zone[channel] * weight;
            }
        }
    }
    if sum[1] <= 0.0 {
        // No zone inside the locus band (for example a frame filled with
        // saturated objects): weight each zone by how near it lies to the
        // illuminant locus and how bright it is, so coloured objects and
        // noisy shadows do not drag the grey world off to their own colour.
        for (zone, &count) in stats.zones.iter().zip(&stats.counts) {
            if count == 0 {
                continue;
            }
            let g = zone[1] / count as f64;
            if (g as f32) < ZONE_FLOOR {
                continue;
            }
            let (mut rg, mut bg) = ((zone[0] / zone[1]) as f32, (zone[2] / zone[1]) as f32);
            let distance = if colour.locus.is_empty() {
                0.0
            } else {
                project(colour, &mut rg, &mut bg).1
            };
            let distance = f64::from(distance);
            let weight =
                brightness_weight(g) / (distance * distance + 0.0025);
            for channel in 0..3 {
                sum[channel] += zone[channel] * weight;
            }
        }
        if sum[1] <= 0.0 {
            return;
        }
    }
    let (mut rg, mut bg) = ((sum[0] / sum[1]) as f32, (sum[2] / sum[1]) as f32);
    if !rg.is_finite() || !bg.is_finite() {
        return;
    }
    if colour.locus.is_empty() {
        // No tuning: grey world, shown as measured.
        let target = [1.0 / rg.clamp(0.05, 20.0), 1.0, 1.0 / bg.clamp(0.05, 20.0)];
        for channel in [0, 2] {
            let now = rendering.wb[channel].clamp(0.05, 20.0).ln();
            rendering.wb[channel] = (now + (target[channel].ln() - now) * AWB_SPEED).exp();
        }
        return;
    }
    if std::env::var_os("BRAUN_DEBUG_AWB").is_some() {
        static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 120 == 0 {
            eprintln!(
                "braun: awb raw rg={:.4} bg={:.4} light={:.1}",
                sum[0] / sum[1],
                sum[2] / sum[1],
                rendering.light
            );
        }
    }
    let light = project(colour, &mut rg, &mut bg).0;
    rendering.light += (light - rendering.light) * AWB_SPEED;
    rendering.ct = shown_ct(rendering.light);
    if let Some(wb) = wb_gain_at(colour, rendering.ct) {
        rendering.wb = wb;
    } else {
        let (rg, bg) = locus_at(colour, rendering.ct);
        rendering.wb = [1.0 / rg, 1.0, 1.0 / bg];
    }
    if std::env::var_os("BRAUN_DEBUG_AWB").is_some() {
        static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 120 == 1 {
            eprintln!(
                "braun: awb pick projected rg={:.4} bg={:.4} light={:.1} ct={:.1} wb={:.3}/{:.3}/{:.3}",
                rg, bg, light, rendering.ct, rendering.wb[0], rendering.wb[1], rendering.wb[2]
            );
        }
    }
    rendering.huesat = huesat_at(colour, rendering.ct);
    rendering.huesat3d = huesat3d_at(colour, rendering.ct);
    if rendering.huesat.is_some() || rendering.huesat3d.is_some() {
        rendering.ccm = ccm_at(colour, rendering.ct, lux);
    } else {
        let (sat, hue) = look_at(colour, rendering.ct);
        rendering.ccm = look(ccm_at(colour, rendering.ct, lux), sat, hue);
    }
}

/// The light a scene lit by `light` kelvin is shown as: itself when it is
/// cooler than `SHOWN_CT`, else moved `KEEP_WARM` of the way toward it, in
/// mired.
fn shown_ct(light: f32) -> f32 {
    if light >= SHOWN_CT {
        return light;
    }
    light + (SHOWN_CT - light) * KEEP_WARM
}

/// Stock CTEMPWB white balance gains at `ct` kelvin, linearly interpolated
/// in colour temperature as the original Oplus AWB does (clamped at the
/// table ends). `None` when the calibration has no CTEMPWB table.
fn wb_gain_at(colour: &Colour, ct: f32) -> Option<[f32; 3]> {
    let table = &colour.wb;
    if table.len() < 2 {
        return table.first().map(|w| [w.r, 1.0, w.b]);
    }
    if ct <= table[0].ct {
        return Some([table[0].r, 1.0, table[0].b]);
    }
    if ct >= table[table.len() - 1].ct {
        let last = &table[table.len() - 1];
        return Some([last.r, 1.0, last.b]);
    }
    let upper = table.iter().position(|w| w.ct >= ct)?;
    let (a, b) = (&table[upper - 1], &table[upper]);
    let t = ((ct - a.ct) / (b.ct - a.ct)).clamp(0.0, 1.0);
    Some([
        a.r + (b.r - a.r) * t,
        1.0,
        a.b + (b.b - a.b) * t,
    ])
}

/// The grey of the locus at `ct` kelvin, interpolated in mired.
fn locus_at(colour: &Colour, ct: f32) -> (f32, f32) {
    let locus = &colour.locus;
    let upper = locus
        .iter()
        .position(|point| point.ct >= ct)
        .unwrap_or(locus.len() - 1)
        .max(1);
    let (a, b) = (&locus[upper - 1], &locus[upper]);
    let t = ((ct - a.ct) / (b.ct - a.ct)).clamp(0.0, 1.0);
    (a.rg + (b.rg - a.rg) * t, a.bg + (b.bg - a.bg) * t)
}

/// Moves (`rg`, `bg`) onto the nearest point of the locus; returns that
/// point's colour temperature, interpolated in mired, and how far it moved.
fn project(colour: &Colour, rg: &mut f32, bg: &mut f32) -> (f32, f32) {
    let mut best = (f32::MAX, 0.0, 0.0, 0.0);
    for pair in colour.locus.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let (dx, dy) = (b.rg - a.rg, b.bg - a.bg);
        let t = (((*rg - a.rg) * dx + (*bg - a.bg) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        let (px, py) = (a.rg + t * dx, a.bg + t * dy);
        let distance = ((*rg - px).powi(2) + (*bg - py).powi(2)).sqrt();
        if distance < best.0 {
            // Stock AWB tables are keyed and interpolated linearly in CCT,
            // so project to a linear CCT too (not mired).
            let ct = a.ct + t * (b.ct - a.ct);
            best = (distance, px, py, ct);
        }
    }
    *rg = best.1;
    *bg = best.2;
    (best.3, best.0)
}

/// The colour matrix for a light of `ct` kelvin in lux band `lux`,
/// interpolated between the tuned ones for that band.
pub fn ccm_at(colour: &Colour, ct: f32, lux: f32) -> [f32; 9] {
    let all = &colour.ccms;
    if all.is_empty() {
        return [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
    }
    let indices = pick_band(all, lux, |ccm| ccm.lux);
    let mut ccms: Vec<&crate::camera::Ccm> = indices.into_iter().map(|i| &all[i]).collect();
    ccms.sort_by(|a, b| a.ct.total_cmp(&b.ct));
    if ccms.len() == 1 {
        return ccms[0].m;
    }
    let Some(upper) = ccms.iter().position(|ccm| ccm.ct >= ct) else {
        return ccms[ccms.len() - 1].m;
    };
    if upper == 0 {
        return ccms[0].m;
    }
    let (a, b) = (ccms[upper - 1], ccms[upper]);
    let t = ((ct - a.ct) / (b.ct - a.ct)).clamp(0.0, 1.0);
    std::array::from_fn(|index| a.m[index] + (b.m[index] - a.m[index]) * t)
}

/// How sharp `preview` is around (`x`, `y`), 0 to 1 across it: the green's
/// gradient over its mean, so exposure changes do not move it.
pub fn sharpness(preview: &Preview, x: f32, y: f32) -> f32 {
    sharpness_slice(&preview.bgra, preview.width, preview.height, x, y)
}

pub fn sharpness_slice(bgra: &[u8], width: usize, height: usize, x: f32, y: f32) -> f32 {
    let half = width.min(height) / 8;
    let cx = (x * width as f32) as usize;
    let cy = (y * height as f32) as usize;
    let left = cx.saturating_sub(half).min(width - 2 * half - 1);
    let top = cy.saturating_sub(half).min(height - 2 * half - 1);
    let green = |x: usize, y: usize| bgra[(y * width + x) * 4 + 1] as f32;
    let (mut gradient, mut sum) = (0f32, 0f32);
    for y in top..top + 2 * half {
        for x in left..left + 2 * half {
            let here = green(x, y);
            gradient += (green(x + 1, y) - here).powi(2) + (green(x, y + 1) - here).powi(2);
            sum += here;
        }
    }
    let mean = sum / (4 * half * half) as f32;
    gradient / (mean * mean).max(1.0)
}

#[cfg(test)]
mod tests {
    use super::{TONE_POINTS, TONE_RANGE, Tone, clipped_light, lift, tone_curve};

    #[test]
    fn curve_goes_through_its_points() {
        for (light, shown) in TONE_POINTS {
            assert!(
                (tone_curve(light) / shown - 1.0).abs() < 1e-3,
                "{light} {}",
                tone_curve(light)
            );
        }
        let mut last = 0.0;
        for step in 1..4000 {
            let value = tone_curve(step as f32 / 1000.0);
            assert!(value >= last);
            last = value;
        }
    }

    #[test]
    fn black_stays_and_light_past_clipping_is_near_white() {
        let tone = Tone::new();
        assert_eq!(tone.display([0.0; 3]), [0; 3]);
        assert_eq!(tone.display([-0.0, f32::NAN, f32::NEG_INFINITY]), [0; 3]);
        assert_eq!(tone.display([f32::INFINITY; 3]), [255; 3]);
        assert!(
            tone.display([TONE_RANGE; 3])
                .iter()
                .all(|&value| value >= 240)
        );
        // The brightest light the sensor holds is not white.
        let [red, ..] = tone.display([0.6; 3]);
        assert!(red < 220, "{red}");
        // A bright saturated blue keeps most of its colour.
        let [red, green, blue] = tone.display([0.2, 0.3, 3.0]);
        assert!(
            blue > 240 && red < 200 && green < 200,
            "{red} {green} {blue}"
        );
    }

    #[test]
    fn clipped_grey_goes_white_and_clipped_colour_stays() {
        // A light source whose green clipped first: no pink, white.
        let light = clipped_light([0.9, 1.0, 0.95], [false, true, false], 1.0);
        assert!(
            light.iter().all(|&value| (value - TONE_RANGE).abs() < 1e-3),
            "{light:?}"
        );
        // A lit blue wall whose blue clipped stays as it was.
        let wall = clipped_light([0.1, 0.4, 1.57], [false, false, true], 1.0);
        assert_eq!(wall, [0.1, 0.4, 1.57]);
    }

    #[test]
    fn digital_gain_lifts_shadows_and_keeps_clipping() {
        assert!((lift(0.01, 6.0) / 0.06 - 1.0).abs() < 0.06);
        assert!((lift(1.0, 6.0) - 1.0).abs() < 1e-6);
        assert_eq!(lift(0.3, 1.0), 0.3);
    }
}
