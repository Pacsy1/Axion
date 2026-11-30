//! Bit-exact ports of vanilla 26.3 noise (`GradientNoise`, `PerlinNoise`,
//! `NoiseStack`, `NormalNoise`).
//!
//! 26.3 evaluates noise in 32-bit floats. Every arithmetic expression here keeps
//! Java's evaluation order and operand types so results round identically; do
//! not "simplify" expressions (e.g. reassociate sums) without re-checking the
//! oracle tests.

use axion_data::json::Json;

use crate::random::{PositionalRandom, Random};

/// `GradientNoise.GRADIENT`.
const GRADIENT: [[i32; 3]; 16] = [
    [1, 1, 0],
    [-1, 1, 0],
    [1, -1, 0],
    [-1, -1, 0],
    [1, 0, 1],
    [-1, 0, 1],
    [1, 0, -1],
    [-1, 0, -1],
    [0, 1, 1],
    [0, -1, 1],
    [0, 1, -1],
    [0, -1, -1],
    [1, 1, 0],
    [0, -1, 1],
    [-1, 1, 0],
    [0, -1, -1],
];

/// `Math.nextDown(1.6777216E7)`.
const HALF_ROUND_OFF: f64 = 16_777_215.999_999_998;
const ROUND_OFF: f64 = 33_554_432.0;

/// `Mth.smoothstep(float)`.
#[inline]
pub fn smoothstep(x: f32) -> f32 {
    x * x * x * (x * (x * 6.0 - 15.0) + 10.0)
}

/// `Mth.lerp(float, float, float)`.
#[inline]
pub fn lerp(alpha: f32, p0: f32, p1: f32) -> f32 {
    p0 + alpha * (p1 - p0)
}

/// `Mth.lerp2(float...)`.
#[inline]
pub fn lerp2(a1: f32, a2: f32, x00: f32, x10: f32, x01: f32, x11: f32) -> f32 {
    lerp(a2, lerp(a1, x00, x10), lerp(a1, x01, x11))
}

/// `Mth.lerp3(float...)`.
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn lerp3(
    a1: f32,
    a2: f32,
    a3: f32,
    x000: f32,
    x100: f32,
    x010: f32,
    x110: f32,
    x001: f32,
    x101: f32,
    x011: f32,
    x111: f32,
) -> f32 {
    lerp(
        a3,
        lerp2(a1, a2, x000, x100, x010, x110),
        lerp2(a1, a2, x001, x101, x011, x111),
    )
}

/// `Mth.floor(double)`: Java's saturating `(int) Math.floor(v)`.
#[inline]
pub fn floor(v: f64) -> i32 {
    v.floor() as i32
}

/// `GradientNoise.wrap`.
#[inline]
pub fn wrap(x: f64) -> f64 {
    if (-HALF_ROUND_OFF..HALF_ROUND_OFF).contains(&x) {
        x
    } else {
        x - (x / ROUND_OFF + 0.5).floor() * ROUND_OFF
    }
}

#[inline]
fn grad_dot(hash: i32, x: f32, y: f32, z: f32) -> f32 {
    let g = GRADIENT[(hash & 15) as usize];
    g[0] as f32 * x + g[1] as f32 * y + g[2] as f32 * z
}

/// One octave of improved Perlin noise (`PerlinNoise`).
#[derive(Debug, Clone)]
pub struct Perlin {
    perms: [u8; 256],
    /// Random x offset.
    pub offset_x: f64,
    /// Random y offset.
    pub offset_y: f64,
    /// Random z offset.
    pub offset_z: f64,
}

impl Perlin {
    /// `new PerlinNoise(random)` (offset scale 256).
    pub fn new(random: &mut Random) -> Self {
        let offset_x = random.next_double() * 256.0;
        let offset_y = random.next_double() * 256.0;
        let offset_z = random.next_double() * 256.0;
        let mut perms: [u8; 256] = std::array::from_fn(|i| i as u8);
        for i in 0..256 {
            let offset = random.next_int_bounded(256 - i as i32) as usize;
            perms.swap(i, offset + i);
        }
        Self {
            perms,
            offset_x,
            offset_y,
            offset_z,
        }
    }

    #[inline]
    fn permute(&self, x: i32) -> i32 {
        i32::from(self.perms[(x & 0xFF) as usize])
    }

    /// `get(x, y, z)`.
    pub fn get(&self, x: f64, y: f64, z: f64) -> f32 {
        let x = wrap(x) + self.offset_x;
        let y = wrap(y) + self.offset_y;
        let z = wrap(z) + self.offset_z;
        let fx = floor(x);
        let fy = floor(y);
        let fz = floor(z);
        let rx = (x - f64::from(fx)) as f32;
        let ry = (y - f64::from(fy)) as f32;
        let rz = (z - f64::from(fz)) as f32;
        self.sample_and_lerp(fx, fy, fz, rx, ry, rz)
    }

    /// `get(x, y)`: 2D sampling at `(x, 0, y)`.
    pub fn get_2d(&self, x: f64, y: f64) -> f32 {
        self.get(wrap(x), 0.0, wrap(y))
    }

    fn sample_and_lerp(&self, x: i32, y: i32, z: i32, rx: f32, ry: f32, rz: f32) -> f32 {
        let x0 = self.permute(x);
        let x1 = self.permute(x.wrapping_add(1));
        let xy00 = self.permute(x0.wrapping_add(y));
        let xy01 = self.permute(x0.wrapping_add(y).wrapping_add(1));
        let xy10 = self.permute(x1.wrapping_add(y));
        let xy11 = self.permute(x1.wrapping_add(y).wrapping_add(1));
        let d000 = grad_dot(self.permute(xy00.wrapping_add(z)), rx, ry, rz);
        let d100 = grad_dot(self.permute(xy10.wrapping_add(z)), rx - 1.0, ry, rz);
        let d010 = grad_dot(self.permute(xy01.wrapping_add(z)), rx, ry - 1.0, rz);
        let d110 = grad_dot(self.permute(xy11.wrapping_add(z)), rx - 1.0, ry - 1.0, rz);
        let d001 = grad_dot(
            self.permute(xy00.wrapping_add(z).wrapping_add(1)),
            rx,
            ry,
            rz - 1.0,
        );
        let d101 = grad_dot(
            self.permute(xy10.wrapping_add(z).wrapping_add(1)),
            rx - 1.0,
            ry,
            rz - 1.0,
        );
        let d011 = grad_dot(
            self.permute(xy01.wrapping_add(z).wrapping_add(1)),
            rx,
            ry - 1.0,
            rz - 1.0,
        );
        let d111 = grad_dot(
            self.permute(xy11.wrapping_add(z).wrapping_add(1)),
            rx - 1.0,
            ry - 1.0,
            rz - 1.0,
        );
        lerp3(
            smoothstep(rx),
            smoothstep(ry),
            smoothstep(rz),
            d000,
            d100,
            d010,
            d110,
            d001,
            d101,
            d011,
            d111,
        )
    }

    /// `PerlinNoise.addToVolume`: the bulk path used when filling density
    /// buffers. It adds the y gradient term last, so its rounding differs
    /// from [`Self::get`]; generation must use whichever path vanilla uses.
    pub fn add_to_volume(
        &self,
        out: &mut [f32],
        volume: &Volume,
        xz_scale: f64,
        y_scale: f64,
        amplitude: f32,
    ) {
        let mut index = 0;
        let mut d = [0f32; 8];
        let mut gy = [0f32; 8];
        for iz in 0..volume.size_z {
            let z = wrap(f64::from(volume.block_z(iz)) * xz_scale) + self.offset_z;
            let fz = floor(z);
            let rz = (z - f64::from(fz)) as f32;
            let az = smoothstep(rz);
            for ix in 0..volume.size_x {
                let x = wrap(f64::from(volume.block_x(ix)) * xz_scale) + self.offset_x;
                let fx = floor(x);
                let rx = (x - f64::from(fx)) as f32;
                let x0 = self.permute(fx);
                let x1 = self.permute(fx.wrapping_add(1));
                let ax = smoothstep(rx);
                let mut last_fy = i32::MIN;
                for iy in 0..volume.size_y {
                    let y = wrap(f64::from(volume.block_y(iy)) * y_scale) + self.offset_y;
                    let fy = floor(y);
                    let ry = (y - f64::from(fy)) as f32;
                    let ay = smoothstep(ry);
                    if last_fy != fy {
                        let xy00 = self.permute(x0.wrapping_add(fy));
                        let xy01 = self.permute(x0.wrapping_add(fy).wrapping_add(1));
                        let xy10 = self.permute(x1.wrapping_add(fy));
                        let xy11 = self.permute(x1.wrapping_add(fy).wrapping_add(1));
                        let corners = [
                            (xy00, 0, rx, rz),
                            (xy10, 0, rx - 1.0, rz),
                            (xy01, 0, rx, rz),
                            (xy11, 0, rx - 1.0, rz),
                            (xy00, 1, rx, rz - 1.0),
                            (xy10, 1, rx - 1.0, rz - 1.0),
                            (xy01, 1, rx, rz - 1.0),
                            (xy11, 1, rx - 1.0, rz - 1.0),
                        ];
                        for (slot, (base, dz, cx, cz)) in corners.into_iter().enumerate() {
                            let g = GRADIENT[(self.permute(base.wrapping_add(fz).wrapping_add(dz))
                                & 15) as usize];
                            // Gradient.dotXz: x * cx + z * cz.
                            d[slot] = g[0] as f32 * cx + g[2] as f32 * cz;
                            gy[slot] = g[1] as f32;
                        }
                        last_fy = fy;
                    }
                    let ry1 = ry - 1.0;
                    out[index] += amplitude
                        * lerp3(
                            ax,
                            ay,
                            az,
                            d[0] + gy[0] * ry,
                            d[1] + gy[1] * ry,
                            d[2] + gy[2] * ry1,
                            d[3] + gy[3] * ry1,
                            d[4] + gy[4] * ry,
                            d[5] + gy[5] * ry,
                            d[6] + gy[6] * ry1,
                            d[7] + gy[7] * ry1,
                        );
                    index += 1;
                }
            }
        }
    }
}

/// A box of block positions sampled in z, x, y order (`DensityVolume`).
///
/// Only the parts noise needs are modelled here; the density-function
/// evaluator owns the full type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Volume {
    /// Block x of index 0.
    pub min_x: i32,
    /// Block y of index 0.
    pub min_y: i32,
    /// Block z of index 0.
    pub min_z: i32,
    /// Number of x samples.
    pub size_x: i32,
    /// Number of y samples.
    pub size_y: i32,
    /// Number of z samples.
    pub size_z: i32,
    /// Block step between x samples.
    pub step_x: i32,
    /// Block step between y samples.
    pub step_y: i32,
    /// Block step between z samples.
    pub step_z: i32,
}

impl Volume {
    /// Block x of sample `index`.
    pub const fn block_x(&self, index: i32) -> i32 {
        self.min_x + index * self.step_x
    }
    /// Block y of sample `index`.
    pub const fn block_y(&self, index: i32) -> i32 {
        self.min_y + index * self.step_y
    }
    /// Block z of sample `index`.
    pub const fn block_z(&self, index: i32) -> i32 {
        self.min_z + index * self.step_z
    }
    /// Total sample count.
    pub const fn len(&self) -> usize {
        (self.size_x * self.size_y * self.size_z) as usize
    }
    /// Whether the volume is empty.
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// `NoiseStack` of Perlin layers: `(noise, frequency, amplitude)`.
#[derive(Debug, Clone)]
pub struct NoiseStack {
    layers: Vec<(Perlin, f64, f32)>,
}

impl NoiseStack {
    /// `get(x, y, z)`.
    pub fn get(&self, x: f64, y: f64, z: f64) -> f32 {
        let mut value = 0f32;
        for (noise, frequency, amplitude) in &self.layers {
            value += amplitude * noise.get(x * frequency, y * frequency, z * frequency);
        }
        value
    }

    /// `get(x, y)` (2D).
    pub fn get_2d(&self, x: f64, y: f64) -> f32 {
        let mut value = 0f32;
        for (noise, frequency, amplitude) in &self.layers {
            value += amplitude * noise.get_2d(x * frequency, y * frequency);
        }
        value
    }

    /// `addToVolume`.
    pub fn add_to_volume(
        &self,
        out: &mut [f32],
        volume: &Volume,
        xz_scale: f64,
        y_scale: f64,
        amplitude: f32,
    ) {
        for (noise, frequency, layer_amplitude) in &self.layers {
            noise.add_to_volume(
                out,
                volume,
                xz_scale * frequency,
                y_scale * frequency,
                amplitude * layer_amplitude,
            );
        }
    }

    /// Sum of `|amplitude| * 2` over layers (`Interval` upper bound).
    pub fn max_value(&self) -> f32 {
        // Interval.add over Interval.mul(PerlinNoise.RANGE = [-2, 2], amplitude).
        let mut max = 0f32;
        for (_, _, amplitude) in &self.layers {
            max += (2.0 * amplitude).abs();
        }
        max
    }
}

/// `NormalNoise.Normalization`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Normalization {
    /// `false`.
    Disabled,
    /// `true` (default).
    Enabled,
    /// `"legacy"`.
    Legacy,
}

/// `NormalNoise.Parameters`, as stored in `worldgen/noise/*.json`.
#[derive(Debug, Clone, PartialEq)]
pub struct NoiseParameters {
    /// `base_amplitude` (default 1).
    pub base_amplitude: f64,
    /// `base_octave`.
    pub base_octave: i32,
    /// `octave_count` (default 1).
    pub octave_count: i32,
    /// `normalize` (default enabled).
    pub normalize: Normalization,
    /// `amplitude_modifiers` (empty means all 1).
    pub amplitude_modifiers: Vec<f64>,
}

impl NoiseParameters {
    /// Parses the 26.3 noise JSON object.
    pub fn from_json(json: &Json) -> Result<Self, String> {
        let normalize = match json.get("normalize") {
            None => Normalization::Enabled,
            Some(Json::Bool(true)) => Normalization::Enabled,
            Some(Json::Bool(false)) => Normalization::Disabled,
            Some(Json::String(s)) if s == "legacy" => Normalization::Legacy,
            Some(other) => return Err(format!("invalid normalize {other:?}")),
        };
        Ok(Self {
            base_amplitude: json
                .get("base_amplitude")
                .and_then(Json::as_f64)
                .unwrap_or(1.0),
            base_octave: json
                .get("base_octave")
                .and_then(Json::as_i64)
                .ok_or("missing base_octave")? as i32,
            octave_count: json.get("octave_count").and_then(Json::as_i64).unwrap_or(1) as i32,
            normalize,
            amplitude_modifiers: json
                .get("amplitude_modifiers")
                .and_then(Json::as_array)
                .map(|values| values.iter().filter_map(Json::as_f64).collect())
                .unwrap_or_default(),
        })
    }

    fn modifier(&self, index: i32) -> f64 {
        if self.amplitude_modifiers.is_empty() {
            1.0
        } else {
            self.amplitude_modifiers[index as usize]
        }
    }

    /// `(octaveIndex, frequency, amplitude)` per non-zero octave.
    fn octaves(&self, base_amplitude: f64, normalize: bool) -> Vec<(i32, f64, f64)> {
        let mut frequency = 2f64.powi(self.base_octave);
        let mut amplitude = base_amplitude;
        if normalize {
            amplitude = base_amplitude
                * (0.5f64.powi(-(self.octave_count - 1)) / (0.5f64.powi(-self.octave_count) - 1.0));
        }
        let mut octaves = Vec::new();
        for i in 0..self.octave_count {
            let modifier = self.modifier(i);
            if modifier != 0.0 {
                octaves.push((self.base_octave + i, frequency, amplitude * modifier));
            }
            frequency *= 2.0;
            amplitude *= 0.5;
        }
        octaves
    }

    fn normalization_factor(target_amplitude: f64, octaves: &[(i32, f64, f64)]) -> f64 {
        let mut variance = 0.0;
        for &(_, _, amplitude) in octaves {
            let deviation = 0.270_224_783_124_521_1 * amplitude.abs();
            variance += deviation * deviation;
        }
        let deviation = variance.sqrt();
        if deviation == 0.0 {
            0.0
        } else {
            target_amplitude * 0.333_333_333_333_333_3 / (deviation * 2f64.sqrt())
        }
    }

    fn parity_normalization_factor(&self, base_amplitude: f64) -> f64 {
        let mut min = i32::MAX;
        let mut max = i32::MIN;
        for i in 0..self.octave_count {
            if self.modifier(i) != 0.0 {
                min = min.min(i);
                max = max.max(i);
            }
        }
        let span = max - min;
        base_amplitude * 0.5 * 0.333_333_333_333_333_3 / (0.1 * (1.0 + 1.0 / f64::from(span + 1)))
    }

    /// Builds the noise (`new NormalNoise(parameters).create(random)`).
    pub fn create(&self, random: &mut Random) -> NoiseStack {
        let octaves = self.octaves(
            self.base_amplitude,
            self.normalize != Normalization::Disabled,
        );
        let target: f64 = octaves.iter().map(|o| o.2.abs()).sum();
        let mut factor = Self::normalization_factor(target, &octaves);
        if self.normalize == Normalization::Legacy && factor != 0.0 {
            factor = self.parity_normalization_factor(self.base_amplitude);
        }
        let first: PositionalRandom = random.fork_positional();
        let second: PositionalRandom = random.fork_positional();
        let mut layers = Vec::with_capacity(octaves.len() * 2);
        for (index, frequency, amplitude) in octaves {
            let seed = format!("octave_{index}");
            let a = Perlin::new(&mut first.from_hash_of(&seed));
            let b = Perlin::new(&mut second.from_hash_of(&seed));
            let value = (factor * amplitude) as f32;
            layers.push((a, frequency, value));
            layers.push((b, frequency * 1.018_126_888_217_522_7, value));
        }
        NoiseStack { layers }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Values printed by vanilla 26.3 (scratch oracle `Rng.java`).
    #[test]
    fn perlin_matches_vanilla() {
        let noise = Perlin::new(&mut Random::xoroshiro(99));
        let expected = [
            1_057_306_371,
            1_046_606_899,
            1_042_724_094,
            -1_097_864_726,
            -1_120_507_145,
            -1_122_916_248,
        ];
        for (i, want) in expected.into_iter().enumerate() {
            let i = i as f64;
            assert_eq!(
                noise.get(i * 13.37, i * -2.5, i * 0.71).to_bits() as i32,
                want,
                "sample {i}"
            );
        }
    }

    #[test]
    fn normal_noise_matches_vanilla() {
        let params = NoiseParameters {
            base_amplitude: 1.0,
            base_octave: -7,
            octave_count: 3,
            normalize: Normalization::Enabled,
            amplitude_modifiers: Vec::new(),
        };
        let noise = params.create(&mut Random::xoroshiro(7));
        let expected = [
            1_061_225_744,
            -1_091_736_475,
            -1_107_634_022,
            -1_108_514_702,
            -1_108_887_062,
            -1_118_188_288,
        ];
        for (i, want) in expected.into_iter().enumerate() {
            let i = i as f64;
            assert_eq!(
                noise.get(i * 113.37, i * -25.5, i * 70.71).to_bits() as i32,
                want,
                "sample {i}"
            );
        }
    }
}
